use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use dashmap::DashMap;
use parking_lot::Mutex;
use thiserror::Error;
use tokio::sync::{
    Mutex as AsyncMutex, Notify, Semaphore, broadcast,
    mpsc::{self, error::TrySendError},
    oneshot,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wotoha_contracts::{
    ChannelKey, EnqueueOutcome, FrameScheduledTransitionSupport, GuildKey, MediaBackend,
    NowPlayingSnapshot, PlaybackFailureKind, PlaybackId, PlaybackNotice, PlaybackRestartSnapshot,
    PlaybackRuntimeEvent, PlaybackService, RuntimeEventReceiver, RuntimeEventSink,
    RuntimeTrackHandle, TrackEndReason, TrackEndSourceOutcome, TrackStartOptions,
    TransitionArmFailureKind, TransitionArmResult, UserKey, VoiceActionAccess, VoicePeerSnapshot,
    VoiceRuntime, VoiceUpdateDecision,
};
use wotoha_core::{
    GuildPlayerState, QueuePreview, TrackRequest,
    automix::plan_guarded_transition_v2_for_analysis_with_blend_config_and_base_gains,
    automix::{
        AutoMixConfig, AutoMixPeakGuard, EqTransition, EqTransitionRole, TempoEnvelope,
        TrackAnalysis, TransitionKind, TransitionPlan, TransitionTiming,
        automix_peak_safe_mix_gains, explain_beatmatch_decision,
        plan_guarded_non_beatmatched_transition_with_base_gains,
        plan_guarded_transition_with_base_gains, plan_transition_timing,
        transition_score_breakdown,
    },
    config::{AutoMixPlannerMode, BeatmatchBlendConfig, LoudnessConfig},
    debug::{append_debug_log, sanitize_log_message},
    loudness::loudness_normalization_gain,
    operational_metrics,
};
use wotoha_telemetry::{PlaybackStart, TelemetryRecorder};

use crate::playback_events::{
    MAX_CRITICAL_EVENT_OVERFLOW, is_critical_runtime_event, queue_critical_overflow,
};

type CompletionSender<ME, RE> = oneshot::Sender<Result<EnqueueOutcome, PlaybackError<ME, RE>>>;
type SessionHandle<ME, RE> = Arc<GuildSession<ME, RE>>;

const MAX_QUEUE_LEN: usize = 512;
const MAX_PENDING_ENQUEUES: usize = 64;
const BEAT_ALIGNMENT_LOOKAHEAD: std::time::Duration = std::time::Duration::from_secs(60);
const TRANSITION_PREPARE_LEAD: std::time::Duration = std::time::Duration::from_secs(15);
const MIN_TRANSITION_ARM_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
const MIN_EQUALIZER_TRANSITION: std::time::Duration = std::time::Duration::from_secs(2);
const AUTOMIX_ANALYSIS_LOOKAHEAD: usize = 4;
const EXPECTED_END_DRIFT_THRESHOLD: Duration = Duration::from_secs(2);
const MAX_V2_SHADOW_DIAGNOSTICS: u64 = 128;
const PER_GUILD_EVENT_QUEUE: usize = 64;
const GLOBAL_EVENT_CONCURRENCY: usize = 16;
const MAX_PLAYBACK_START_ATTEMPTS: usize = 4;
const MAX_AVAILABLE_AT_WAIT: Duration = Duration::from_secs(15);
const FRESH_SOURCE_RETRY_DELAYS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(500),
    Duration::from_millis(1_500),
];
const RESUME_SOURCE_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(6),
];

#[derive(Clone, Copy)]
struct PlayRequestOptions<'a> {
    initial_gain: f32,
    enqueue_type_override: Option<&'a str>,
    source_start: Option<Duration>,
}

#[derive(Default)]
pub struct V2RuntimeMetrics {
    pub total_shadow_transitions: AtomicU64,
    pub v1_crossfade_v2_crossfade: AtomicU64,
    pub v1_crossfade_v2_beatmatched: AtomicU64,
    pub v1_beatmatched_v2_crossfade: AtomicU64,
    pub v1_beatmatched_v2_beatmatched: AtomicU64,
    pub v2_gapless: AtomicU64,
    pub eligible_but_crossfaded: AtomicU64,
    pub v2_native_analysis: AtomicU64,
    pub v2_legacy_adapted_analysis: AtomicU64,
    pub v2_fallback_to_v1: AtomicU64,
    pub v2_planner_error: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct V2RuntimeMetricsSnapshot {
    pub total_shadow_transitions: u64,
    pub v1_crossfade_v2_crossfade: u64,
    pub v1_crossfade_v2_beatmatched: u64,
    pub v1_beatmatched_v2_crossfade: u64,
    pub v1_beatmatched_v2_beatmatched: u64,
    pub v2_gapless: u64,
    pub eligible_but_crossfaded: u64,
    pub v2_native_analysis: u64,
    pub v2_legacy_adapted_analysis: u64,
    pub v2_fallback_to_v1: u64,
    pub v2_planner_error: u64,
}

impl V2RuntimeMetrics {
    pub fn snapshot(&self) -> V2RuntimeMetricsSnapshot {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        V2RuntimeMetricsSnapshot {
            total_shadow_transitions: load(&self.total_shadow_transitions),
            v1_crossfade_v2_crossfade: load(&self.v1_crossfade_v2_crossfade),
            v1_crossfade_v2_beatmatched: load(&self.v1_crossfade_v2_beatmatched),
            v1_beatmatched_v2_crossfade: load(&self.v1_beatmatched_v2_crossfade),
            v1_beatmatched_v2_beatmatched: load(&self.v1_beatmatched_v2_beatmatched),
            v2_gapless: load(&self.v2_gapless),
            eligible_but_crossfaded: load(&self.eligible_but_crossfaded),
            v2_native_analysis: load(&self.v2_native_analysis),
            v2_legacy_adapted_analysis: load(&self.v2_legacy_adapted_analysis),
            v2_fallback_to_v1: load(&self.v2_fallback_to_v1),
            v2_planner_error: load(&self.v2_planner_error),
        }
    }
}
fn track_analysis_key(request: &TrackRequest) -> String {
    let content_length = match &request.prepared {
        wotoha_core::PreparedSource::Http { content_length, .. } => *content_length,
        wotoha_core::PreparedSource::Hls { .. } => None,
    };
    format!(
        "{}\0{}\0{:?}\0{:?}",
        request.provider_id,
        request.canonical_key,
        content_length,
        request.automix_duration()
    )
}

fn is_seekable_restore_source(request: &TrackRequest) -> bool {
    matches!(
        (request.provider_id.as_ref(), &request.prepared),
        (
            "youtube",
            wotoha_core::PreparedSource::Http {
                content_length: Some(_),
                range_chunk_size: Some(_),
                range_mode: wotoha_core::PreparedRangeMode::QueryParam,
                ..
            },
        ) | (
            "discord",
            wotoha_core::PreparedSource::Http {
                content_length: Some(_),
                range_chunk_size: Some(_),
                range_mode: wotoha_core::PreparedRangeMode::SeekableHeader,
                ..
            },
        )
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EndClassification {
    abnormal: bool,
    metadata_mismatch: bool,
}

fn classify_track_end(
    reason: TrackEndReason,
    position: Option<Duration>,
    duration: Option<Duration>,
    source_outcome: TrackEndSourceOutcome,
) -> EndClassification {
    if reason != TrackEndReason::Completed {
        return EndClassification {
            abnormal: false,
            metadata_mismatch: false,
        };
    }
    let remaining = duration
        .zip(position)
        .map(|(duration, position)| duration.saturating_sub(position));
    let suspicious_remainder = duration.map(|duration| Duration::from_secs(10).max(duration / 20));
    match source_outcome {
        TrackEndSourceOutcome::Failed(_) => EndClassification {
            abnormal: duration.is_none()
                || remaining.is_some_and(|remaining| remaining > Duration::from_secs(3)),
            metadata_mismatch: duration.is_some() && position.is_none(),
        },
        TrackEndSourceOutcome::Incomplete => EndClassification {
            abnormal: remaining
                .zip(suspicious_remainder)
                .is_some_and(|(remaining, threshold)| remaining > threshold),
            metadata_mismatch: false,
        },
        TrackEndSourceOutcome::Complete | TrackEndSourceOutcome::Unknown => EndClassification {
            abnormal: false,
            metadata_mismatch: remaining
                .zip(suspicious_remainder)
                .is_some_and(|(remaining, threshold)| remaining > threshold),
        },
    }
}

fn track_error_is_abnormal(position: Option<Duration>, duration: Option<Duration>) -> bool {
    !duration.zip(position).is_some_and(|(duration, position)| {
        duration.saturating_sub(position) <= Duration::from_secs(3)
    })
}

#[derive(Clone)]
pub struct PlaybackCoordinator<M: MediaBackend, R: VoiceRuntime> {
    inner: Arc<PlaybackCoordinatorInner<M, R>>,
}

struct PlaybackCoordinatorInner<M: MediaBackend, R: VoiceRuntime> {
    media: M,
    runtime: R,
    events: RuntimeEventSink,
    state_updates: broadcast::Sender<GuildKey>,
    playback_notices: broadcast::Sender<PlaybackNotice>,
    sessions: DashMap<GuildKey, SessionHandle<M::Error, R::Error>>,
    next_session_id: AtomicU64,
    next_playback_id: AtomicU64,
    automix: AutoMixConfig,
    loudness: LoudnessConfig,
    automix_planner_mode: AutoMixPlannerMode,
    automix_beatmatch: BeatmatchBlendConfig,
    v2_metrics: Arc<V2RuntimeMetrics>,
    v2_shadow_diagnostic_count: AtomicU64,
    event_workers: DashMap<GuildKey, EventWorker>,
    next_event_worker_id: AtomicU64,
    event_concurrency: Arc<Semaphore>,
    telemetry: parking_lot::RwLock<Option<TelemetryRecorder>>,
    session_history: parking_lot::RwLock<Option<Arc<wotoha_telemetry::SessionHistory>>>,
    shutdown: CancellationToken,
    request_contexts: DashMap<(GuildKey, wotoha_core::TrackRequestId), RequestContext>,
    telemetry_playback: Mutex<HashMap<(GuildKey, PlaybackId), TelemetryPlaybackState>>,
}

#[derive(Clone)]
enum TelemetryPlaybackState {
    Pending {
        session_id: u64,
        end_reason: Option<&'static str>,
    },
    Started {
        session_id: u64,
        record_id: Option<String>,
    },
}

fn telemetry_end_reason(reason: &str) -> &'static str {
    match reason {
        "completed" => "completed",
        "stopped" => "stopped",
        "error" => "error",
        "skipped" => "skipped",
        "disconnected" => "disconnected",
        "replaced" => "replaced",
        _ => "error",
    }
}

fn telemetry_session_id(state: &TelemetryPlaybackState) -> u64 {
    match state {
        TelemetryPlaybackState::Pending { session_id, .. }
        | TelemetryPlaybackState::Started { session_id, .. } => *session_id,
    }
}

#[derive(Clone, Copy)]
struct RequestContext {
    requested_by: Option<UserKey>,
}

#[derive(Clone)]
struct EventWorker {
    id: u64,
    sender: mpsc::Sender<PlaybackRuntimeEvent>,
    critical_overflow: Arc<Mutex<VecDeque<PlaybackRuntimeEvent>>>,
    critical_notify: Arc<Notify>,
}

fn runtime_event_guild(event: &PlaybackRuntimeEvent) -> GuildKey {
    match event {
        PlaybackRuntimeEvent::TrackStarted { guild_id, .. }
        | PlaybackRuntimeEvent::TrackEnded { guild_id, .. }
        | PlaybackRuntimeEvent::TransitionDue { guild_id, .. }
        | PlaybackRuntimeEvent::TransitionPrefetchDue { guild_id, .. }
        | PlaybackRuntimeEvent::TransitionStarted { guild_id, .. }
        | PlaybackRuntimeEvent::TransitionArmFailed { guild_id, .. }
        | PlaybackRuntimeEvent::TrackErrored { guild_id, .. }
        | PlaybackRuntimeEvent::VoiceDisconnected { guild_id, .. } => *guild_id,
    }
}

fn runtime_event_name(event: &PlaybackRuntimeEvent) -> &'static str {
    match event {
        PlaybackRuntimeEvent::TrackStarted { .. } => "track_started",
        PlaybackRuntimeEvent::TrackEnded { .. } => "track_ended",
        PlaybackRuntimeEvent::TransitionDue { .. } => "transition_due",
        PlaybackRuntimeEvent::TransitionPrefetchDue { .. } => "transition_prefetch_due",
        PlaybackRuntimeEvent::TransitionStarted { .. } => "transition_started",
        PlaybackRuntimeEvent::TransitionArmFailed { .. } => "transition_arm_failed",
        PlaybackRuntimeEvent::TrackErrored { .. } => "track_errored",
        PlaybackRuntimeEvent::VoiceDisconnected { .. } => "voice_disconnected",
    }
}

struct GuildSession<ME, RE>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    id: u64,
    operation: AsyncMutex<()>,
    playback: Mutex<PlaybackRuntime<ME, RE>>,
    voice: Mutex<GuildVoiceIndex>,
}

struct PendingStart {
    request_id: wotoha_core::TrackRequestId,
    cancel: CancellationToken,
    playback_ids: Vec<PlaybackId>,
    ended_playback_ids: Vec<PlaybackId>,
}

impl PendingStart {
    fn register_attempt(&mut self, playback_id: PlaybackId) {
        if self.playback_ids.len() < MAX_PLAYBACK_START_ATTEMPTS
            && !self.playback_ids.contains(&playback_id)
        {
            self.playback_ids.push(playback_id);
        }
    }

    fn record_end(&mut self, playback_id: PlaybackId) {
        if self.playback_ids.contains(&playback_id)
            && self.ended_playback_ids.len() < MAX_PLAYBACK_START_ATTEMPTS
            && !self.ended_playback_ids.contains(&playback_id)
        {
            self.ended_playback_ids.push(playback_id);
        }
    }

    fn ended(&self, playback_id: PlaybackId) -> bool {
        self.ended_playback_ids.contains(&playback_id)
    }
}

struct PlaybackRuntime<ME, RE>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    logical: GuildPlayerState,
    active_handle: Option<Arc<dyn RuntimeTrackHandle>>,
    current_playback_id: Option<PlaybackId>,
    /// First observed end estimate for each active playback identity. Keeping
    /// this value avoids presentation jitter from position samples.
    stable_expected_end: Option<(PlaybackId, i64)>,
    /// An accepted AutoMix plan may shorten the current track's displayed end.
    expected_end_override: Option<(PlaybackId, i64)>,
    retiring_handle: Option<(PlaybackId, Arc<dyn RuntimeTrackHandle>)>,
    fade_abort: Option<tokio::task::AbortHandle>,
    /// The outgoing EQ transition may outlive `prepared_transition` after a
    /// handoff.  Keep its id so toggle/skip/cancel races can cancel both decks.
    active_equalizer_transition: Option<(PlaybackId, u64)>,
    automix_enabled: bool,
    automix_rearm_in_progress: Option<PlaybackId>,
    prefetch_generation: u64,
    skip_generation: u64,
    loop_restart_cancel: Option<(u64, CancellationToken)>,
    pending_prefetch: Option<(u64, CancellationToken)>,
    pending_start: Option<PendingStart>,
    resume_progress: Option<ResumeProgress>,
    resume_in_flight: Option<ResumeInFlight>,
    failed_notice_requests: HashSet<wotoha_core::TrackRequestId>,
    /// Non-StartedLate arm failures claim this token while a fresh native
    /// deck is prepared.  It prevents a concurrent TransitionDue/rearm from
    /// promoting the stopped speculative deck and closes the ABA window after
    /// `arm_generation` is cleared.
    fallback_replacement_generation: Option<u64>,
    transition_due: Option<PlaybackId>,
    prepared_transition: Option<PreparedTransition>,
    current_analysis: Option<TrackAnalysis>,
    /// Fixed track base gain for the active playback, excluding the configured
    /// master volume and any temporary transition envelope.  Once a track is
    /// audible, background analysis never retargets this value.
    current_gain: f32,
    current_tempo: Option<(std::time::Duration, TempoEnvelope)>,
    analysis_by_key: HashMap<String, TrackAnalysis>,
    analysis_in_flight: HashSet<String>,
    analysis_tasks: HashMap<String, tokio::task::JoinHandle<()>>,
    next_enqueue_seq: u64,
    next_commit_seq: u64,
    pending_enqueues: BTreeMap<u64, PendingEnqueue<ME, RE>>,
    cancelled_enqueues: HashSet<u64>,
}

#[derive(Clone, Copy)]
struct ResumeProgress {
    request_id: wotoha_core::TrackRequestId,
    attempts: u8,
    last_position: Option<Duration>,
}

struct ResumeInFlight {
    generation: u64,
    request_id: wotoha_core::TrackRequestId,
    old_playback_id: PlaybackId,
    position: Duration,
    cancel: CancellationToken,
}

struct PendingEnqueue<ME, RE>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    outcome: Option<Result<TrackRequest, PlaybackError<ME, RE>>>,
    completion: Option<CompletionSender<ME, RE>>,
    source_start: Option<Duration>,
}

struct EnqueueReservation<ME, RE>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    session: SessionHandle<ME, RE>,
    sequence: u64,
}

impl<ME, RE> Drop for EnqueueReservation<ME, RE>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    fn drop(&mut self) {
        let mut playback = self.session.playback.lock();
        if playback.pending_enqueues.remove(&self.sequence).is_some() {
            playback.cancelled_enqueues.insert(self.sequence);
            while {
                let next = playback.next_commit_seq;
                playback.cancelled_enqueues.remove(&next)
            } {
                playback.next_commit_seq += 1;
            }
        }
    }
}

struct PreparedTransition {
    origin_playback_id: PlaybackId,
    next: TrackRequest,
    incoming: StartedTrack,
    timing: TransitionTiming,
    transition_kind: TransitionKind,
    start_delay: std::time::Duration,
    incoming_analysis: Option<TrackAnalysis>,
    /// A safe native-tempo plan retained for runtime arm rejection.  It is
    /// computed during lookahead while both analyses are still available, so
    /// failure handling never has to reinterpret a BeatMatched plan.
    fallback_plan: Option<TransitionPlan>,
    incoming_gain: f32,
    peak_guard: AutoMixPeakGuard,
    source_start: std::time::Duration,
    tempo_envelope: Option<TempoEnvelope>,
    outgoing_equalizer_transition: Option<EqTransition>,
    arm_result: Option<TransitionArmResult>,
    arm_generation: Option<u64>,
    /// Set only when runtime telemetry proves the incoming deck already
    /// started.  In that case degradation must not stop/restart it.
    incoming_started: bool,
    /// Runtime reported a started-but-late BeatMatched deck.  Keep its actual
    /// source/tempo state, but use a bounded emergency fade for promotion.
    emergency_degraded: bool,
}

#[derive(Clone)]
struct FallbackTransitionSpec {
    next: TrackRequest,
    plan: TransitionPlan,
    incoming_analysis: Option<TrackAnalysis>,
    incoming_gain: f32,
}

#[derive(Default)]
struct GuildVoiceIndex {
    bot_channel: Option<ChannelKey>,
    peers_by_user: HashMap<UserKey, ChannelKey>,
    deafened_users: HashSet<UserKey>,
    peer_counts_by_channel: HashMap<ChannelKey, usize>,
    bootstrapped: bool,
}

#[derive(Debug, Error)]
pub enum PlaybackError<ME, RE>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    #[error(transparent)]
    Resolve(ME),
    #[error(transparent)]
    Runtime(RE),
    #[error("session state changed while processing the request")]
    SessionExpired,
    #[error("Bot shutdown is in progress")]
    Shutdown,
    #[error("track start was skipped")]
    TrackSkipped,
    #[error("queue is full for this guild")]
    QueueFull,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceWaitCancelled {
    Skip,
    Shutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResumeOutcome {
    Resumed,
    GivenUp,
    StaleOrCancelled,
}

#[derive(Debug, Error)]
enum PrefetchPrepareError<RE>
where
    RE: std::error::Error + Send + Sync + 'static,
{
    #[error("AutoMix source preparation was cancelled")]
    Cancelled,
    #[error(transparent)]
    Runtime(RE),
}

struct PrefetchPrepareContext<'a> {
    guild_id: GuildKey,
    session_id: u64,
    incoming_id: PlaybackId,
    cancel: &'a CancellationToken,
}

async fn wait_for_available_at(
    prepared: &TrackRequest,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<(), SourceWaitCancelled> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let delay = available_at_wait_duration(now, prepared.prepared.available_at_unix());
    if delay.is_zero() {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Err(SourceWaitCancelled::Shutdown),
        _ = cancel.cancelled() => Err(SourceWaitCancelled::Skip),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

fn available_at_wait_duration(now: u64, available_at: Option<u64>) -> Duration {
    available_at.map_or(Duration::ZERO, |available_at| {
        Duration::from_secs(available_at.saturating_sub(now)).min(MAX_AVAILABLE_AT_WAIT)
    })
}

enum FlushAction<ME, RE>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    WaitForEarlier,
    CommitQueued {
        completion: Option<CompletionSender<ME, RE>>,
        request: TrackRequest,
    },
    Fail {
        completion: Option<CompletionSender<ME, RE>>,
        error: PlaybackError<ME, RE>,
    },
    StartCurrent {
        completion: Option<CompletionSender<ME, RE>>,
        request: TrackRequest,
        source_start: Option<Duration>,
    },
}

impl<ME, RE> Default for PlaybackRuntime<ME, RE>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    fn default() -> Self {
        Self {
            logical: GuildPlayerState::default(),
            active_handle: None,
            current_playback_id: None,
            stable_expected_end: None,
            expected_end_override: None,
            retiring_handle: None,
            fade_abort: None,
            active_equalizer_transition: None,
            automix_enabled: false,
            automix_rearm_in_progress: None,
            prefetch_generation: 0,
            skip_generation: 0,
            loop_restart_cancel: None,
            pending_prefetch: None,
            pending_start: None,
            resume_progress: None,
            resume_in_flight: None,
            failed_notice_requests: HashSet::new(),
            fallback_replacement_generation: None,
            transition_due: None,
            prepared_transition: None,
            current_analysis: None,
            current_gain: 1.0,
            current_tempo: None,
            analysis_by_key: HashMap::new(),
            analysis_in_flight: HashSet::new(),
            analysis_tasks: HashMap::new(),
            next_enqueue_seq: 0,
            next_commit_seq: 0,
            pending_enqueues: BTreeMap::new(),
            cancelled_enqueues: HashSet::new(),
        }
    }
}

impl<M, R> PlaybackCoordinator<M, R>
where
    M: MediaBackend,
    R: VoiceRuntime,
{
    pub fn new(media: M, runtime: R) -> Self {
        Self::new_with_automix_and_loudness(
            media,
            runtime,
            AutoMixConfig {
                enabled: false,
                crossfade: std::time::Duration::ZERO,
                max_tempo_adjustment: 0.0,
                min_beat_confidence: 1.0,
            },
            LoudnessConfig {
                enabled: false,
                target_lufs: -16.0,
                max_boost_db: 6.0,
                true_peak_ceiling_dbtp: -2.0,
            },
        )
    }

    pub fn new_with_automix(media: M, runtime: R, automix: AutoMixConfig) -> Self {
        Self::new_with_automix_and_loudness(
            media,
            runtime,
            automix,
            LoudnessConfig {
                enabled: false,
                target_lufs: -16.0,
                max_boost_db: 6.0,
                true_peak_ceiling_dbtp: -2.0,
            },
        )
    }

    pub fn new_with_automix_and_loudness(
        media: M,
        runtime: R,
        automix: AutoMixConfig,
        loudness: LoudnessConfig,
    ) -> Self {
        Self::new_with_automix_loudness_and_planner_mode(
            media,
            runtime,
            automix,
            loudness,
            AutoMixPlannerMode::Legacy,
            BeatmatchBlendConfig::default(),
        )
    }

    pub fn new_with_automix_loudness_and_v2_shadow(
        media: M,
        runtime: R,
        automix: AutoMixConfig,
        loudness: LoudnessConfig,
        automix_v2_shadow_enabled: bool,
    ) -> Self {
        Self::new_with_automix_loudness_and_planner_mode(
            media,
            runtime,
            automix,
            loudness,
            if automix_v2_shadow_enabled {
                AutoMixPlannerMode::Shadow
            } else {
                AutoMixPlannerMode::Legacy
            },
            BeatmatchBlendConfig::default(),
        )
    }

    pub fn new_with_automix_loudness_and_planner_mode(
        media: M,
        runtime: R,
        automix: AutoMixConfig,
        loudness: LoudnessConfig,
        planner_mode: AutoMixPlannerMode,
        automix_beatmatch: BeatmatchBlendConfig,
    ) -> Self {
        let (events, receiver) = RuntimeEventSink::channel();
        let (state_updates, _) = broadcast::channel(256);
        let (playback_notices, _) = broadcast::channel(32);
        let playback = Self {
            inner: Arc::new(PlaybackCoordinatorInner {
                media,
                runtime,
                events,
                state_updates,
                playback_notices,
                sessions: DashMap::new(),
                next_session_id: AtomicU64::new(1),
                next_playback_id: AtomicU64::new(1),
                automix,
                loudness,
                automix_planner_mode: planner_mode,
                automix_beatmatch,
                v2_metrics: Arc::new(V2RuntimeMetrics::default()),
                v2_shadow_diagnostic_count: AtomicU64::new(0),
                event_workers: DashMap::new(),
                next_event_worker_id: AtomicU64::new(1),
                event_concurrency: Arc::new(Semaphore::new(GLOBAL_EVENT_CONCURRENCY)),
                telemetry: parking_lot::RwLock::new(None),
                session_history: parking_lot::RwLock::new(None),
                shutdown: CancellationToken::new(),
                request_contexts: DashMap::new(),
                telemetry_playback: Mutex::new(HashMap::new()),
            }),
        };
        playback.spawn_runtime_event_loop(receiver);
        playback
    }

    /// Attach the optional best-effort telemetry recorder before the coordinator is shared.
    pub fn with_telemetry(self, telemetry: TelemetryRecorder) -> Self {
        *self.inner.telemetry.write() = Some(telemetry);
        self
    }

    /// Attach optional public session history before the coordinator is shared.
    pub fn with_session_history(self, history: Arc<wotoha_telemetry::SessionHistory>) -> Self {
        *self.inner.session_history.write() = Some(history);
        self
    }

    /// Cancel pending playback attempts during Bot shutdown.
    pub fn shutdown(&self) {
        self.inner.shutdown.cancel();
    }

    /// Subscribe to bounded, best-effort guild state invalidations. Consumers
    /// should fetch a fresh snapshot; this is not a state replication log.
    pub fn subscribe_state_updates(&self) -> broadcast::Receiver<GuildKey> {
        self.inner.state_updates.subscribe()
    }

    pub fn subscribe_playback_notices(&self) -> broadcast::Receiver<PlaybackNotice> {
        self.inner.playback_notices.subscribe()
    }

    fn notify_state(&self, guild_id: GuildKey) {
        let _ = self.inner.state_updates.send(guild_id);
    }

    fn active_listener_ids(&self, guild_id: GuildKey) -> HashSet<String> {
        let Some(session) = self.get_session(guild_id) else {
            return HashSet::new();
        };
        let voice = session.voice.lock();
        let Some(bot_channel) = voice.bot_channel else {
            return HashSet::new();
        };
        voice
            .peers_by_user
            .iter()
            .filter(|(user_id, channel)| {
                **channel == bot_channel && !voice.deafened_users.contains(user_id)
            })
            .map(|(user_id, _)| user_id.get().to_string())
            .collect()
    }

    fn refresh_telemetry_listeners(&self, guild_id: GuildKey) {
        if let Some(telemetry) = self.inner.telemetry.read().as_ref() {
            telemetry.update_listeners(
                guild_id.get().to_string(),
                self.active_listener_ids(guild_id),
            );
        }
    }

    fn start_telemetry(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        request: &TrackRequest,
        enqueue_type_override: Option<&str>,
    ) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        if session.id != session_id {
            return;
        }
        let telemetry = self.inner.telemetry.read().clone();
        let history = self.inner.session_history.read().clone();
        if telemetry.is_none() && history.is_none() {
            return;
        }
        let lifecycle_state_matches = self
            .inner
            .telemetry_playback
            .lock()
            .get(&(guild_id, playback_id))
            .is_some_and(|state| telemetry_session_id(state) == session_id);
        if !lifecycle_state_matches {
            return;
        }
        let context = self
            .inner
            .request_contexts
            .get(&(guild_id, request.request_id))
            .map(|context| *context);
        let enqueue_type = enqueue_type_override.unwrap_or(if context.is_some() {
            "manual"
        } else {
            "restore"
        });
        let id = telemetry.as_ref().map(|telemetry| {
            let start = PlaybackStart::from_request(
                guild_id.get().to_string(),
                request,
                context
                    .and_then(|context| context.requested_by)
                    .map(|user_id| user_id.get().to_string()),
                enqueue_type,
            );
            telemetry.start(start, self.active_listener_ids(guild_id))
        });
        if let Some(history) = &history {
            history.track_started(guild_id.get(), session_id, playback_id.get(), request);
        }
        let (finish_reason, previous_id) = {
            let mut states = self.inner.telemetry_playback.lock();
            match states.get(&(guild_id, playback_id)).cloned() {
                Some(TelemetryPlaybackState::Pending {
                    session_id: pending_session_id,
                    end_reason,
                }) if pending_session_id == session_id => {
                    states.remove(&(guild_id, playback_id));
                    if end_reason.is_none() {
                        states.insert(
                            (guild_id, playback_id),
                            TelemetryPlaybackState::Started {
                                session_id,
                                record_id: id.clone(),
                            },
                        );
                    }
                    (end_reason, None)
                }
                Some(TelemetryPlaybackState::Started {
                    session_id: previous_session_id,
                    record_id,
                }) if previous_session_id == session_id => {
                    states.insert(
                        (guild_id, playback_id),
                        TelemetryPlaybackState::Started {
                            session_id,
                            record_id: id.clone(),
                        },
                    );
                    (None, Some(record_id))
                }
                Some(TelemetryPlaybackState::Pending { .. })
                | Some(TelemetryPlaybackState::Started { .. })
                | None => (Some("disconnected"), None),
            }
        };
        if let Some(Some(previous_id)) = previous_id
            && let Some(telemetry) = &telemetry
        {
            telemetry.finish(&previous_id, "replaced");
        }
        if let Some(reason) = finish_reason {
            if let (Some(telemetry), Some(id)) = (&telemetry, &id) {
                telemetry.finish(id, reason);
            }
            if let Some(history) = &history {
                history.track_ended(guild_id.get(), session_id, playback_id.get());
            }
        }
        if !self.session_is_current(guild_id, session_id) {
            self.finish_telemetry(guild_id, playback_id, "disconnected");
        }
    }

    fn begin_telemetry_start(&self, guild_id: GuildKey, session_id: u64, playback_id: PlaybackId) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        if session.id != session_id
            || (self.inner.telemetry.read().is_none()
                && self.inner.session_history.read().is_none())
        {
            return;
        }
        self.inner.telemetry_playback.lock().insert(
            (guild_id, playback_id),
            TelemetryPlaybackState::Pending {
                session_id,
                end_reason: None,
            },
        );
        if !self.session_is_current(guild_id, session_id) {
            self.cancel_telemetry_start_for_session(guild_id, session_id, playback_id);
        }
    }

    fn cancel_telemetry_start(&self, guild_id: GuildKey, playback_id: PlaybackId) {
        let mut states = self.inner.telemetry_playback.lock();
        if matches!(
            states.get(&(guild_id, playback_id)),
            Some(TelemetryPlaybackState::Pending { .. })
        ) {
            states.remove(&(guild_id, playback_id));
        }
    }

    fn cancel_telemetry_start_for_session(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
    ) {
        let mut states = self.inner.telemetry_playback.lock();
        if matches!(
            states.get(&(guild_id, playback_id)),
            Some(TelemetryPlaybackState::Pending {
                session_id: pending_session_id,
                ..
            }) if *pending_session_id == session_id
        ) {
            states.remove(&(guild_id, playback_id));
        }
    }

    fn finish_telemetry(&self, guild_id: GuildKey, playback_id: PlaybackId, reason: &str) {
        let started = {
            let mut states = self.inner.telemetry_playback.lock();
            match states.get_mut(&(guild_id, playback_id)) {
                Some(TelemetryPlaybackState::Pending { end_reason, .. }) => {
                    if end_reason.is_none() {
                        *end_reason = Some(telemetry_end_reason(reason));
                    }
                    None
                }
                Some(TelemetryPlaybackState::Started { .. }) => {
                    match states.remove(&(guild_id, playback_id)) {
                        Some(TelemetryPlaybackState::Started {
                            session_id,
                            record_id,
                        }) => Some((session_id, record_id)),
                        _ => None,
                    }
                }
                None => None,
            }
        };
        if let Some((session_id, record_id)) = started {
            if let Some(record_id) = record_id
                && let Some(telemetry) = self.inner.telemetry.read().as_ref()
            {
                telemetry.finish(&record_id, reason);
            }
            if let Some(history) = self.inner.session_history.read().clone() {
                history.track_ended(guild_id.get(), session_id, playback_id.get());
            }
        }
    }

    fn transfer_telemetry(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        previous_playback_id: PlaybackId,
        resumed_playback_id: PlaybackId,
    ) {
        let mut states = self.inner.telemetry_playback.lock();
        if let Some(state) = states.remove(&(guild_id, previous_playback_id)) {
            states.insert((guild_id, resumed_playback_id), state);
        }
        if let Some(history) = self.inner.session_history.read().clone() {
            history.track_continued(
                guild_id.get(),
                session_id,
                previous_playback_id.get(),
                resumed_playback_id.get(),
            );
        }
    }

    fn clear_guild_telemetry(&self, guild_id: GuildKey, session_id: u64, reason: &str) {
        let started_ids = {
            let mut states = self.inner.telemetry_playback.lock();
            let started_ids = states
                .iter()
                .filter_map(|((state_guild_id, playback_id), state)| match state {
                    TelemetryPlaybackState::Started {
                        session_id: state_session_id,
                        record_id,
                    } if *state_guild_id == guild_id && *state_session_id == session_id => {
                        Some((*playback_id, record_id.clone()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            states.retain(|(state_guild_id, _), state| {
                *state_guild_id != guild_id || telemetry_session_id(state) != session_id
            });
            started_ids
        };
        if let Some(telemetry) = self.inner.telemetry.read().clone() {
            for (_, id) in &started_ids {
                if let Some(id) = id {
                    telemetry.finish(id, reason);
                }
            }
        }
        if let Some(history) = self.inner.session_history.read().clone() {
            for (playback_id, _) in started_ids {
                history.track_ended(guild_id.get(), session_id, playback_id.get());
            }
            history.end_session(guild_id.get(), session_id);
        }
    }

    pub fn v2_metrics_snapshot(&self) -> V2RuntimeMetricsSnapshot {
        self.inner.v2_metrics.snapshot()
    }

    fn spawn_runtime_event_loop(&self, mut receiver: RuntimeEventReceiver) {
        let playback = self.clone();
        tokio::spawn(async move {
            while let Some(event) = receiver.recv().await {
                playback.route_runtime_event(event);
            }
        });
    }

    fn route_runtime_event(&self, event: PlaybackRuntimeEvent) {
        let guild_id = runtime_event_guild(&event);
        self.notify_state(guild_id);
        let worker = if let Some(worker) = self.inner.event_workers.get(&guild_id) {
            worker.clone()
        } else {
            let (sender, receiver) = mpsc::channel(PER_GUILD_EVENT_QUEUE);
            let candidate = EventWorker {
                id: self
                    .inner
                    .next_event_worker_id
                    .fetch_add(1, Ordering::Relaxed),
                sender,
                critical_overflow: Arc::new(Mutex::new(VecDeque::new())),
                critical_notify: Arc::new(Notify::new()),
            };
            match self.inner.event_workers.entry(guild_id) {
                dashmap::mapref::entry::Entry::Occupied(entry) => entry.get().clone(),
                dashmap::mapref::entry::Entry::Vacant(entry) => {
                    let worker = candidate.clone();
                    entry.insert(candidate);
                    self.spawn_guild_event_worker(
                        guild_id,
                        worker.id,
                        receiver,
                        worker.critical_overflow.clone(),
                        worker.critical_notify.clone(),
                    );
                    worker
                }
            }
        };

        if let Err(error) = worker.sender.try_send(event) {
            match error {
                TrySendError::Full(event) if is_critical_runtime_event(&event) => {
                    let queued =
                        queue_critical_overflow(&mut worker.critical_overflow.lock(), event);
                    worker.critical_notify.notify_one();
                    if !queued {
                        warn!(
                            guild_id = guild_id.get(),
                            queue_limit = MAX_CRITICAL_EVENT_OVERFLOW,
                            "critical runtime event overflow is saturated; event identity was not duplicated"
                        );
                    }
                }
                TrySendError::Full(event) => warn!(
                    guild_id = guild_id.get(),
                    event = runtime_event_name(&event),
                    queue_limit = PER_GUILD_EVENT_QUEUE,
                    "dropping replaceable runtime event because the guild queue is full"
                ),
                TrySendError::Closed(_) => {
                    self.inner
                        .event_workers
                        .remove_if(&guild_id, |_, value| value.id == worker.id);
                }
            }
        }
    }

    fn spawn_guild_event_worker(
        &self,
        guild_id: GuildKey,
        worker_id: u64,
        mut receiver: mpsc::Receiver<PlaybackRuntimeEvent>,
        critical_overflow: Arc<Mutex<VecDeque<PlaybackRuntimeEvent>>>,
        critical_notify: Arc<Notify>,
    ) {
        let playback = self.clone();
        tokio::spawn(async move {
            loop {
                let notified = critical_notify.notified();
                let event = if let Ok(event) = receiver.try_recv() {
                    Some(event)
                } else if let Some(event) = critical_overflow.lock().pop_front() {
                    Some(event)
                } else {
                    tokio::select! {
                        event = receiver.recv() => event,
                        _ = notified => continue,
                    }
                };
                let Some(event) = event else { break };
                let disconnected = matches!(event, PlaybackRuntimeEvent::VoiceDisconnected { .. });
                let permit = playback
                    .inner
                    .event_concurrency
                    .clone()
                    .acquire_owned()
                    .await;
                let Ok(_permit) = permit else { break };
                playback.handle_runtime_event(event).await;
                // Runtime events are announced before their async handler so
                // the bridge can quickly clear a finished track. Handlers can
                // then advance the queue or restore the next track, so publish
                // the resulting state as well; otherwise a TrackStarted event
                // racing ahead of the coordinator update can leave clients on
                // a stale "idle" snapshot.
                playback.notify_state(guild_id);
                if disconnected {
                    playback
                        .inner
                        .event_workers
                        .remove_if(&guild_id, |_, value| value.id == worker_id);
                    break;
                }
            }
        });
    }

    async fn handle_runtime_event(&self, event: PlaybackRuntimeEvent) {
        match event {
            PlaybackRuntimeEvent::TrackStarted { .. } => {}
            PlaybackRuntimeEvent::TransitionDue {
                guild_id,
                session_id,
                playback_id,
            } => self.transition(guild_id, session_id, playback_id).await,
            PlaybackRuntimeEvent::TransitionPrefetchDue {
                guild_id,
                session_id,
                playback_id,
            } => {
                self.prefetch_transition(guild_id, session_id, playback_id)
                    .await
            }
            PlaybackRuntimeEvent::TransitionStarted {
                guild_id,
                session_id,
                outgoing_playback_id,
                generation,
                ..
            } => {
                self.transition_started(guild_id, session_id, outgoing_playback_id, generation)
                    .await
            }
            PlaybackRuntimeEvent::TransitionArmFailed {
                guild_id,
                session_id,
                outgoing_playback_id,
                incoming_playback_id,
                generation,
                actual_frame,
                underflow,
                failure_kind,
                reason,
                ..
            } => {
                self.degrade_armed_transition(
                    guild_id,
                    session_id,
                    outgoing_playback_id,
                    incoming_playback_id,
                    generation,
                    actual_frame,
                    underflow,
                    failure_kind,
                    reason,
                )
                .await;
            }
            PlaybackRuntimeEvent::TrackEnded {
                guild_id,
                session_id,
                playback_id,
                reason,
                position,
                source_outcome,
            } => {
                self.handle_track_end(
                    guild_id,
                    session_id,
                    playback_id,
                    reason,
                    position,
                    source_outcome,
                )
                .await;
            }
            PlaybackRuntimeEvent::TrackErrored {
                guild_id,
                session_id,
                playback_id,
                message,
                position,
                source_outcome,
            } => {
                self.handle_track_error(
                    guild_id,
                    session_id,
                    playback_id,
                    position,
                    source_outcome,
                    message.as_ref(),
                )
                .await
            }
            PlaybackRuntimeEvent::VoiceDisconnected { guild_id, reason } => {
                warn!(
                    guild_id = guild_id.get(),
                    reason = reason.as_ref(),
                    "runtime reported voice disconnect"
                );
                self.disconnect_guild(guild_id).await;
            }
        }
    }

    fn next_playback_id(&self) -> PlaybackId {
        PlaybackId::new(self.inner.next_playback_id.fetch_add(1, Ordering::Relaxed))
    }

    fn spawn_analysis(&self, guild_id: GuildKey, session_id: u64, request: TrackRequest) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        if session.id != session_id {
            return;
        }
        let analysis_key = track_analysis_key(&request);
        {
            let mut playback = session.playback.lock();
            if !playback.automix_enabled {
                return;
            }
            if let Some(analysis) = playback.analysis_by_key.get(&analysis_key).cloned() {
                let request_is_current = playback
                    .logical
                    .current()
                    .is_some_and(|current| track_analysis_key(current) == analysis_key);
                if request_is_current {
                    playback.current_analysis = Some(analysis);
                }
                drop(playback);
                if request_is_current && self.automix_enabled(guild_id) {
                    self.spawn_current_automix_rearm(guild_id, session_id);
                }
                return;
            }
            if !playback.analysis_in_flight.insert(analysis_key.clone()) {
                return;
            }
            operational_metrics().record_analysis_queued();
        }

        let coordinator = self.clone();
        let task_key = analysis_key.clone();
        let (start_tx, start_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            if start_rx.await.is_err() {
                return;
            }
            let no_local_cancel = CancellationToken::new();
            if wait_for_available_at(&request, &no_local_cancel, &coordinator.inner.shutdown)
                .await
                .is_err()
            {
                return;
            }
            if !coordinator.session_is_current(guild_id, session_id) {
                return;
            }
            let analysis = coordinator.inner.runtime.analyze_track(&request).await;
            if let Some(session) = coordinator.get_session(guild_id)
                && session.id == session_id
            {
                let mut rearm_current = false;
                let mut playback = session.playback.lock();
                playback.analysis_in_flight.remove(&task_key);
                playback.analysis_tasks.remove(&task_key);
                let request_is_current = playback
                    .logical
                    .current()
                    .is_some_and(|current| track_analysis_key(current) == task_key);
                let request_is_queued_candidate = playback
                    .logical
                    .upcoming_tracks(AUTOMIX_ANALYSIS_LOOKAHEAD)
                    .into_iter()
                    .any(|queued| track_analysis_key(queued) == task_key);
                if playback.automix_enabled
                    && (request_is_current || request_is_queued_candidate)
                    && let Some(analysis) = analysis
                {
                    playback.analysis_by_key.insert(task_key, analysis.clone());
                    if request_is_current {
                        playback.current_analysis = Some(analysis);
                        rearm_current = playback.automix_enabled;
                    }
                }
                drop(playback);
                if rearm_current {
                    coordinator.spawn_current_automix_rearm(guild_id, session_id);
                }
            }
        });
        let mut playback = session.playback.lock();
        if playback.automix_enabled && playback.analysis_in_flight.contains(&analysis_key) {
            playback.analysis_tasks.insert(analysis_key, task);
            let _ = start_tx.send(());
        } else {
            task.abort();
        }
    }

    fn spawn_relevant_analyses(&self, guild_id: GuildKey, session_id: u64) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        if session.id != session_id {
            return;
        }
        let requests = {
            let mut playback = session.playback.lock();
            if !playback.automix_enabled {
                return;
            }
            let requests = playback
                .logical
                .current()
                .into_iter()
                .chain(playback.logical.upcoming_tracks(AUTOMIX_ANALYSIS_LOOKAHEAD))
                .cloned()
                .collect::<Vec<_>>();
            let relevant_keys = requests
                .iter()
                .map(track_analysis_key)
                .collect::<HashSet<_>>();
            let stale_tasks = playback
                .analysis_tasks
                .keys()
                .filter(|key| !relevant_keys.contains(*key))
                .cloned()
                .collect::<Vec<_>>();
            for key in stale_tasks {
                if let Some(task) = playback.analysis_tasks.remove(&key) {
                    task.abort();
                }
                playback.analysis_in_flight.remove(&key);
            }
            playback
                .analysis_by_key
                .retain(|key, _| relevant_keys.contains(key));
            requests
        };
        for request in requests {
            self.spawn_analysis(guild_id, session_id, request);
        }
    }

    fn get_session(&self, guild_id: GuildKey) -> Option<SessionHandle<M::Error, R::Error>> {
        self.inner
            .sessions
            .get(&guild_id)
            .map(|entry| entry.clone())
    }

    fn get_or_create_session(&self, guild_id: GuildKey) -> SessionHandle<M::Error, R::Error> {
        self.inner
            .sessions
            .entry(guild_id)
            .or_insert_with(|| {
                let playback = PlaybackRuntime {
                    automix_enabled: self.inner.automix.enabled,
                    ..PlaybackRuntime::default()
                };
                Arc::new(GuildSession {
                    id: self.inner.next_session_id.fetch_add(1, Ordering::Relaxed),
                    operation: AsyncMutex::new(()),
                    playback: Mutex::new(playback),
                    voice: Mutex::new(GuildVoiceIndex::default()),
                })
            })
            .clone()
    }

    fn session_is_current(&self, guild_id: GuildKey, session_id: u64) -> bool {
        let Some(session) = self.get_session(guild_id) else {
            return false;
        };

        session.id == session_id
    }

    fn register_pending_start_attempt(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        request_id: wotoha_core::TrackRequestId,
        playback_id: PlaybackId,
    ) -> bool {
        let Some(session) = self.get_session(guild_id) else {
            return false;
        };
        if session.id != session_id {
            return false;
        }
        let mut playback = session.playback.lock();
        let Some(pending) = playback
            .pending_start
            .as_mut()
            .filter(|pending| pending.request_id == request_id)
        else {
            return false;
        };
        pending.register_attempt(playback_id);
        true
    }

    async fn enqueue_impl(
        &self,
        guild_id: GuildKey,
        source_url: &str,
    ) -> Result<EnqueueOutcome, PlaybackError<M::Error, R::Error>> {
        self.enqueue_impl_with_source_start(guild_id, source_url, None, None)
            .await
    }

    async fn enqueue_impl_with_requester(
        &self,
        guild_id: GuildKey,
        source_url: &str,
        requested_by: Option<UserKey>,
    ) -> Result<EnqueueOutcome, PlaybackError<M::Error, R::Error>> {
        self.enqueue_impl_with_source_start(guild_id, source_url, requested_by, None)
            .await
    }

    async fn enqueue_impl_with_source_start(
        &self,
        guild_id: GuildKey,
        source_url: &str,
        requested_by: Option<UserKey>,
        source_start: Option<Duration>,
    ) -> Result<EnqueueOutcome, PlaybackError<M::Error, R::Error>> {
        let started = Instant::now();
        let session = self.get_or_create_session(guild_id);
        let session_id = session.id;

        let (sequence, completion) = {
            let _operation = session.operation.lock().await;
            let mut playback = session.playback.lock();
            if playback.pending_enqueues.len() >= MAX_PENDING_ENQUEUES
                || playback.logical.queue().len() >= MAX_QUEUE_LEN
            {
                return Err(PlaybackError::QueueFull);
            }
            let sequence = playback.next_enqueue_seq;
            playback.next_enqueue_seq += 1;
            let (tx, rx) = oneshot::channel();
            playback.pending_enqueues.insert(
                sequence,
                PendingEnqueue {
                    outcome: None,
                    completion: Some(tx),
                    source_start,
                },
            );
            (sequence, rx)
        };
        let reservation = EnqueueReservation {
            session: session.clone(),
            sequence,
        };

        let resolved = self
            .inner
            .media
            .resolve(source_url)
            .await
            .map(|request| request.with_fresh_request_id())
            .map_err(PlaybackError::Resolve);
        let request_id = resolved.as_ref().ok().map(|request| request.request_id);
        if let Some(request_id) = request_id {
            self.inner
                .request_contexts
                .insert((guild_id, request_id), RequestContext { requested_by });
        }
        match &resolved {
            Ok(request) => append_debug_log(format!(
                "voice: media.resolve ok guild_id={} provider={} key={} title={}",
                guild_id.get(),
                request.provider_id.as_ref(),
                request.canonical_key.as_ref(),
                request.metadata.title.as_ref()
            )),
            Err(error) => append_debug_log(format!(
                "voice: media.resolve failed guild_id={} error={error}",
                guild_id.get()
            )),
        }
        if let Err(error) = self
            .finish_enqueue(guild_id, session.clone(), session_id, sequence, resolved)
            .await
        {
            if let Some(request_id) = request_id {
                self.inner.request_contexts.remove(&(guild_id, request_id));
            }
            return Err(error);
        }

        let result = completion
            .await
            .unwrap_or(Err(PlaybackError::SessionExpired));
        drop(reservation);
        operational_metrics().observe_enqueue(started.elapsed());
        result
    }

    pub fn queue_preview(&self, guild_id: GuildKey, limit: usize) -> Option<QueuePreview> {
        let session = self.get_session(guild_id)?;
        let playback = session.playback.lock();
        Some(playback.logical.queue_preview(limit))
    }

    pub fn requester_for(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<UserKey> {
        self.inner
            .request_contexts
            .get(&(guild_id, request_id))
            .and_then(|context| context.requested_by)
    }

    pub fn voice_member_ids(&self, guild_id: GuildKey) -> Vec<UserKey> {
        let Some(session) = self.get_session(guild_id) else {
            return Vec::new();
        };
        let voice = session.voice.lock();
        let Some(bot_channel) = voice.bot_channel else {
            return Vec::new();
        };
        let mut members = voice
            .peers_by_user
            .iter()
            .filter(|(_, channel)| **channel == bot_channel)
            .map(|(user_id, _)| *user_id)
            .collect::<Vec<_>>();
        members.sort_unstable();
        members.truncate(200);
        members
    }

    pub async fn now_playing_snapshot(&self, guild_id: GuildKey) -> Option<NowPlayingSnapshot> {
        let session = self.get_session(guild_id)?;
        let (playback_id, request, handle, current_tempo, resume_position) = {
            let playback = session.playback.lock();
            let request = playback.logical.current()?.clone();
            let playback_id = playback.current_playback_id?;
            let resume_position = playback
                .resume_in_flight
                .as_ref()
                .filter(|resume| {
                    resume.old_playback_id == playback_id && resume.request_id == request.request_id
                })
                .map(|resume| resume.position);
            (
                playback_id,
                request,
                playback.active_handle.clone(),
                playback.current_tempo,
                resume_position,
            )
        };

        let position = match resume_position {
            Some(position) => Some(position),
            None => match handle {
                Some(handle) => handle.position().await,
                None => None,
            },
        };

        let mut playback = session.playback.lock();
        if playback.current_playback_id != Some(playback_id) {
            return None;
        }
        let committed_override = playback.expected_end_override;
        let expected_end_unix_seconds = expected_end_for_snapshot(
            &mut playback.stable_expected_end,
            committed_override,
            playback_id,
            unix_now_seconds(),
            request.metadata.duration,
            position,
            current_tempo,
        );

        Some(NowPlayingSnapshot {
            playback_id,
            request_id: request.request_id,
            provider_id: request.provider_id,
            metadata: request.metadata,
            position,
            expected_end_unix_seconds,
        })
    }

    pub async fn toggle_loop(&self, guild_id: GuildKey) -> Option<bool> {
        self.toggle_loop_for_request_inner(guild_id, None).await
    }

    pub async fn toggle_loop_for_request(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<bool> {
        self.toggle_loop_for_request_inner(guild_id, Some(request_id))
            .await
    }

    async fn toggle_loop_for_request_inner(
        &self,
        guild_id: GuildKey,
        expected_request_id: Option<wotoha_core::TrackRequestId>,
    ) -> Option<bool> {
        let session = self.get_session(guild_id)?;
        let _operation = session.operation.lock().await;
        let (enabled, prepared, cancelled_restart) = {
            let mut playback = session.playback.lock();
            let current = playback.logical.current()?;
            if expected_request_id.is_some_and(|request_id| current.request_id != request_id) {
                return None;
            }
            if playback.automix_enabled {
                playback.automix_enabled = false;
                abort_analysis_tasks(&mut playback);
                playback.logical.disable_loop();
            }
            let prepared = invalidate_prepared_transition(&mut playback);
            let enabled = playback.logical.toggle_loop();
            let cancelled_restart = if enabled {
                None
            } else {
                playback.loop_restart_cancel.take().map(|(_, token)| token)
            };
            (enabled, prepared, cancelled_restart)
        };
        if let Some(token) = cancelled_restart {
            token.cancel();
        }
        if let Some(handle) = prepared {
            handle.stop();
        }
        self.notify_state(guild_id);
        Some(enabled)
    }

    pub async fn skip(&self, guild_id: GuildKey) -> Option<bool> {
        self.skip_for_request_inner(guild_id, None).await
    }

    pub async fn skip_for_request(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<bool> {
        self.skip_for_request_inner(guild_id, Some(request_id))
            .await
    }

    async fn skip_for_request_inner(
        &self,
        guild_id: GuildKey,
        expected_request_id: Option<wotoha_core::TrackRequestId>,
    ) -> Option<bool> {
        let session = self.get_session(guild_id)?;

        let skipped_pending_start = {
            let mut playback = session.playback.lock();
            let current = playback.logical.current()?;
            if expected_request_id.is_some_and(|request_id| current.request_id != request_id) {
                return None;
            }
            if playback.current_playback_id.is_none()
                && playback
                    .pending_start
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == current.request_id)
            {
                let was_looping = playback.logical.disable_loop();
                playback.skip_generation = playback.skip_generation.wrapping_add(1);
                let pending_cancel = playback.pending_start.take().map(|pending| pending.cancel);
                let loop_restart_cancel =
                    playback.loop_restart_cancel.take().map(|(_, token)| token);
                Some((was_looping, pending_cancel, loop_restart_cancel))
            } else {
                None
            }
        };
        if let Some((was_looping, pending_cancel, loop_restart_cancel)) = skipped_pending_start {
            if let Some(token) = pending_cancel {
                token.cancel();
            }
            if let Some(token) = loop_restart_cancel {
                token.cancel();
            }
            self.notify_state(guild_id);
            return Some(was_looping);
        }

        // Loop is mutually exclusive with AutoMix, so its skip path has no
        // transition deck to serialize against. Clear it before waiting for
        // any in-flight end handler; that handler may itself be resolving the
        // looped track and hold the operation lock for the duration.
        let loop_skip = {
            let mut playback = session.playback.lock();
            let current = playback.logical.current()?;
            if expected_request_id.is_some_and(|request_id| current.request_id != request_id) {
                return None;
            }
            if !playback.logical.is_looping() {
                None
            } else {
                playback.logical.disable_loop();
                playback.skip_generation = playback.skip_generation.wrapping_add(1);
                let playback_id = playback.current_playback_id;
                let cancelled_restart = playback.loop_restart_cancel.take().map(|(_, token)| token);
                let handle = playback.active_handle.take();
                let retiring = playback.retiring_handle.take().map(|(_, handle)| handle);
                let fade_abort = playback.fade_abort.take();
                let prepared = invalidate_prepared_transition(&mut playback);
                let resume_cancel = playback.resume_in_flight.take().map(|resume| resume.cancel);
                playback.pending_start = None;
                Some((
                    playback_id,
                    handle,
                    retiring,
                    fade_abort,
                    prepared,
                    cancelled_restart,
                    resume_cancel,
                ))
            }
        };

        if let Some((
            playback_id,
            handle,
            retiring,
            fade_abort,
            prepared,
            cancelled_restart,
            resume_cancel,
        )) = loop_skip
        {
            if let Some(playback_id) = playback_id {
                self.finish_telemetry(guild_id, playback_id, "skipped");
            }
            if let Some(token) = cancelled_restart {
                token.cancel();
            }
            if let Some(token) = resume_cancel {
                token.cancel();
            }
            if let Some(abort) = fade_abort {
                abort.abort();
            }
            if let Some(handle) = handle {
                handle.stop();
            }
            if let Some(handle) = retiring {
                handle.stop();
            }
            if let Some(handle) = prepared {
                handle.stop();
            }

            // If an end handler already cleared the active playback id, its
            // generation check will discard a loop replay and select from the
            // queue. Otherwise start that same id-guarded path ourselves.
            if let Some(playback_id) = playback_id {
                let playback = self.clone();
                let session_id = session.id;
                tokio::spawn(async move {
                    playback
                        .advance(guild_id, session_id, playback_id, TrackEndReason::Stopped)
                        .await;
                    playback.notify_state(guild_id);
                });
            }
            self.notify_state(guild_id);
            return Some(true);
        }

        let (was_looping, playback_id, handle, retiring, fade_abort, prepared, resume_cancel) = {
            let _operation = session.operation.lock().await;
            let mut playback = session.playback.lock();
            let current = playback.logical.current()?;
            if expected_request_id.is_some_and(|request_id| current.request_id != request_id) {
                return None;
            }
            let playback_id = playback.current_playback_id?;
            let was_looping = playback.logical.disable_loop();
            let handle = playback.active_handle.take();
            let retiring = playback.retiring_handle.take().map(|(_, handle)| handle);
            let fade_abort = playback.fade_abort.take();
            let prepared = invalidate_prepared_transition(&mut playback);
            let resume_cancel = playback.resume_in_flight.take().map(|resume| resume.cancel);
            playback.pending_start = None;
            (
                was_looping,
                playback_id,
                handle,
                retiring,
                fade_abort,
                prepared,
                resume_cancel,
            )
        };

        self.finish_telemetry(guild_id, playback_id, "skipped");

        if let Some(token) = resume_cancel {
            token.cancel();
        }

        if let Some(abort) = fade_abort {
            abort.abort();
        }

        if let Some(handle) = handle {
            handle.stop();
        }
        if let Some(handle) = retiring {
            handle.stop();
        }
        if let Some(handle) = prepared {
            handle.stop();
        }

        // Stopping a runtime handle normally produces TrackEnded, but that
        // notification can be delayed behind other runtime events. Schedule
        // the same id-guarded advance directly; a later TrackEnded is harmless.
        let playback = self.clone();
        let session_id = session.id;
        tokio::spawn(async move {
            playback
                .advance(guild_id, session_id, playback_id, TrackEndReason::Stopped)
                .await;
            playback.notify_state(guild_id);
        });

        self.notify_state(guild_id);
        Some(was_looping)
    }

    pub fn has_current_track(&self, guild_id: GuildKey) -> bool {
        let Some(session) = self.get_session(guild_id) else {
            return false;
        };

        let playback = session.playback.lock();
        playback.logical.current().is_some()
    }

    pub fn current_voice_session_id(&self, guild_id: GuildKey) -> Option<u64> {
        self.get_session(guild_id).map(|session| session.id)
    }

    pub async fn toggle_shuffle(&self, guild_id: GuildKey) -> Option<bool> {
        self.toggle_shuffle_for_request_inner(guild_id, None).await
    }

    pub async fn toggle_shuffle_for_request(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<bool> {
        self.toggle_shuffle_for_request_inner(guild_id, Some(request_id))
            .await
    }

    async fn toggle_shuffle_for_request_inner(
        &self,
        guild_id: GuildKey,
        expected_request_id: Option<wotoha_core::TrackRequestId>,
    ) -> Option<bool> {
        let session = self.get_session(guild_id)?;

        let _operation = session.operation.lock().await;
        let (shuffled, prepared) = {
            let mut playback = session.playback.lock();
            let current = playback.logical.current()?;
            if expected_request_id.is_some_and(|request_id| current.request_id != request_id) {
                return None;
            }
            let shuffled = playback.logical.toggle_shuffle();
            let prepared = invalidate_prepared_transition(&mut playback);
            (shuffled, prepared)
        };
        if let Some(handle) = prepared {
            handle.stop();
        }
        self.spawn_relevant_analyses(guild_id, session.id);
        self.notify_state(guild_id);
        Some(shuffled)
    }

    pub fn shuffle_enabled(&self, guild_id: GuildKey) -> bool {
        self.get_session(guild_id)
            .is_some_and(|session| session.playback.lock().logical.is_shuffling())
    }

    pub fn loop_enabled(&self, guild_id: GuildKey) -> bool {
        self.get_session(guild_id)
            .is_some_and(|session| session.playback.lock().logical.is_looping())
    }

    pub async fn toggle_automix(&self, guild_id: GuildKey) -> Option<bool> {
        self.toggle_automix_for_request_inner(guild_id, None).await
    }

    pub async fn toggle_automix_for_request(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<bool> {
        self.toggle_automix_for_request_inner(guild_id, Some(request_id))
            .await
    }

    async fn toggle_automix_for_request_inner(
        &self,
        guild_id: GuildKey,
        expected_request_id: Option<wotoha_core::TrackRequestId>,
    ) -> Option<bool> {
        let session = self.get_session(guild_id)?;
        let _operation = session.operation.lock().await;
        let (enabled, prepared) = {
            let mut playback = session.playback.lock();
            let current = playback.logical.current()?;
            if expected_request_id.is_some_and(|request_id| current.request_id != request_id) {
                return None;
            }
            playback.automix_enabled = !playback.automix_enabled;
            if playback.automix_enabled {
                playback.logical.disable_loop();
            } else {
                abort_analysis_tasks(&mut playback);
            }
            let prepared = invalidate_prepared_transition(&mut playback);
            (playback.automix_enabled, prepared)
        };
        if let Some(handle) = prepared {
            handle.stop();
        }
        if enabled {
            self.spawn_relevant_analyses(guild_id, session.id);
            self.spawn_current_automix_rearm(guild_id, session.id);
        }
        self.notify_state(guild_id);
        Some(enabled)
    }

    fn spawn_current_automix_rearm(&self, guild_id: GuildKey, session_id: u64) {
        let coordinator = self.clone();
        tokio::spawn(async move {
            coordinator
                .rearm_current_automix(guild_id, session_id)
                .await;
        });
    }

    async fn rearm_current_automix(&self, guild_id: GuildKey, session_id: u64) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        let (playback_id, handle, scheduled) = {
            let _operation = session.operation.lock().await;
            if !self.session_is_current(guild_id, session_id) {
                return;
            }
            let playback = session.playback.lock();
            if !playback.automix_enabled
                || playback.automix_rearm_in_progress.is_some()
                || playback.resume_in_flight.is_some()
            {
                return;
            }
            let (Some(playback_id), Some(handle), Some(metadata_duration)) = (
                playback.current_playback_id,
                playback.active_handle.clone(),
                playback
                    .logical
                    .current()
                    .and_then(TrackRequest::automix_duration),
            ) else {
                return;
            };
            let scheduling_duration = playback
                .current_analysis
                .as_ref()
                .map(|analysis| analysis.audible_end.min(metadata_duration))
                .filter(|duration| !duration.is_zero())
                .unwrap_or(metadata_duration);
            let Some(scheduled) = track_transition_timing(&self.inner.automix, scheduling_duration)
            else {
                return;
            };
            (playback_id, handle, scheduled)
        };
        let Some(position) =
            tokio::time::timeout(std::time::Duration::from_secs(2), handle.position())
                .await
                .ok()
                .flatten()
        else {
            return;
        };
        let prefetch_after =
            transition_event_after(scheduled).saturating_sub(TRANSITION_PREPARE_LEAD);
        let transition_window_end = scheduled.transition_after + scheduled.fade_duration;
        if position < prefetch_after || position >= transition_window_end {
            return;
        }
        {
            let _operation = session.operation.lock().await;
            let mut playback = session.playback.lock();
            if playback.current_playback_id != Some(playback_id) || !playback.automix_enabled {
                return;
            }
            if playback.transition_due == Some(playback_id)
                && playback.prepared_transition.is_none()
            {
                playback.transition_due = None;
            }
            playback.automix_rearm_in_progress = Some(playback_id);
        }

        self.prefetch_transition(guild_id, session_id, playback_id)
            .await;

        let should_transition = {
            let _operation = session.operation.lock().await;
            let mut playback = session.playback.lock();
            if playback.automix_rearm_in_progress == Some(playback_id) {
                playback.automix_rearm_in_progress = None;
            }
            playback.current_playback_id == Some(playback_id)
                && playback.automix_enabled
                && playback
                    .prepared_transition
                    .as_ref()
                    .is_some_and(|prepared| prepared.origin_playback_id == playback_id)
        };
        if !should_transition {
            return;
        }
        let still_inside_transition_window =
            tokio::time::timeout(std::time::Duration::from_secs(2), handle.position())
                .await
                .ok()
                .flatten()
                .is_some_and(|position| position < transition_window_end);
        if still_inside_transition_window {
            self.transition(guild_id, session_id, playback_id).await;
        } else {
            let stale = {
                let _operation = session.operation.lock().await;
                let mut playback = session.playback.lock();
                (playback.current_playback_id == Some(playback_id))
                    .then(|| invalidate_prepared_transition(&mut playback))
                    .flatten()
            };
            if let Some(handle) = stale {
                handle.stop();
            }
        }
    }

    pub fn automix_enabled(&self, guild_id: GuildKey) -> bool {
        self.get_session(guild_id)
            .is_some_and(|session| session.playback.lock().automix_enabled)
    }

    pub fn voice_connected(&self, guild_id: GuildKey) -> bool {
        self.get_session(guild_id)
            .is_some_and(|session| session.voice.lock().bot_channel.is_some())
    }

    pub async fn restart_snapshot(&self, guild_id: GuildKey) -> Option<PlaybackRestartSnapshot> {
        let session = self.get_session(guild_id)?;
        let (
            handle,
            current_source_url,
            queued_source_urls,
            looping,
            shuffle_enabled,
            automix_enabled,
            resume_position,
        ) = {
            let playback = session.playback.lock();
            let current = playback.logical.current()?;
            let resume_position = playback
                .resume_in_flight
                .as_ref()
                .filter(|resume| {
                    playback.current_playback_id == Some(resume.old_playback_id)
                        && resume.request_id == current.request_id
                })
                .map(|resume| resume.position);
            (
                playback.active_handle.clone(),
                current.source_url.to_string(),
                playback
                    .logical
                    .queue()
                    .iter()
                    .map(|track| track.source_url.to_string())
                    .collect(),
                playback.logical.is_looping(),
                playback.logical.is_shuffling(),
                playback.automix_enabled,
                resume_position,
            )
        };
        let position = match resume_position {
            Some(position) => position,
            None => match handle {
                Some(handle) => {
                    tokio::time::timeout(std::time::Duration::from_secs(2), handle.position())
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_default()
                }
                None => std::time::Duration::ZERO,
            },
        };
        Some(PlaybackRestartSnapshot {
            current_source_url,
            queued_source_urls,
            position,
            looping,
            shuffle_enabled,
            automix_enabled,
        })
    }

    pub async fn restore_restart_snapshot(
        &self,
        guild_id: GuildKey,
        snapshot: PlaybackRestartSnapshot,
    ) -> bool {
        let mut sources = Vec::with_capacity(snapshot.queued_source_urls.len() + 1);
        sources.push((snapshot.current_source_url.clone(), true));
        sources.extend(
            snapshot
                .queued_source_urls
                .iter()
                .cloned()
                .map(|source_url| (source_url, false)),
        );
        let mut restored_any = false;
        for (source_url, is_original_current) in sources {
            let source_start =
                (is_original_current && !snapshot.position.is_zero()).then_some(snapshot.position);
            if self
                .enqueue_impl_with_source_start(guild_id, &source_url, None, source_start)
                .await
                .is_err()
            {
                continue;
            }
            restored_any = true;
        }
        if !restored_any {
            return false;
        }
        if let Some(session) = self.get_session(guild_id) {
            let _operation = session.operation.lock().await;
            {
                let mut playback = session.playback.lock();
                playback.automix_enabled = snapshot.automix_enabled;
                if !snapshot.automix_enabled {
                    abort_analysis_tasks(&mut playback);
                }
                playback.logical.disable_loop();
                if snapshot.looping && !snapshot.automix_enabled {
                    playback.logical.toggle_loop();
                } else {
                    playback
                        .logical
                        .set_shuffle_enabled(snapshot.shuffle_enabled);
                }
            }
            if snapshot.automix_enabled {
                self.spawn_relevant_analyses(guild_id, session.id);
            }
        }
        self.notify_state(guild_id);
        true
    }

    pub async fn disconnect_guild(&self, guild_id: GuildKey) {
        let session = self
            .inner
            .sessions
            .remove(&guild_id)
            .map(|(_, session)| session);

        if let Some(session) = session {
            let (
                handle,
                active_playback_id,
                retiring,
                retiring_playback_id,
                fade_abort,
                prepared,
                loop_restart_cancel,
                resume_cancel,
                pending_start,
                pending,
            ) = {
                let mut playback = session.playback.lock();
                playback.logical.clear();
                let handle = playback.active_handle.take();
                let active_playback_id = playback.current_playback_id.take();
                let retiring_entry = playback.retiring_handle.take();
                let retiring_playback_id = retiring_entry.as_ref().map(|(id, _)| *id);
                let retiring = retiring_entry.map(|(_, handle)| handle);
                let fade_abort = playback.fade_abort.take();
                let prepared = invalidate_prepared_transition(&mut playback);
                let loop_restart_cancel =
                    playback.loop_restart_cancel.take().map(|(_, token)| token);
                let resume_cancel = playback.resume_in_flight.take().map(|resume| resume.cancel);
                let pending_start = playback.pending_start.take();
                abort_analysis_tasks(&mut playback);
                let pending = drain_pending(&mut playback);
                (
                    handle,
                    active_playback_id,
                    retiring,
                    retiring_playback_id,
                    fade_abort,
                    prepared,
                    loop_restart_cancel,
                    resume_cancel,
                    pending_start,
                    pending,
                )
            };
            session.voice.lock().clear();

            if let Some(playback_id) = active_playback_id {
                self.finish_telemetry(guild_id, playback_id, "disconnected");
            }
            if let Some(playback_id) = retiring_playback_id {
                self.finish_telemetry(guild_id, playback_id, "disconnected");
            }

            if let Some(token) = loop_restart_cancel {
                token.cancel();
            }
            if let Some(token) = resume_cancel {
                token.cancel();
            }
            if let Some(pending_start) = pending_start {
                pending_start.cancel.cancel();
            }
            if let Some(abort) = fade_abort {
                abort.abort();
            }
            if let Some(handle) = handle {
                handle.stop();
            }
            if let Some(handle) = retiring {
                handle.stop();
            }
            if let Some(handle) = prepared {
                handle.stop();
            }
            complete_all(pending, || PlaybackError::SessionExpired);
            self.clear_guild_telemetry(guild_id, session.id, "disconnected");
        }

        if let Err(error) = self.inner.runtime.disconnect_guild(guild_id).await {
            warn!(guild_id = guild_id.get(), error = %error, "failed to disconnect runtime session");
        }
        self.notify_state(guild_id);
    }

    pub fn bootstrap_voice_state(
        &self,
        guild_id: GuildKey,
        bot_channel: ChannelKey,
        peers: Vec<VoicePeerSnapshot>,
    ) -> VoiceUpdateDecision {
        let session = self.get_or_create_session(guild_id);
        let mut voice = session.voice.lock();
        let decision = voice.bootstrap(bot_channel, peers);
        drop(voice);
        self.refresh_telemetry_listeners(guild_id);
        self.notify_state(guild_id);
        decision
    }

    pub fn update_bot_voice_channel(&self, guild_id: GuildKey, new_channel: Option<ChannelKey>) {
        match new_channel {
            Some(channel_id) => {
                let session = self.get_or_create_session(guild_id);
                session.voice.lock().update_bot_channel(Some(channel_id));
                self.refresh_telemetry_listeners(guild_id);
                self.notify_state(guild_id);
            }
            None => self.clear_voice_state(guild_id),
        }
    }

    pub fn clear_voice_state(&self, guild_id: GuildKey) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };

        session.voice.lock().clear();
        self.refresh_telemetry_listeners(guild_id);
        self.notify_state(guild_id);
    }

    pub fn apply_peer_voice_state(
        &self,
        guild_id: GuildKey,
        user_id: UserKey,
        old_channel: Option<ChannelKey>,
        new_channel: Option<ChannelKey>,
    ) -> VoiceUpdateDecision {
        let Some(session) = self.get_session(guild_id) else {
            return VoiceUpdateDecision::Ignore;
        };

        let mut voice = session.voice.lock();
        let decision = voice.apply_peer_update(user_id, old_channel, new_channel);
        drop(voice);
        self.refresh_telemetry_listeners(guild_id);
        self.notify_state(guild_id);
        decision
    }

    pub fn voice_action_access(
        &self,
        guild_id: GuildKey,
        actor_channel: Option<ChannelKey>,
    ) -> VoiceActionAccess {
        let Some(session) = self.get_session(guild_id) else {
            return VoiceActionAccess::NoActiveChannel;
        };

        session.voice.lock().action_access(actor_channel)
    }

    pub fn voice_action_access_for_user(
        &self,
        guild_id: GuildKey,
        user_id: UserKey,
    ) -> VoiceActionAccess {
        let Some(session) = self.get_session(guild_id) else {
            return VoiceActionAccess::NoActiveChannel;
        };
        let voice = session.voice.lock();
        voice.action_access(voice.peers_by_user.get(&user_id).copied())
    }

    async fn finish_enqueue(
        &self,
        guild_id: GuildKey,
        session: SessionHandle<M::Error, R::Error>,
        session_id: u64,
        sequence: u64,
        resolved: Result<TrackRequest, PlaybackError<M::Error, R::Error>>,
    ) -> Result<(), PlaybackError<M::Error, R::Error>> {
        let _operation = session.operation.lock().await;

        if !self.session_is_current(guild_id, session_id) {
            let completion = remove_pending(&session, sequence);
            if let Some(completion) = completion {
                let _ = completion.send(Err(PlaybackError::SessionExpired));
            }
            return Err(PlaybackError::SessionExpired);
        }

        {
            let mut playback = session.playback.lock();
            let Some(pending) = playback.pending_enqueues.get_mut(&sequence) else {
                return Err(PlaybackError::SessionExpired);
            };
            pending.outcome = Some(resolved);
        }

        drop(_operation);
        self.flush_ready_prefix(guild_id, &session, session_id)
            .await;
        self.notify_state(guild_id);
        Ok(())
    }

    async fn flush_ready_prefix(
        &self,
        guild_id: GuildKey,
        session: &SessionHandle<M::Error, R::Error>,
        session_id: u64,
    ) {
        loop {
            let start_cancel = CancellationToken::new();
            let action = {
                let _operation = session.operation.lock().await;
                if !self.session_is_current(guild_id, session_id) {
                    return;
                }
                let mut playback = session.playback.lock();
                let action = if playback.logical.current().is_none()
                    && !playback.logical.queue().is_empty()
                {
                    playback.logical.prepare_next_track().map_or_else(
                        || take_flush_action(&mut playback),
                        |request| FlushAction::StartCurrent {
                            completion: None,
                            request,
                            source_start: None,
                        },
                    )
                } else {
                    take_flush_action(&mut playback)
                };
                if let FlushAction::StartCurrent { request, .. } = &action {
                    playback.pending_start = Some(PendingStart {
                        request_id: request.request_id,
                        cancel: start_cancel.clone(),
                        playback_ids: Vec::with_capacity(MAX_PLAYBACK_START_ATTEMPTS),
                        ended_playback_ids: Vec::with_capacity(MAX_PLAYBACK_START_ATTEMPTS),
                    });
                }
                action
            };

            match action {
                FlushAction::WaitForEarlier => return,
                FlushAction::CommitQueued {
                    mut completion,
                    request,
                } => {
                    self.spawn_relevant_analyses(guild_id, session_id);
                    if let Some(completion) = completion.take() {
                        let _ = completion.send(Ok(EnqueueOutcome {
                            now_playing: false,
                            request,
                        }));
                    }
                }
                FlushAction::Fail {
                    mut completion,
                    error,
                } => {
                    if let Some(completion) = completion.take() {
                        let _ = completion.send(Err(error));
                    }
                }
                FlushAction::StartCurrent {
                    mut completion,
                    request,
                    source_start,
                } => {
                    let result = self
                        .play_request(
                            guild_id,
                            session_id,
                            &request,
                            PlayRequestOptions {
                                initial_gain: 1.0,
                                enqueue_type_override: None,
                                source_start,
                            },
                            &start_cancel,
                        )
                        .await;
                    let _operation = session.operation.lock().await;
                    if !self.session_is_current(guild_id, session_id) {
                        if let Ok(started) = result {
                            started.handle.stop();
                        }
                        return;
                    }
                    let mut playback = session.playback.lock();
                    let ended_before_commit = result.as_ref().is_ok_and(|started| {
                        playback
                            .pending_start
                            .as_ref()
                            .filter(|pending| pending.request_id == request.request_id)
                            .is_some_and(|pending| pending.ended(started.playback_id))
                    });
                    if playback
                        .pending_start
                        .as_ref()
                        .is_some_and(|pending| pending.request_id == request.request_id)
                    {
                        playback.pending_start = None;
                    }
                    match result {
                        Ok(started) if start_cancel.is_cancelled() => {
                            started.handle.stop();
                            playback.logical.clear_current();
                            playback.current_playback_id = None;
                            if let Some(completion) = completion.take() {
                                let _ = completion.send(Err(PlaybackError::TrackSkipped));
                            }
                        }
                        Ok(started) => {
                            playback.current_playback_id = Some(started.playback_id);
                            playback.active_handle = Some(started.handle);
                            playback.current_analysis = started.analysis.clone();
                            playback.current_gain = started.base_gain;
                            if let Some(analysis) = started.analysis {
                                playback
                                    .analysis_by_key
                                    .insert(track_analysis_key(&request), analysis);
                            }
                            drop(playback);
                            drop(_operation);
                            self.spawn_relevant_analyses(guild_id, session_id);
                            let ended_playback_id =
                                ended_before_commit.then_some(started.playback_id);
                            if let Some(completion) = completion.take() {
                                let _ = completion.send(Ok(EnqueueOutcome {
                                    now_playing: true,
                                    request,
                                }));
                            }
                            if let Some(playback_id) = ended_playback_id {
                                let coordinator = self.clone();
                                tokio::spawn(async move {
                                    coordinator
                                        .advance(
                                            guild_id,
                                            session_id,
                                            playback_id,
                                            TrackEndReason::Completed,
                                        )
                                        .await;
                                    coordinator.notify_state(guild_id);
                                });
                            }
                            continue;
                        }
                        Err(PlaybackError::TrackSkipped) => {
                            playback.logical.disable_loop();
                            playback.logical.clear_current();
                            playback.current_playback_id = None;
                            if let Some(completion) = completion.take() {
                                let _ = completion.send(Err(PlaybackError::TrackSkipped));
                            }
                        }
                        Err(PlaybackError::Shutdown) => {
                            let pending = drain_pending(&mut playback);
                            drop(playback);
                            if let Some(completion) = completion.take() {
                                let _ = completion.send(Err(PlaybackError::Shutdown));
                            }
                            complete_all(pending, || PlaybackError::Shutdown);
                            return;
                        }
                        Err(PlaybackError::SessionExpired) => {
                            playback.logical.clear_current();
                            playback.current_playback_id = None;
                            let pending = drain_pending(&mut playback);
                            drop(playback);
                            if let Some(completion) = completion.take() {
                                let _ = completion.send(Err(PlaybackError::SessionExpired));
                            }
                            complete_all(pending, || PlaybackError::SessionExpired);
                            return;
                        }
                        Err(PlaybackError::Runtime(error)) => {
                            playback.logical.disable_loop();
                            playback.logical.clear_current();
                            playback.current_playback_id = None;
                            if let Some(completion) = completion.take() {
                                let _ = completion.send(Err(PlaybackError::Runtime(error)));
                            }
                        }
                        Err(PlaybackError::Resolve(error)) => {
                            playback.logical.disable_loop();
                            playback.logical.clear_current();
                            playback.current_playback_id = None;
                            if let Some(completion) = completion.take() {
                                let _ = completion.send(Err(PlaybackError::Resolve(error)));
                            }
                        }
                        Err(PlaybackError::QueueFull) => {
                            playback.logical.disable_loop();
                            playback.logical.clear_current();
                            playback.current_playback_id = None;
                            if let Some(completion) = completion.take() {
                                let _ = completion.send(Err(PlaybackError::QueueFull));
                            }
                        }
                    }
                    drop(playback);
                }
            }
        }
    }

    async fn handle_track_end(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        reason: TrackEndReason,
        position: Option<Duration>,
        source_outcome: TrackEndSourceOutcome,
    ) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        if session.id != session_id {
            return;
        }
        let current_request = {
            let playback = session.playback.lock();
            (playback.current_playback_id == Some(playback_id))
                .then(|| playback.logical.current().cloned())
                .flatten()
        };
        let classification = current_request.as_ref().map_or(
            EndClassification {
                abnormal: false,
                metadata_mismatch: false,
            },
            |request| {
                classify_track_end(reason, position, request.metadata.duration, source_outcome)
            },
        );
        if let Some(request) = current_request.as_ref() {
            if classification.abnormal {
                warn!(
                    guild_id = guild_id.get(),
                    session_id,
                    playback_id = playback_id.get(),
                    provider_id = request.provider_id.as_ref(),
                    canonical_key = request.canonical_key.as_ref(),
                    position_ms = position.map(|value| value.as_millis()),
                    duration_ms = request.metadata.duration.map(|value| value.as_millis()),
                    outcome = ?source_outcome,
                    error_kind = ?source_outcome.error_kind(),
                    "track ended before its reported duration"
                );
                match self
                    .try_resume(guild_id, session_id, playback_id, request, position)
                    .await
                {
                    ResumeOutcome::Resumed | ResumeOutcome::StaleOrCancelled => return,
                    ResumeOutcome::GivenUp => {
                        self.notify_failed_request(guild_id, session_id, request.request_id);
                    }
                }
            } else if classification.metadata_mismatch {
                warn!(
                    guild_id = guild_id.get(),
                    session_id,
                    playback_id = playback_id.get(),
                    provider_id = request.provider_id.as_ref(),
                    canonical_key = request.canonical_key.as_ref(),
                    position_ms = position.map(|value| value.as_millis()),
                    duration_ms = request.metadata.duration.map(|value| value.as_millis()),
                    outcome = ?source_outcome,
                    error_kind = ?source_outcome.error_kind(),
                    "track source ended before metadata duration"
                );
            }
        }
        self.finish_telemetry(
            guild_id,
            playback_id,
            match reason {
                TrackEndReason::Completed => "completed",
                TrackEndReason::Stopped => "stopped",
            },
        );
        self.advance(guild_id, session_id, playback_id, reason)
            .await;
    }

    fn notify_failed_request(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        request_id: wotoha_core::TrackRequestId,
    ) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        if session.id != session_id {
            return;
        }
        let notice = {
            let mut playback = session.playback.lock();
            let Some(request) = playback.logical.current().cloned() else {
                return;
            };
            if request.request_id != request_id
                || !playback.failed_notice_requests.insert(request_id)
            {
                return;
            }
            let looping = playback.logical.is_looping();
            PlaybackNotice {
                guild_id,
                title: request.metadata.title.clone(),
                next_track_follows: looping || playback.logical.peek_next_track().is_some(),
                looping,
            }
        };
        if self.inner.playback_notices.send(notice).is_err() {
            info!(
                guild_id = guild_id.get(),
                "playback failure notice had no listener"
            );
        }
    }

    async fn try_resume(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        old_playback_id: PlaybackId,
        request: &TrackRequest,
        position: Option<Duration>,
    ) -> ResumeOutcome {
        let Some(session) = self.get_session(guild_id) else {
            return ResumeOutcome::StaleOrCancelled;
        };
        if session.id != session_id {
            return ResumeOutcome::StaleOrCancelled;
        }
        let Some(position) = position else {
            return ResumeOutcome::GivenUp;
        };
        if !is_seekable_restore_source(request)
            || request
                .metadata
                .duration
                .is_some_and(|duration| position >= duration)
        {
            return ResumeOutcome::GivenUp;
        }

        let cancel = CancellationToken::new();
        let generation = self.next_playback_id();
        let (prepared, pending_prefetch) = {
            let _operation = session.operation.lock().await;
            if !self.session_is_current(guild_id, session_id) {
                return ResumeOutcome::StaleOrCancelled;
            }
            let mut playback = session.playback.lock();
            if playback.current_playback_id != Some(old_playback_id)
                || playback.logical.current().map(|current| current.request_id)
                    != Some(request.request_id)
                || playback.resume_in_flight.is_some()
            {
                return ResumeOutcome::StaleOrCancelled;
            }
            let progress = playback
                .resume_progress
                .filter(|progress| progress.request_id == request.request_id)
                .unwrap_or(ResumeProgress {
                    request_id: request.request_id,
                    attempts: 0,
                    last_position: None,
                });
            if progress.attempts >= 3
                || progress
                    .last_position
                    .is_some_and(|last| position.saturating_sub(last) < Duration::from_secs(5))
            {
                playback.resume_progress = Some(progress);
                return ResumeOutcome::GivenUp;
            }
            playback.resume_progress = Some(ResumeProgress {
                request_id: request.request_id,
                attempts: progress.attempts + 1,
                last_position: Some(position),
            });
            playback.resume_in_flight = Some(ResumeInFlight {
                generation: generation.get(),
                request_id: request.request_id,
                old_playback_id,
                position,
                cancel: cancel.clone(),
            });
            playback.pending_start = Some(PendingStart {
                request_id: request.request_id,
                cancel: cancel.clone(),
                playback_ids: Vec::with_capacity(MAX_PLAYBACK_START_ATTEMPTS),
                ended_playback_ids: Vec::with_capacity(MAX_PLAYBACK_START_ATTEMPTS),
            });
            playback.transition_due = None;
            playback.automix_rearm_in_progress = None;
            bump_prefetch_generation(&mut playback);
            let prepared = invalidate_prepared_transition(&mut playback);
            (prepared, playback.pending_prefetch.take())
        };
        if let Some((_, token)) = pending_prefetch {
            token.cancel();
        }
        if let Some(handle) = prepared {
            handle.stop();
        }

        let resume_result = tokio::select! {
            biased;
            _ = self.inner.shutdown.cancelled() => Err(PlaybackError::Shutdown),
            _ = cancel.cancelled() => Err(PlaybackError::TrackSkipped),
            result = self.play_request_inner(
                guild_id,
                session_id,
                request,
                PlayRequestOptions {
                    initial_gain: 1.0,
                    enqueue_type_override: None,
                    source_start: Some(position),
                },
                &cancel,
                Some(old_playback_id),
            ) => result,
        };
        let _operation = session.operation.lock().await;
        if !self.session_is_current(guild_id, session_id) {
            if let Ok(started) = resume_result {
                started.handle.stop();
            }
            return ResumeOutcome::StaleOrCancelled;
        }
        let mut playback = session.playback.lock();
        let still_current = playback.current_playback_id == Some(old_playback_id)
            && playback.logical.current().map(|current| current.request_id)
                == Some(request.request_id)
            && playback.resume_in_flight.as_ref().is_some_and(|resume| {
                resume.generation == generation.get()
                    && resume.old_playback_id == old_playback_id
                    && resume.request_id == request.request_id
            });
        if !still_current || cancel.is_cancelled() || self.inner.shutdown.is_cancelled() {
            if let Ok(started) = resume_result {
                started.handle.stop();
            }
            if playback
                .resume_in_flight
                .as_ref()
                .is_some_and(|resume| resume.generation == generation.get())
            {
                playback.resume_in_flight = None;
                playback.pending_start = None;
            }
            return ResumeOutcome::StaleOrCancelled;
        }
        match resume_result {
            Ok(started) => {
                playback.current_playback_id = Some(started.playback_id);
                let old_handle = playback.active_handle.replace(started.handle.clone());
                playback.current_analysis = started.analysis.clone();
                playback.current_gain = started.base_gain;
                playback.current_tempo = None;
                playback.stable_expected_end = None;
                playback.expected_end_override = None;
                playback.resume_in_flight = None;
                playback.pending_start = None;
                self.transfer_telemetry(guild_id, session_id, old_playback_id, started.playback_id);
                drop(playback);
                if let Some(handle) = old_handle {
                    handle.stop();
                }
                info!(
                    guild_id = guild_id.get(),
                    session_id,
                    previous_playback_id = old_playback_id.get(),
                    playback_id = started.playback_id.get(),
                    request_id = request.request_id.get(),
                    resume_position_ms = position.as_millis(),
                    "resumed playback after an interrupted source"
                );
                self.spawn_relevant_analyses(guild_id, session_id);
                self.notify_state(guild_id);
                ResumeOutcome::Resumed
            }
            Err(error) => {
                playback.resume_in_flight = None;
                playback.pending_start = None;
                if matches!(
                    error,
                    PlaybackError::TrackSkipped
                        | PlaybackError::Shutdown
                        | PlaybackError::SessionExpired
                ) {
                    ResumeOutcome::StaleOrCancelled
                } else {
                    warn!(
                        guild_id = guild_id.get(),
                        session_id,
                        playback_id = old_playback_id.get(),
                        error = %error,
                        "resuming interrupted playback failed"
                    );
                    ResumeOutcome::GivenUp
                }
            }
        }
    }

    async fn advance(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        reason: TrackEndReason,
    ) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        if session.id != session_id {
            return;
        }

        let mut operation = Some(session.operation.lock().await);
        if !self.session_is_current(guild_id, session_id) {
            return;
        }

        let failed_prefetch = {
            let mut playback = session.playback.lock();
            let matches_prefetch = playback
                .prepared_transition
                .as_ref()
                .is_some_and(|prepared| prepared.incoming.playback_id == playback_id);
            if matches_prefetch {
                bump_prefetch_generation(&mut playback);
                playback.fallback_replacement_generation = None;
                playback
                    .prepared_transition
                    .take()
                    .map(|prepared| prepared.incoming.handle)
            } else {
                None
            }
        };
        if let Some(handle) = failed_prefetch {
            handle.stop();
            return;
        }

        let ended_pending_start = {
            let mut playback = session.playback.lock();
            if playback.current_playback_id == Some(playback_id) {
                false
            } else if let Some(pending) = playback.pending_start.as_mut() {
                if pending.playback_ids.contains(&playback_id) {
                    pending.record_end(playback_id);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if ended_pending_start {
            return;
        }

        // A natural end can race the delayed TransitionDue event.  If the
        // prepared deck still belongs to this outgoing track and the logical
        // queue has not changed, promote that deck directly instead of
        // discarding its trimmed cue and starting the same request at zero.
        let prepared_handoff = {
            let mut playback = session.playback.lock();
            let matches_current = playback.current_playback_id == Some(playback_id)
                && playback.automix_enabled
                && playback
                    .prepared_transition
                    .as_ref()
                    .is_some_and(|prepared| {
                        prepared.origin_playback_id == playback_id
                            && playback.logical.peek_next_track() == Some(&prepared.next)
                    });
            if !matches_current {
                None
            } else {
                let Some(outgoing) = playback.active_handle.clone() else {
                    return;
                };
                let Some(prepared) = playback.prepared_transition.take() else {
                    return;
                };
                let outgoing_request_id =
                    playback.logical.current().map(|request| request.request_id);
                playback.fallback_replacement_generation = None;
                playback.active_handle = Some(prepared.incoming.handle.clone());
                let previous_retiring = playback
                    .retiring_handle
                    .replace((playback_id, outgoing.clone()));
                let incoming_playback_id = prepared.incoming.playback_id;
                let incoming_gain = prepared.incoming_gain;
                self.begin_telemetry_start(guild_id, session_id, incoming_playback_id);
                playback.logical.prepare_next_track();
                playback.logical.replace_current(prepared.next.clone());
                playback.current_playback_id = Some(incoming_playback_id);
                playback.current_analysis = prepared.incoming_analysis.clone();
                playback.current_gain = incoming_gain;
                playback.current_tempo = prepared
                    .tempo_envelope
                    .map(|envelope| (prepared.source_start, envelope));
                playback.transition_due = None;
                Some((prepared, outgoing, previous_retiring, outgoing_request_id))
            }
        };
        if let Some((prepared, outgoing, previous_retiring, outgoing_request_id)) = prepared_handoff
        {
            self.finish_telemetry(guild_id, playback_id, "completed");
            if let Some(request_id) = outgoing_request_id {
                self.inner.request_contexts.remove(&(guild_id, request_id));
                let mut playback = session.playback.lock();
                playback.failed_notice_requests.remove(&request_id);
                if playback
                    .resume_progress
                    .is_some_and(|progress| progress.request_id == request_id)
                {
                    playback.resume_progress = None;
                }
            }
            self.start_telemetry(
                guild_id,
                session_id,
                prepared.incoming.playback_id,
                &prepared.next,
                None,
            );
            cancel_prepared_equalizer(&prepared, Some(&outgoing));
            if let Some((_, handle)) = previous_retiring {
                handle.stop();
            }
            outgoing.stop();
            prepared.incoming.handle.set_volume(prepared.incoming_gain);
            // A natural end is already the delayed fallback boundary.  The
            // runtime has not provided an atomic shared-frame barrier here,
            // so always use the ordinary resume path; a BeatMatched plan can
            // only reach this point from a test/runtime that explicitly owns
            // such a barrier and must not be started early by this handoff.
            prepared.incoming.handle.resume();
            {
                let mut playback = session.playback.lock();
                if playback
                    .retiring_handle
                    .as_ref()
                    .is_some_and(|(id, _)| *id == playback_id)
                {
                    playback.retiring_handle = None;
                }
            }
            self.spawn_relevant_analyses(guild_id, session_id);
            return;
        }

        info!(
            guild_id = guild_id.get(),
            session_id,
            playback_id = playback_id.get(),
            reason = ?reason,
            "runtime reported track end"
        );

        let mut expected_playback_id = Some(playback_id);

        loop {
            let start_cancel = CancellationToken::new();
            let (
                next,
                prepared,
                skip_generation,
                loop_repeat,
                loop_restart_cancel,
                ended_request_id,
            ) = {
                let mut playback = session.playback.lock();
                if playback.current_playback_id != expected_playback_id {
                    return;
                }
                let loop_repeat = playback.logical.is_looping();
                let ended_request_id = playback.logical.current().map(|request| request.request_id);
                if loop_repeat {
                    playback.resume_progress = None;
                }
                let skip_generation = playback.skip_generation;
                let loop_restart_cancel = if loop_repeat {
                    let token = CancellationToken::new();
                    if let Some((_, previous)) = playback
                        .loop_restart_cancel
                        .replace((skip_generation, token.clone()))
                    {
                        previous.cancel();
                    }
                    Some(token)
                } else {
                    None
                };
                playback.active_handle = None;
                playback.current_playback_id = None;
                playback.current_analysis = None;
                playback.current_gain = 1.0;
                playback.current_tempo = None;
                let prepared = invalidate_prepared_transition(&mut playback);
                let next = playback.logical.prepare_next_track();
                if let Some(next) = next.as_ref() {
                    playback.pending_start = Some(PendingStart {
                        request_id: next.request_id,
                        cancel: start_cancel.clone(),
                        playback_ids: Vec::with_capacity(MAX_PLAYBACK_START_ATTEMPTS),
                        ended_playback_ids: Vec::with_capacity(MAX_PLAYBACK_START_ATTEMPTS),
                    });
                }
                (
                    next,
                    prepared,
                    skip_generation,
                    loop_repeat,
                    loop_restart_cancel,
                    ended_request_id,
                )
            };
            if !loop_repeat && let Some(request_id) = ended_request_id {
                self.inner.request_contexts.remove(&(guild_id, request_id));
                let mut playback = session.playback.lock();
                playback.failed_notice_requests.remove(&request_id);
                if playback
                    .resume_progress
                    .is_some_and(|progress| progress.request_id == request_id)
                {
                    playback.resume_progress = None;
                }
            }
            if let Some(handle) = prepared {
                handle.stop();
            }

            let Some(next) = next else {
                if loop_restart_cancel.is_some() {
                    let mut playback = session.playback.lock();
                    if playback
                        .loop_restart_cancel
                        .as_ref()
                        .is_some_and(|(generation, _)| *generation == skip_generation)
                    {
                        playback.loop_restart_cancel = None;
                    }
                }
                if let Some(history) = self.inner.session_history.read().clone() {
                    history.queue_idle(guild_id.get(), session_id);
                }
                return;
            };

            drop(operation.take());
            let play_result = if let Some(token) = loop_restart_cancel.as_ref() {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => Err(PlaybackError::TrackSkipped),
                    result = self.play_request(
                        guild_id,
                        session_id,
                        &next,
                        PlayRequestOptions {
                            initial_gain: 1.0,
                            enqueue_type_override: loop_repeat.then_some("loop"),
                            source_start: None,
                        },
                        &start_cancel,
                    ) => result,
                }
            } else {
                self.play_request(
                    guild_id,
                    session_id,
                    &next,
                    PlayRequestOptions {
                        initial_gain: 1.0,
                        enqueue_type_override: loop_repeat.then_some("loop"),
                        source_start: None,
                    },
                    &start_cancel,
                )
                .await
            };
            operation = Some(session.operation.lock().await);
            if !self.session_is_current(guild_id, session_id) {
                if let Ok(started) = play_result {
                    started.handle.stop();
                }
                return;
            }
            let play_result = match play_result {
                Ok(started) if start_cancel.is_cancelled() => {
                    started.handle.stop();
                    Err(PlaybackError::TrackSkipped)
                }
                result => result,
            };
            let ended_before_commit = {
                let mut playback = session.playback.lock();
                let ended_before_commit = play_result.as_ref().is_ok_and(|started| {
                    playback
                        .pending_start
                        .as_ref()
                        .filter(|pending| pending.request_id == next.request_id)
                        .is_some_and(|pending| pending.ended(started.playback_id))
                });
                if playback
                    .pending_start
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == next.request_id)
                {
                    playback.pending_start = None;
                }
                ended_before_commit
            };
            if loop_restart_cancel.is_some() {
                let mut playback = session.playback.lock();
                if playback
                    .loop_restart_cancel
                    .as_ref()
                    .is_some_and(|(generation, _)| *generation == skip_generation)
                {
                    playback.loop_restart_cancel = None;
                }
            }

            match play_result {
                Ok(started) => {
                    let skipped_loop_replay = {
                        let mut playback = session.playback.lock();
                        if loop_repeat && playback.skip_generation != skip_generation {
                            true
                        } else {
                            playback.logical.replace_current(next);
                            playback.current_playback_id = Some(started.playback_id);
                            playback.active_handle = Some(started.handle.clone());
                            playback.current_analysis = started.analysis.clone();
                            playback.current_gain = started.base_gain;
                            if let (Some(current), Some(analysis)) =
                                (playback.logical.current(), started.analysis)
                            {
                                let key = track_analysis_key(current);
                                playback.analysis_by_key.insert(key, analysis);
                            }
                            false
                        }
                    };
                    if skipped_loop_replay {
                        started.handle.stop();
                        expected_playback_id = None;
                        continue;
                    }
                    self.spawn_relevant_analyses(guild_id, session_id);
                    if ended_before_commit {
                        expected_playback_id = Some(started.playback_id);
                        continue;
                    }
                    return;
                }
                Err(PlaybackError::Shutdown) => return,
                Err(PlaybackError::SessionExpired) => return,
                Err(PlaybackError::TrackSkipped) => {
                    let mut playback = session.playback.lock();
                    playback.logical.clear_current();
                    playback.current_playback_id = None;
                    expected_playback_id = None;
                }
                Err(PlaybackError::Runtime(error)) => {
                    warn!(guild_id = guild_id.get(), error = %error, "runtime failed to start next track");
                    let mut playback = session.playback.lock();
                    playback.logical.disable_loop();
                    playback.logical.clear_current();
                    playback.current_playback_id = None;
                    expected_playback_id = None;
                }
                Err(error) => {
                    warn!(guild_id = guild_id.get(), error = %error, "failed to start next track");
                    let mut playback = session.playback.lock();
                    playback.logical.disable_loop();
                    playback.logical.clear_current();
                    playback.current_playback_id = None;
                    expected_playback_id = None;
                }
            }
        }
    }

    async fn handle_track_error(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        position: Option<Duration>,
        source_outcome: TrackEndSourceOutcome,
        message: &str,
    ) {
        warn!(
            guild_id = guild_id.get(),
            session_id,
            playback_id = playback_id.get(),
            message,
            position_ms = position.map(|value| value.as_millis()),
            source_outcome = ?source_outcome,
            "runtime reported track error"
        );
        let request = self.get_session(guild_id).and_then(|session| {
            (session.id == session_id)
                .then(|| {
                    let playback = session.playback.lock();
                    (playback.current_playback_id == Some(playback_id))
                        .then(|| playback.logical.current().cloned())
                        .flatten()
                })
                .flatten()
        });
        if let Some(request) = request.as_ref()
            && track_error_is_abnormal(position, request.metadata.duration)
        {
            match self
                .try_resume(guild_id, session_id, playback_id, request, position)
                .await
            {
                ResumeOutcome::Resumed | ResumeOutcome::StaleOrCancelled => return,
                ResumeOutcome::GivenUp => {
                    self.notify_failed_request(guild_id, session_id, request.request_id);
                }
            }
        }
        self.finish_telemetry(guild_id, playback_id, "error");
        self.advance(guild_id, session_id, playback_id, TrackEndReason::Completed)
            .await;
    }

    async fn prefetch_transition(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
    ) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        let (
            generation,
            next,
            timing,
            event_after,
            current_tempo,
            outgoing_request,
            prefetch_cancel,
        ) = {
            let _operation = session.operation.lock().await;
            if !self.session_is_current(guild_id, session_id) {
                return;
            }
            let mut playback = session.playback.lock();
            if playback.current_playback_id != Some(playback_id) {
                return;
            }
            if playback.resume_in_flight.is_some()
                || !playback.automix_enabled
                || playback.transition_due == Some(playback_id)
                || playback.fallback_replacement_generation.is_some()
            {
                return;
            }
            let Some(outgoing_duration) = playback
                .logical
                .current()
                .and_then(TrackRequest::automix_duration)
            else {
                return;
            };
            let Some(next) = playback.logical.peek_next_track().cloned() else {
                return;
            };
            let Some(incoming_duration) = next.automix_duration() else {
                return;
            };
            let Some(timing) = plan_transition_timing(
                outgoing_duration,
                incoming_duration,
                self.inner.automix.crossfade,
            ) else {
                return;
            };
            let Some(scheduled) = track_transition_timing(&self.inner.automix, outgoing_duration)
            else {
                return;
            };
            bump_prefetch_generation(&mut playback);
            let generation = playback.prefetch_generation;
            let prefetch_cancel = CancellationToken::new();
            playback.pending_prefetch = Some((generation, prefetch_cancel.clone()));
            let event_after = transition_event_after(scheduled);
            (
                generation,
                next,
                timing,
                event_after,
                playback.current_tempo,
                playback.logical.current().cloned(),
                prefetch_cancel,
            )
        };

        let mut prepared = match self.inner.media.prepare_playback(&next).await {
            Ok(prepared) => prepared.with_request_id(next.request_id),
            Err(error) => {
                warn!(guild_id = guild_id.get(), error = %error, "AutoMix failed to prefetch next track");
                return;
            }
        };
        if wait_for_available_at(&prepared, &prefetch_cancel, &self.inner.shutdown)
            .await
            .is_err()
        {
            return;
        }
        if !self.session_is_current(guild_id, session_id) {
            return;
        }
        prepared.prepared = prepared.prepared.clone().with_available_at_unix(None);
        let (outgoing_analysis, incoming_cached_analysis) = {
            let playback = session.playback.lock();
            if playback.current_playback_id != Some(playback_id)
                || playback.prefetch_generation != generation
                || playback.transition_due == Some(playback_id)
                || !playback.automix_enabled
            {
                return;
            }
            (
                playback.current_analysis.clone(),
                playback
                    .analysis_by_key
                    .get(&track_analysis_key(&next))
                    .cloned(),
            )
        };
        let incoming_cached_analysis = match incoming_cached_analysis {
            Some(analysis) => Some(analysis),
            None => {
                self.inner
                    .runtime
                    .cached_track_analysis_async(&prepared)
                    .await
            }
        };
        let incoming_id = self.next_playback_id();
        let outgoing_frame_support = {
            let playback = session.playback.lock();
            playback
                .active_handle
                .as_ref()
                .map(|handle| handle.frame_scheduled_transition_support())
        };
        let incoming_analysis = if incoming_cached_analysis.is_some() {
            incoming_cached_analysis.clone()
        } else {
            self.inner.runtime.analyze_track(&prepared).await
        };
        let mut timing = timing;
        let mut transition_after = timing.transition_after;
        let mut transition_kind = TransitionKind::Crossfade;
        // A transition may use analysis that was already cached before this
        // handoff was prepared.  It must not turn the detailed AutoMix
        // analysis just performed above into a new blocking loudness path.
        let incoming_gain =
            loudness_normalization_gain(&self.inner.loudness, incoming_cached_analysis.as_ref());
        let outgoing_gain =
            loudness_normalization_gain(&self.inner.loudness, outgoing_analysis.as_ref());
        let mut outgoing_equalizer_transition = None;
        let mut options =
            track_start_options(&self.inner.automix, prepared.automix_duration(), 0.0);
        let mut playback_refresh_attempted = false;
        let mut guarded_plan = outgoing_analysis
            .as_ref()
            .zip(incoming_analysis.as_ref())
            .map(|(outgoing, incoming)| {
                plan_guarded_transition_with_base_gains(
                    outgoing,
                    incoming,
                    &self.inner.automix,
                    outgoing_gain,
                    incoming_gain,
                )
            });
        let v1_kind_for_metrics = guarded_plan.as_ref().map(|plan| plan.plan.kind);
        if !matches!(self.inner.automix_planner_mode, AutoMixPlannerMode::Legacy)
            && let Some(outgoing_request) = outgoing_request.as_ref()
        {
            let mut outgoing_v2 = self
                .inner
                .runtime
                .cached_track_analysis_v2(outgoing_request);
            let mut incoming_v2 = self.inner.runtime.cached_track_analysis_v2(&prepared);
            // Shadow deliberately observes only the analysis already produced
            // by V1. V2 mode may fill a cache miss from the native V2 cache or
            // the runtime's single-flight analysis path.
            if matches!(self.inner.automix_planner_mode, AutoMixPlannerMode::V2) {
                if outgoing_v2.is_none() {
                    outgoing_v2 = self.inner.runtime.analyze_track_v2(outgoing_request).await;
                }
                if incoming_v2.is_none() {
                    incoming_v2 = self.inner.runtime.analyze_track_v2(&prepared).await;
                }
            }
            if let (Some(outgoing_v2), Some(incoming_v2)) = (outgoing_v2, incoming_v2) {
                let native = outgoing_v2.has_native_rhythm_provenance()
                    && incoming_v2.has_native_rhythm_provenance();
                if native {
                    self.inner
                        .v2_metrics
                        .v2_native_analysis
                        .fetch_add(1, Ordering::Relaxed);
                } else {
                    self.inner
                        .v2_metrics
                        .v2_legacy_adapted_analysis
                        .fetch_add(1, Ordering::Relaxed);
                }
                let planned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    plan_guarded_transition_v2_for_analysis_with_blend_config_and_base_gains(
                        &outgoing_v2,
                        &incoming_v2,
                        &self.inner.automix,
                        &self.inner.automix_beatmatch,
                        outgoing_gain,
                        incoming_gain,
                    )
                }));
                if let Ok(shadow) = planned {
                    // V2 is renderer-compatible: its incoming_gain is always
                    // relative (1.0), while runtime loudness gains remain the
                    // sole absolute base gain.
                    if matches!(self.inner.automix_planner_mode, AutoMixPlannerMode::V2)
                        && let Some(guarded) = guarded_plan.as_mut()
                    {
                        guarded.plan = shadow.plan.clone();
                        guarded.quality = shadow.quality.clone();
                        guarded.rejected_plan = shadow.rejected_plan.clone();
                        guarded.rejected_quality = shadow.rejected_quality.clone();
                    }
                    let diagnostic_index = self
                        .inner
                        .v2_shadow_diagnostic_count
                        .fetch_add(1, Ordering::Relaxed);
                    self.inner
                        .v2_metrics
                        .total_shadow_transitions
                        .fetch_add(1, Ordering::Relaxed);
                    if shadow.diagnostics.eligible_but_crossfaded {
                        self.inner
                            .v2_metrics
                            .eligible_but_crossfaded
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    match (v1_kind_for_metrics, Some(shadow.plan.kind)) {
                        (Some(TransitionKind::Crossfade), Some(TransitionKind::Crossfade)) => {
                            self.inner
                                .v2_metrics
                                .v1_crossfade_v2_crossfade
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        (Some(TransitionKind::Crossfade), Some(TransitionKind::BeatMatched)) => {
                            self.inner
                                .v2_metrics
                                .v1_crossfade_v2_beatmatched
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        (Some(TransitionKind::BeatMatched), Some(TransitionKind::Crossfade)) => {
                            self.inner
                                .v2_metrics
                                .v1_beatmatched_v2_crossfade
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        (Some(TransitionKind::BeatMatched), Some(TransitionKind::BeatMatched)) => {
                            self.inner
                                .v2_metrics
                                .v1_beatmatched_v2_beatmatched
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                    if shadow.plan.kind == TransitionKind::Gapless {
                        self.inner
                            .v2_metrics
                            .v2_gapless
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    if diagnostic_index < MAX_V2_SHADOW_DIAGNOSTICS
                        || diagnostic_index.is_multiple_of(100)
                    {
                        let selected_cue = shadow.cue_diagnostics;
                        info!(
                            guild_id = guild_id.get(),
                            playback_id = playback_id.get(),
                            incoming_playback_id = incoming_id.get(),
                            v1_kind = ?v1_kind_for_metrics,
                            v2_shadow_kind = ?shadow.plan.kind,
                            v2_beatmatched_candidates = shadow.diagnostics.beatmatched_candidates,
                            v2_crossfade_candidates = shadow.diagnostics.crossfade_candidates,
                            v2_gapless_candidates = shadow.diagnostics.gapless_candidates,
                            v2_cue_pairs_checked = shadow.diagnostics.cue_pairs_checked,
                            v2_cue_tempo_combinations_checked = shadow.diagnostics.cue_tempo_combinations_checked,
                            v2_hard_rejection_count = shadow.diagnostics.hard_rejections.len(),
                            v2_eligible_but_crossfaded = shadow.diagnostics.eligible_but_crossfaded,
                            v2_cost_total = shadow.cost.total,
                            v2_cost_rhythm_uncertainty = shadow.cost.rhythm_uncertainty_cost,
                            v2_cost_tempo_stretch = shadow.cost.tempo_stretch_cost,
                            v2_cost_phase_precision = shadow.cost.phase_precision_cost,
                            v2_cost_structure_uncertainty = shadow.cost.structure_uncertainty_cost,
                            v2_cost_structure_alignment = shadow.cost.structure_alignment_cost,
                            v2_cost_cue_suitability = shadow.cost.cue_suitability_cost,
                            v2_cost_blend_duration = shadow.cost.blend_duration_cost,
                            v2_cost_legacy_quality = shadow.cost.legacy_quality_cost,
                            v2_outgoing_cue_index = ?selected_cue.map(|cue| cue.outgoing_cue_index),
                            v2_incoming_cue_index = ?selected_cue.map(|cue| cue.incoming_cue_index),
                            v2_cue_score = ?selected_cue.map(|cue| cue.cue_score),
                            v2_tempo_pair_cost = ?selected_cue.map(|cue| cue.tempo_pair.cost),
                            v2_outgoing_tempo_bpm = ?selected_cue.map(|cue| cue.tempo_pair.outgoing.bpm),
                            v2_incoming_tempo_bpm = ?selected_cue.map(|cue| cue.tempo_pair.incoming.bpm),
                            v2_outgoing_tempo_relation = ?selected_cue.map(|cue| cue.tempo_pair.outgoing.relation),
                            v2_incoming_tempo_relation = ?selected_cue.map(|cue| cue.tempo_pair.incoming.relation),
                            v2_rhythm_reliability = ?selected_cue.map(|cue| cue.rhythm_reliability),
                            outgoing_base_gain = outgoing_gain,
                            incoming_base_gain = incoming_gain,
                            v2_planner_mode = ?self.inner.automix_planner_mode,
                            "AutoMix V2 planner observation"
                        );
                    }
                } else {
                    self.inner
                        .v2_metrics
                        .v2_planner_error
                        .fetch_add(1, Ordering::Relaxed);
                    self.inner
                        .v2_metrics
                        .v2_fallback_to_v1
                        .fetch_add(1, Ordering::Relaxed);
                    warn!("AutoMix V2 planner panicked; retaining V1 transition");
                }
            } else if matches!(self.inner.automix_planner_mode, AutoMixPlannerMode::V2) {
                self.inner
                    .v2_metrics
                    .v2_fallback_to_v1
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        let beatmatched_plan = guarded_plan
            .as_ref()
            .is_some_and(|guarded| guarded.plan.kind == TransitionKind::BeatMatched);
        let fallback_plan = beatmatched_plan
            .then(|| {
                outgoing_analysis
                    .as_ref()
                    .zip(incoming_analysis.as_ref())
                    .map(|(outgoing, incoming)| {
                        plan_guarded_non_beatmatched_transition_with_base_gains(
                            outgoing,
                            incoming,
                            &self.inner.automix,
                            outgoing_gain,
                            incoming_gain,
                        )
                        .plan
                    })
            })
            .flatten();
        let mut frame_schedule_supported = !beatmatched_plan;
        if beatmatched_plan {
            frame_schedule_supported =
                outgoing_frame_support.is_some_and(target_frame_scheduler_supported);
            if !frame_schedule_supported {
                warn!(
                    guild_id = guild_id.get(),
                    playback_id = playback_id.get(),
                    incoming_playback_id = incoming_id.get(),
                    runtime_support = ?outgoing_frame_support,
                    "AutoMix BeatMatched is unavailable on this runtime; falling back to Crossfade"
                );
            }
        }
        if beatmatched_plan
            && !frame_schedule_supported
            && let (Some(guarded), Some(outgoing), Some(incoming)) = (
                guarded_plan.as_mut(),
                outgoing_analysis.as_ref(),
                incoming_analysis.as_ref(),
            )
        {
            let fallback = plan_guarded_non_beatmatched_transition_with_base_gains(
                outgoing,
                incoming,
                &self.inner.automix,
                outgoing_gain,
                incoming_gain,
            );
            guarded.plan = fallback.plan;
            guarded.quality = fallback.quality;
            guarded.rejected_plan = fallback.rejected_plan;
            guarded.rejected_quality = fallback.rejected_quality;
        }
        if guarded_plan.is_none() {
            // Without both analyses there is no evidence that an overlap is
            // safe.  Keep playback continuous at the metadata boundary, but
            // do not invent a fixed crossfade or transition DSP.
            transition_kind = TransitionKind::Gapless;
            transition_after = timing.transition_after.saturating_add(timing.fade_duration);
            timing.transition_after = transition_after;
            timing.fade_duration = std::time::Duration::ZERO;
        }
        if let (Some(guarded), Some(outgoing), Some(incoming)) = (
            guarded_plan.as_ref(),
            outgoing_analysis.as_ref(),
            incoming_analysis.as_ref(),
        ) {
            let plan = if beatmatched_plan && !frame_schedule_supported {
                fallback_plan.as_ref().unwrap_or(&guarded.plan)
            } else {
                &guarded.plan
            };
            let quality = &guarded.quality;
            if let (Some(rejected_plan), Some(rejected_quality)) = (
                guarded.rejected_plan.as_ref(),
                guarded.rejected_quality.as_ref(),
            ) {
                warn!(
                    guild_id = guild_id.get(),
                    rejected_transition_kind = ?rejected_plan.kind,
                    rejected_outgoing_start_ms = rejected_plan.outgoing_start.as_millis(),
                    rejected_incoming_start_ms = rejected_plan.incoming_start.as_millis(),
                    rejected_fade_ms = rejected_plan.duration.as_millis(),
                    rejected_quality_issues = ?rejected_quality.issues,
                    fallback_transition_kind = ?plan.kind,
                    fallback_outgoing_start_ms = plan.outgoing_start.as_millis(),
                    fallback_incoming_start_ms = plan.incoming_start.as_millis(),
                    fallback_fade_ms = plan.duration.as_millis(),
                    fallback_quality_issues = ?quality.issues,
                    "AutoMix transition quality guard applied"
                );
            }
            let score_breakdown = transition_score_breakdown(quality);
            info!(
                guild_id = guild_id.get(),
                transition_kind = ?plan.kind,
                beatmatch_decision = ?explain_beatmatch_decision(
                    outgoing,
                    incoming,
                    &self.inner.automix,
                    guarded
                ),
                quality_guarded = guarded.rejected_quality.is_some(),
                outgoing_bpm = ?outgoing.bpm,
                incoming_bpm = ?incoming.bpm,
                outgoing_beat_confidence = outgoing.beat_confidence,
                incoming_beat_confidence = incoming.beat_confidence,
                outgoing_kick_coverage = outgoing.trusted_kick_coverage(),
                incoming_kick_coverage = incoming.trusted_kick_coverage(),
                outgoing_outro_ms = outgoing.outro_start.map(|value| value.as_millis()),
                outgoing_outro_confidence = outgoing.outro_confidence,
                incoming_intro_ms = incoming.intro_end.map(|value| value.as_millis()),
                incoming_intro_confidence = incoming.intro_confidence,
                outgoing_start_ms = plan.outgoing_start.as_millis(),
                incoming_start_ms = plan.incoming_start.as_millis(),
                incoming_cue_selected = plan.incoming_cue_selection.is_some_and(|selection| {
                    selection.selected_start != selection.default_start
                }),
                incoming_cue_default_start_ms = plan
                    .incoming_cue_selection
                    .map(|selection| selection.default_start.as_millis()),
                incoming_cue_candidates_checked = plan
                    .incoming_cue_selection
                    .map(|selection| selection.candidates_checked),
                fade_ms = plan.duration.as_millis(),
                energy_selected = plan
                    .energy_selection
                    .is_some_and(|selection| selection.selected_start != selection.default_start),
                energy_default_start_ms = plan
                    .energy_selection
                    .map(|selection| selection.default_start.as_millis()),
                energy_candidates_checked = plan
                    .energy_selection
                    .map(|selection| selection.candidates_checked),
                tempo_ratio = plan.incoming_tempo_ratio,
                tempo_end_ratio = plan
                    .tempo_envelope
                    .map_or(plan.incoming_tempo_ratio, |envelope| envelope.mix_end_speed),
                transition_score = score_breakdown.map(|breakdown| breakdown.total),
                score_energy_balance_penalty = score_breakdown
                    .map(|breakdown| breakdown.energy_balance_penalty),
                score_vocal_penalty = score_breakdown.map(|breakdown| breakdown.vocal_penalty),
                score_short_mix_penalty = score_breakdown
                    .map(|breakdown| breakdown.short_mix_penalty),
                score_energy_step_penalty = score_breakdown
                    .map(|breakdown| breakdown.energy_step_penalty),
                score_handoff_energy_penalty = score_breakdown
                    .map(|breakdown| breakdown.handoff_energy_penalty),
                score_handoff_ownership_penalty = score_breakdown
                    .map(|breakdown| breakdown.handoff_ownership_penalty),
                score_tempo_smoothness_penalty = score_breakdown
                    .map(|breakdown| breakdown.tempo_smoothness_penalty),
                score_phrase_strength_penalty = score_breakdown
                    .map(|breakdown| breakdown.phrase_strength_penalty),
                score_structure_usage_penalty = score_breakdown
                    .map(|breakdown| breakdown.structure_usage_penalty),
                score_harmonic_overlap_penalty = score_breakdown
                    .map(|breakdown| breakdown.harmonic_overlap_penalty),
                quality_issues = ?quality.issues,
                beat_pairs_checked = quality.beat_pairs_checked,
                max_beat_phase_error_ms = quality
                    .max_beat_phase_error
                    .map(|value| value.as_millis()),
                handoff_beat_phase_error_ms = quality
                    .handoff_beat_phase_error
                    .map(|value| value.as_millis()),
                downbeat_pairs_checked = quality.downbeat_pairs_checked,
                max_downbeat_phase_error_ms = quality
                    .max_downbeat_phase_error
                    .map(|value| value.as_millis()),
                handoff_downbeat_phase_error_ms = quality
                    .handoff_downbeat_phase_error
                    .map(|value| value.as_millis()),
                phrase_pairs_checked = quality.phrase_pairs_checked,
                max_phrase_phase_error_ms = quality
                    .max_phrase_phase_error
                    .map(|value| value.as_millis()),
                handoff_phrase_phase_error_ms = quality
                    .handoff_phrase_phase_error
                    .map(|value| value.as_millis()),
                phrase_boundary_bars = quality.phrase_boundary_bars,
                structure_overlap_ratio = quality.structure_overlap_ratio,
                harmonic_compatibility = quality.harmonic_compatibility,
                low_handoff_min = quality.low_handoff_min,
                low_handoff_max = quality.low_handoff_max,
                vocal_overlap_samples_checked = quality.vocal_overlap_samples_checked,
                max_dual_vocal_risk = quality.max_dual_vocal_risk,
                energy_samples_checked = quality.energy_samples_checked,
                min_mix_energy_ratio = quality.min_mix_energy_ratio,
                max_mix_energy_ratio = quality.max_mix_energy_ratio,
                max_mix_energy_step = quality.max_mix_energy_step,
                handoff_mix_energy_ratio = quality.handoff_mix_energy_ratio,
                handoff_incoming_mix_share = quality.handoff_incoming_mix_share,
                max_tempo_speed_step = quality.max_tempo_speed_step,
                "AutoMix transition planned"
            );
        }
        if let Some(guarded) = &guarded_plan {
            let plan = &guarded.plan;
            // The selected cue is still valid for a Crossfade fallback.  Only
            // tempo alignment and its timing-dependent EQ automation require
            // the target-frame scheduler.
            options.source_start = plan.incoming_start;
            let use_frame_plan =
                plan.kind != TransitionKind::BeatMatched || frame_schedule_supported;
            if use_frame_plan {
                options.tempo_envelope = plan.tempo_envelope;
            }
            if plan.kind == TransitionKind::Gapless {
                // A gapless plan is a boundary handoff, not a zero-length
                // crossfade.  Keep the incoming deck free of transition DSP;
                // the handoff below will restore its prepared gain directly.
                transition_kind = TransitionKind::Gapless;
                timing.fade_duration = std::time::Duration::ZERO;
                transition_after = plan.outgoing_start;
                options.equalizer_transition = None;
            } else if use_frame_plan && plan.duration >= MIN_EQUALIZER_TRANSITION {
                let id = incoming_id.get();
                outgoing_equalizer_transition = Some(EqTransition {
                    id,
                    source_start: plan.outgoing_start,
                    duration: plan.duration,
                    role: EqTransitionRole::Outgoing,
                    harmonic_compatibility: plan.harmonic_compatibility,
                });
                options.equalizer_transition = Some(EqTransition {
                    id,
                    source_start: plan.incoming_start,
                    duration: plan.tempo_envelope.map_or(plan.duration, |envelope| {
                        envelope.source_elapsed(plan.duration)
                    }),
                    role: EqTransitionRole::Incoming,
                    harmonic_compatibility: plan.harmonic_compatibility,
                });
            }
        }
        if beatmatched_plan && !frame_schedule_supported {
            // This is already a native fallback, but it was selected before
            // any deck was promoted.  Keep speculative BeatMatched EQ from
            // leaking onto the replacement; ordinary Crossfade may schedule
            // its own EQ only at handoff.
            options.equalizer_transition = None;
            outgoing_equalizer_transition = None;
        }
        let dsp_requested = options.tempo_envelope.is_some();
        if !dsp_requested {
            compensate_trimmed_source_events(&mut options);
        }
        let mut incoming_result = self
            .prepare_incoming_with_retry(
                PrefetchPrepareContext {
                    guild_id,
                    session_id,
                    incoming_id,
                    cancel: &prefetch_cancel,
                },
                &mut prepared,
                options,
                &mut playback_refresh_attempted,
            )
            .await;
        if beatmatched_plan && frame_schedule_supported {
            let incoming_support = incoming_result
                .as_ref()
                .ok()
                .map(|handle| handle.frame_scheduled_transition_support());
            if !incoming_support.is_some_and(target_frame_scheduler_supported) {
                warn!(
                    guild_id = guild_id.get(),
                    playback_id = playback_id.get(),
                    incoming_playback_id = incoming_id.get(),
                    runtime_support = ?incoming_support,
                    "AutoMix BeatMatched incoming deck is not frame-schedulable; falling back to Crossfade"
                );
                if let Ok(handle) = incoming_result {
                    handle.stop();
                }
                frame_schedule_supported = false;
                if let Some(plan) = fallback_plan.as_ref() {
                    apply_native_plan_options(
                        plan,
                        incoming_id,
                        &mut options,
                        &mut outgoing_equalizer_transition,
                    );
                    // A runtime arm rejection means the BeatMatched deck
                    // was never promoted.  Keep the replacement strictly
                    // native-tempo and gain-only; EQ is not allowed to begin
                    // on a failed speculative deck.
                    options.equalizer_transition = None;
                    outgoing_equalizer_transition = None;
                    timing = timing_for_plan(plan);
                    transition_after = plan.outgoing_start;
                    transition_kind = plan.kind;
                } else {
                    reset_beatmatched_options(&mut options);
                }
                compensate_trimmed_source_events(&mut options);
                incoming_result = self
                    .prepare_incoming_with_retry(
                        PrefetchPrepareContext {
                            guild_id,
                            session_id,
                            incoming_id,
                            cancel: &prefetch_cancel,
                        },
                        &mut prepared,
                        options,
                        &mut playback_refresh_attempted,
                    )
                    .await;
            }
        }
        let mut dsp_active = if incoming_result.is_err() && dsp_requested {
            warn!(
                guild_id = guild_id.get(),
                "AutoMix tempo DSP unavailable; retrying adaptive crossfade"
            );
            options.tempo_envelope = None;
            options.equalizer_transition = None;
            outgoing_equalizer_transition = None;
            compensate_trimmed_source_events(&mut options);
            incoming_result = self
                .prepare_incoming_with_retry(
                    PrefetchPrepareContext {
                        guild_id,
                        session_id,
                        incoming_id,
                        cancel: &prefetch_cancel,
                    },
                    &mut prepared,
                    options,
                    &mut playback_refresh_attempted,
                )
                .await;
            false
        } else {
            dsp_requested && (!beatmatched_plan || frame_schedule_supported)
        };
        let mut incoming = match incoming_result {
            Ok(handle) => StartedTrack {
                playback_id: incoming_id,
                handle,
                analysis: incoming_analysis.clone(),
                base_gain: incoming_gain,
            },
            Err(error) => {
                warn!(guild_id = guild_id.get(), error = %error, "AutoMix runtime prefetch failed");
                return;
            }
        };
        if let Some(guarded) = guarded_plan {
            let plan = if beatmatched_plan && !frame_schedule_supported {
                fallback_plan.as_ref().unwrap_or(&guarded.plan)
            } else {
                &guarded.plan
            };
            let tempo_is_supported = (plan.kind != TransitionKind::BeatMatched
                || frame_schedule_supported)
                && (dsp_active || plan.tempo_envelope.is_none());
            if !plan.duration.is_zero() && tempo_is_supported {
                timing.fade_duration = plan.duration;
                transition_after = plan.outgoing_start;
                transition_kind = plan.kind;
            }
        }
        let mut arm_result = None;
        if beatmatched_plan && frame_schedule_supported {
            let result = self
                .inner
                .runtime
                .arm_transition(
                    guild_id,
                    session_id,
                    playback_id,
                    incoming_id,
                    transition_after,
                    generation,
                    self.inner.events.clone(),
                )
                .await;
            if matches!(result, TransitionArmResult::Armed { .. }) {
                arm_result = Some(result);
            } else {
                warn!(
                    guild_id = guild_id.get(),
                    playback_id = playback_id.get(),
                    incoming_playback_id = incoming_id.get(),
                    arm_result = ?result,
                    "AutoMix target-frame arm failed; degrading to Crossfade"
                );
                dsp_active = false;
                let Some(plan) = fallback_plan.as_ref() else {
                    return;
                };
                transition_kind = plan.kind;
                timing = timing_for_plan(plan);
                transition_after = plan.outgoing_start;
                apply_native_plan_options(
                    plan,
                    incoming_id,
                    &mut options,
                    &mut outgoing_equalizer_transition,
                );
                options.equalizer_transition = None;
                outgoing_equalizer_transition = None;
                compensate_trimmed_source_events(&mut options);
                incoming.handle.stop();
                let fallback = self
                    .prepare_incoming_with_retry(
                        PrefetchPrepareContext {
                            guild_id,
                            session_id,
                            incoming_id,
                            cancel: &prefetch_cancel,
                        },
                        &mut prepared,
                        options,
                        &mut playback_refresh_attempted,
                    )
                    .await;
                incoming.handle = match fallback {
                    Ok(handle) => handle,
                    Err(error) => {
                        warn!(guild_id = guild_id.get(), error = %error, "AutoMix native fallback prepare failed");
                        return;
                    }
                };
            }
        }
        timing.transition_after = transition_after;
        let start_delay = current_tempo.map_or_else(
            || transition_after.saturating_sub(event_after),
            |(source_start, envelope)| {
                envelope
                    .output_elapsed(transition_after.saturating_sub(source_start))
                    .saturating_sub(
                        envelope.output_elapsed(event_after.saturating_sub(source_start)),
                    )
            },
        );

        let outgoing_duration = outgoing_request
            .as_ref()
            .and_then(TrackRequest::automix_duration);
        let mut incoming = Some(incoming);
        let mut expected_end_changed = false;
        {
            let _operation = session.operation.lock().await;
            let mut playback = session.playback.lock();
            let valid = self.session_is_current(guild_id, session_id)
                && playback.current_playback_id == Some(playback_id)
                && playback.automix_enabled
                && playback.prefetch_generation == generation
                && playback.transition_due != Some(playback_id)
                && playback.logical.peek_next_track() == Some(&next);
            if valid {
                if playback
                    .pending_prefetch
                    .as_ref()
                    .is_some_and(|(pending_generation, _)| *pending_generation == generation)
                {
                    playback.pending_prefetch = None;
                }
                let stable_end = playback
                    .stable_expected_end
                    .and_then(|(stable_id, end)| (stable_id == playback_id).then_some(end));
                if let (Some(duration), Some(stable_end)) = (outgoing_duration, stable_end)
                    && let Some(proposed_end) = expected_end_after_transition(
                        stable_end,
                        duration,
                        transition_after,
                        timing.fade_duration,
                        current_tempo,
                    )
                {
                    expected_end_changed = commit_earlier_expected_end(
                        &mut playback.expected_end_override,
                        playback_id,
                        stable_end,
                        Some(stable_end),
                        proposed_end,
                    );
                }
                let peak_guard = outgoing_analysis
                    .as_ref()
                    .zip(incoming_analysis.as_ref())
                    .map(|(outgoing, incoming)| {
                        AutoMixPeakGuard::from_analyses_with_base_gains(
                            outgoing,
                            incoming,
                            playback.current_gain,
                            incoming_gain,
                        )
                    })
                    .unwrap_or_else(AutoMixPeakGuard::unity);
                if let Some(previous) = playback.prepared_transition.replace(PreparedTransition {
                    origin_playback_id: playback_id,
                    next,
                    incoming: incoming.take().expect("prefetched track is available"),
                    timing,
                    transition_kind,
                    start_delay,
                    incoming_analysis,
                    fallback_plan,
                    incoming_gain,
                    peak_guard,
                    source_start: options.source_start,
                    tempo_envelope: dsp_active.then_some(options.tempo_envelope).flatten(),
                    outgoing_equalizer_transition,
                    arm_result,
                    arm_generation: arm_result.map(|_| generation),
                    incoming_started: false,
                    emergency_degraded: false,
                }) {
                    cancel_prepared_equalizer(&previous, playback.active_handle.as_ref());
                    previous.incoming.handle.stop();
                }
            }
        }
        if let Some(incoming) = incoming {
            incoming.handle.stop();
        }
        if expected_end_changed {
            self.notify_state(guild_id);
        }
    }

    async fn transition(&self, guild_id: GuildKey, session_id: u64, playback_id: PlaybackId) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        let transition_state = {
            let _operation = session.operation.lock().await;
            if !self.session_is_current(guild_id, session_id) {
                return;
            }
            let mut playback = session.playback.lock();
            if playback.current_playback_id != Some(playback_id)
                || playback.resume_in_flight.is_some()
                || !playback.automix_enabled
                || playback.fallback_replacement_generation.is_some()
            {
                return;
            }
            if playback.automix_rearm_in_progress == Some(playback_id)
                && playback.prepared_transition.is_none()
            {
                return;
            }
            bump_prefetch_generation(&mut playback);
            let Some(handle) = playback.active_handle.clone() else {
                return;
            };
            let current_tempo = playback.current_tempo;
            if playback
                .prepared_transition
                .as_ref()
                .is_none_or(|prepared| prepared.origin_playback_id != playback_id)
            {
                return;
            }
            let prepared = playback
                .prepared_transition
                .as_mut()
                .expect("prepared transition was checked above");
            let state = Some((
                prepared.start_delay,
                prepared.timing.transition_after,
                handle,
                current_tempo,
                prepared.arm_result,
                prepared.incoming_started,
            ));
            playback.transition_due = Some(playback_id);
            state
        };
        let Some((
            fallback_delay,
            transition_after,
            outgoing_handle,
            current_tempo,
            arm_result,
            incoming_started,
        )) = transition_state
        else {
            return;
        };
        // A target-frame arm is accepted during lookahead, but promotion must
        // wait for the runtime's periodic trigger.  This guard also makes a
        // manually delivered TransitionDue harmless at 60 s lookahead.
        if matches!(arm_result, Some(TransitionArmResult::Armed { .. })) {
            let at_target = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                outgoing_handle.position(),
            )
            .await
            .ok()
            .flatten()
            .is_some_and(|position| position >= transition_after);
            if !at_target {
                return;
            }
        }
        // A StartedLate notification proves that the incoming deck is already
        // audible.  Re-reading the outgoing position and sleeping to the
        // original boundary here would delay the emergency fade and can also
        // reapply a stale BeatMatched clock.  Promote immediately from the
        // current audible state; the bounded fade below is the only recovery
        // action.  Normal prepared decks retain the position-derived delay.
        let start_delay = if incoming_started {
            std::time::Duration::ZERO
        } else {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                outgoing_handle.position(),
            )
            .await
            .ok()
            .flatten()
            .map(|position| transition_remaining_delay(position, transition_after, current_tempo))
            .unwrap_or(fallback_delay)
        };
        if !start_delay.is_zero() {
            tokio::time::sleep(start_delay).await;
        }

        let _operation = session.operation.lock().await;
        let (prepared, outgoing, outgoing_gain, previous_retiring, outgoing_request_id) = {
            let mut playback = session.playback.lock();
            let invalid = !self.session_is_current(guild_id, session_id)
                || playback.current_playback_id != Some(playback_id)
                || !playback.automix_enabled
                || playback.transition_due != Some(playback_id);
            if invalid {
                if let Some(stale) = playback.prepared_transition.take() {
                    cancel_prepared_equalizer(&stale, playback.active_handle.as_ref());
                    stale.incoming.handle.stop();
                }
                return;
            }
            if let Some(prepared) = playback.prepared_transition.as_mut()
                && let Some(transition) = prepared.outgoing_equalizer_transition
            {
                if outgoing_handle.schedule_equalizer_transition(transition) {
                    playback.active_equalizer_transition = Some((playback_id, transition.id));
                } else {
                    prepared
                        .incoming
                        .handle
                        .cancel_equalizer_transition(transition.id);
                    prepared.outgoing_equalizer_transition = None;
                }
            }
            let Some(prepared) = playback.prepared_transition.take() else {
                return;
            };
            if prepared.origin_playback_id != playback_id
                || playback.logical.peek_next_track() != Some(&prepared.next)
            {
                cancel_prepared_equalizer(&prepared, playback.active_handle.as_ref());
                prepared.incoming.handle.stop();
                return;
            }
            let Some(outgoing) = playback
                .active_handle
                .replace(prepared.incoming.handle.clone())
            else {
                cancel_prepared_equalizer(&prepared, None);
                prepared.incoming.handle.stop();
                return;
            };
            let previous_retiring = playback
                .retiring_handle
                .replace((playback_id, outgoing.clone()));
            let outgoing_gain = playback.current_gain;
            let outgoing_request_id = playback.logical.current().map(|request| request.request_id);
            self.begin_telemetry_start(guild_id, session_id, prepared.incoming.playback_id);
            playback.logical.prepare_next_track();
            playback.logical.replace_current(prepared.next.clone());
            playback.current_playback_id = Some(prepared.incoming.playback_id);
            playback.current_analysis = prepared.incoming_analysis.clone();
            playback.current_gain = prepared.incoming_gain;
            playback.current_tempo = prepared
                .tempo_envelope
                .map(|envelope| (prepared.source_start, envelope));
            playback.transition_due = None;
            (
                prepared,
                outgoing,
                outgoing_gain,
                previous_retiring,
                outgoing_request_id,
            )
        };
        if let Some(request_id) = outgoing_request_id {
            self.inner.request_contexts.remove(&(guild_id, request_id));
        }
        self.start_telemetry(
            guild_id,
            session_id,
            prepared.incoming.playback_id,
            &prepared.next,
            None,
        );
        if let Some((_, handle)) = previous_retiring {
            handle.stop();
        }
        if prepared.transition_kind == TransitionKind::Gapless {
            // The prepared incoming track starts at its audible cue and was
            // created at zero gain.  A gapless handoff must switch decks at
            // the boundary without launching a fade task (or EQ automation).
            self.finish_telemetry(guild_id, playback_id, "replaced");
            outgoing.stop();
            prepared.incoming.handle.set_volume(prepared.incoming_gain);
            prepared.incoming.handle.resume();
            let mut playback = session.playback.lock();
            if playback
                .retiring_handle
                .as_ref()
                .is_some_and(|(id, _)| *id == playback_id)
            {
                playback.retiring_handle = None;
            }
            drop(playback);
            drop(_operation);
            self.spawn_relevant_analyses(guild_id, session_id);
            return;
        }
        self.spawn_relevant_analyses(guild_id, session_id);
        // This is deliberately one ordinary Songbird resume after the
        // position-derived delay.  A runtime that cannot provide an atomic
        // shared-frame barrier is converted to Crossfade during prefetch, so
        // this cannot claim BeatMatched timing.
        if !matches!(prepared.arm_result, Some(TransitionArmResult::Armed { .. }))
            && !prepared.incoming_started
        {
            prepared.incoming.handle.resume();
        }
        let fade_duration = if prepared.emergency_degraded {
            prepared
                .timing
                .fade_duration
                .min(std::time::Duration::from_secs(2))
        } else {
            prepared.timing.fade_duration
        };
        let fade_kind = if prepared.emergency_degraded {
            // The deck itself remains BeatMatched; this only selects a
            // bounded emergency gain curve after a StartedLate report.
            TransitionKind::Crossfade
        } else {
            prepared.transition_kind
        };

        let coordinator = self.clone();
        let fade_task = tokio::spawn(async move {
            run_automix_fade(
                outgoing.clone(),
                prepared.incoming.handle,
                fade_duration,
                fade_kind,
                outgoing_gain,
                prepared.incoming_gain,
                prepared.peak_guard,
            )
            .await;
            coordinator.finish_telemetry(guild_id, playback_id, "replaced");
            outgoing.stop();
            if let Some(session) = coordinator.get_session(guild_id)
                && session.id == session_id
            {
                let mut playback = session.playback.lock();
                if playback
                    .retiring_handle
                    .as_ref()
                    .is_some_and(|(id, _)| *id == playback_id)
                {
                    playback.retiring_handle = None;
                }
                if playback
                    .active_equalizer_transition
                    .is_some_and(|(id, _)| id == playback_id)
                {
                    playback.active_equalizer_transition = None;
                }
            }
        });
        session.playback.lock().fade_abort = Some(fade_task.abort_handle());
        drop(_operation);
    }

    async fn transition_started(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        generation: u64,
    ) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        let valid = {
            let _operation = session.operation.lock().await;
            let playback = session.playback.lock();
            playback.current_playback_id == Some(playback_id)
                && playback
                    .prepared_transition
                    .as_ref()
                    .is_some_and(|prepared| {
                        prepared.origin_playback_id == playback_id
                            && prepared.arm_generation == Some(generation)
                            && matches!(
                                prepared.arm_result,
                                Some(TransitionArmResult::Armed { .. })
                            )
                    })
        };
        if valid {
            self.transition(guild_id, session_id, playback_id).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn degrade_armed_transition(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        incoming_playback_id: PlaybackId,
        generation: u64,
        actual_frame: Option<u64>,
        underflow: bool,
        failure_kind: TransitionArmFailureKind,
        reason: Arc<str>,
    ) {
        let Some(session) = self.get_session(guild_id) else {
            return;
        };
        let started_late = matches!(failure_kind, TransitionArmFailureKind::StartedLate)
            && actual_frame.is_some()
            && !underflow;
        let (old_handle, fallback, replacement_generation) = {
            let _operation = session.operation.lock().await;
            let mut playback = session.playback.lock();
            let valid = playback.current_playback_id == Some(playback_id)
                && playback.automix_enabled
                && playback
                    .prepared_transition
                    .as_ref()
                    .is_some_and(|prepared| {
                        prepared.origin_playback_id == playback_id
                            && prepared.incoming.playback_id == incoming_playback_id
                            && prepared.arm_generation == Some(generation)
                    });
            if !valid {
                return;
            }
            if started_late {
                if let Some(prepared) = playback.prepared_transition.as_mut() {
                    // The incoming handle is already audible.  Do not apply
                    // the native fallback's source cue, tempo map, EQ, peak
                    // guard, or timing: those belong to a fresh deck only.
                    prepared.fallback_plan = None;
                    prepared.arm_result = None;
                    prepared.arm_generation = None;
                    prepared.incoming_started = true;
                    prepared.emergency_degraded = true;
                }
                (None, None, None)
            } else {
                let (fallback, old_handle) = {
                    let prepared = playback
                        .prepared_transition
                        .as_ref()
                        .expect("validated armed transition");
                    let plan = prepared.fallback_plan.clone();
                    let fallback = plan.map(|plan| FallbackTransitionSpec {
                        next: prepared.next.clone(),
                        plan,
                        incoming_analysis: prepared.incoming_analysis.clone(),
                        incoming_gain: prepared.incoming_gain,
                    });
                    (fallback, Some(prepared.incoming.handle.clone()))
                };
                // Claim the failed arm before awaiting a replacement.  The
                // generation token blocks a concurrent TransitionDue/rearm
                // and closes the ABA window after arm fields are cleared.
                bump_prefetch_generation(&mut playback);
                let replacement_generation = playback.prefetch_generation;
                playback.fallback_replacement_generation = Some(replacement_generation);
                if let Some(prepared) = playback.prepared_transition.as_mut() {
                    prepared.arm_result = None;
                    prepared.arm_generation = None;
                    prepared.incoming_started = false;
                    prepared.emergency_degraded = false;
                }
                (old_handle, fallback, Some(replacement_generation))
            }
        };
        if started_late {
            warn!(
                guild_id = guild_id.get(),
                playback_id = playback_id.get(),
                incoming_playback_id = incoming_playback_id.get(),
                actual_frame,
                reason = reason.as_ref(),
                "AutoMix target-frame transition started late; preserving audible incoming deck"
            );
            self.transition(guild_id, session_id, playback_id).await;
            return;
        }

        if let Some(handle) = old_handle.as_ref() {
            handle.stop();
        }
        let Some(fallback) = fallback else {
            self.clear_failed_prepared_transition(
                &session,
                playback_id,
                old_handle,
                replacement_generation.expect("non-started arm claim"),
            );
            return;
        };
        let mut options = track_start_options(
            &self.inner.automix,
            fallback.next.automix_duration(),
            fallback.incoming_gain,
        );
        let mut fallback_outgoing_equalizer_transition = None;
        apply_native_plan_options(
            &fallback.plan,
            incoming_playback_id,
            &mut options,
            &mut fallback_outgoing_equalizer_transition,
        );
        options.equalizer_transition = None;
        fallback_outgoing_equalizer_transition = None;
        // Keep the incoming deck's own event clock from `track_start_options`.
        // `fallback.plan.outgoing_start` belongs to the current outgoing deck
        // and must not be installed as an absolute event on the replacement.
        compensate_trimmed_source_events(&mut options);
        let replacement = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            self.inner.runtime.prepare_track_with_options(
                guild_id,
                session_id,
                incoming_playback_id,
                &fallback.next,
                self.inner.events.clone(),
                options,
            ),
        )
        .await;
        let Ok(Ok(handle)) = replacement else {
            self.clear_failed_prepared_transition(
                &session,
                playback_id,
                old_handle,
                replacement_generation.expect("non-started arm claim"),
            );
            return;
        };
        let _operation = session.operation.lock().await;
        let valid = {
            let mut playback = session.playback.lock();
            let current_analysis = playback.current_analysis.clone();
            let current_gain = playback.current_gain;
            let valid = playback.current_playback_id == Some(playback_id)
                && playback.automix_enabled
                && playback
                    .prepared_transition
                    .as_ref()
                    .is_some_and(|prepared| {
                        prepared.origin_playback_id == playback_id
                            && prepared.incoming.playback_id == incoming_playback_id
                    })
                && playback.fallback_replacement_generation == replacement_generation;
            if valid && let Some(prepared) = playback.prepared_transition.as_mut() {
                prepared.incoming.handle = handle.clone();
                prepared.incoming.analysis = fallback.incoming_analysis.clone();
                prepared.incoming.base_gain = fallback.incoming_gain;
                prepared.incoming_gain = fallback.incoming_gain;
                prepared.peak_guard = prepared
                    .incoming_analysis
                    .as_ref()
                    .and_then(|incoming| {
                        current_analysis.as_ref().map(|outgoing| {
                            AutoMixPeakGuard::from_analyses_with_base_gains(
                                outgoing,
                                incoming,
                                current_gain,
                                fallback.incoming_gain,
                            )
                        })
                    })
                    .unwrap_or_else(AutoMixPeakGuard::unity);
                prepared.fallback_plan = None;
                prepared.arm_result = None;
                prepared.arm_generation = None;
                prepared.incoming_started = false;
                prepared.emergency_degraded = false;
                prepared.transition_kind = fallback.plan.kind;
                prepared.timing = timing_for_plan(&fallback.plan);
                prepared.start_delay = prepared
                    .timing
                    .transition_after
                    .saturating_sub(transition_event_after(prepared.timing));
                prepared.source_start = fallback.plan.incoming_start;
                prepared.tempo_envelope = fallback.plan.tempo_envelope;
                prepared.outgoing_equalizer_transition = fallback_outgoing_equalizer_transition;
            }
            if valid {
                playback.fallback_replacement_generation = None;
            }
            valid
        };
        if !valid {
            handle.stop();
            return;
        }
        drop(_operation);
        warn!(
            guild_id = guild_id.get(),
            playback_id = playback_id.get(),
            incoming_playback_id = incoming_playback_id.get(),
            reason = reason.as_ref(),
            "AutoMix target-frame transition replaced failed incoming deck with native fallback"
        );
        self.transition(guild_id, session_id, playback_id).await;
    }

    fn clear_failed_prepared_transition(
        &self,
        session: &SessionHandle<M::Error, R::Error>,
        playback_id: PlaybackId,
        old_handle: Option<Arc<dyn RuntimeTrackHandle>>,
        replacement_generation: u64,
    ) {
        let mut playback = session.playback.lock();
        if playback.current_playback_id == Some(playback_id)
            && playback.fallback_replacement_generation == Some(replacement_generation)
        {
            bump_prefetch_generation(&mut playback);
            playback.fallback_replacement_generation = None;
            playback.transition_due = None;
            if let Some(prepared) = playback.prepared_transition.take() {
                let same_as_stopped = old_handle
                    .as_ref()
                    .is_some_and(|old| Arc::ptr_eq(old, &prepared.incoming.handle));
                if !same_as_stopped {
                    prepared.incoming.handle.stop();
                }
            }
        }
    }

    async fn play_request(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        request: &TrackRequest,
        mut options: PlayRequestOptions<'_>,
        cancel: &CancellationToken,
    ) -> Result<StartedTrack, PlaybackError<M::Error, R::Error>> {
        options.source_start = options.source_start.filter(|position| {
            if !is_seekable_restore_source(request) {
                return false;
            }
            if request
                .metadata
                .duration
                .is_some_and(|duration| *position >= duration)
            {
                warn!(
                    provider_id = request.provider_id.as_ref(),
                    "saved playback position reached the source duration; starting from beginning"
                );
                return false;
            }
            true
        });
        let result = self
            .play_request_inner(guild_id, session_id, request, options, cancel, None)
            .await;
        if options.source_start.is_some()
            && matches!(
                &result,
                Err(PlaybackError::Runtime(error))
                    if self.inner.runtime.is_restored_source_start_error(error)
            )
        {
            warn!(
                provider_id = request.provider_id.as_ref(),
                "restored source could not start at the saved position; retrying from the beginning"
            );
            let mut fallback_options = options;
            fallback_options.source_start = None;
            return self
                .play_request_inner(
                    guild_id,
                    session_id,
                    request,
                    fallback_options,
                    cancel,
                    None,
                )
                .await;
        }
        result
    }

    async fn play_request_inner(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        request: &TrackRequest,
        options: PlayRequestOptions<'_>,
        cancel: &CancellationToken,
        resume_from: Option<PlaybackId>,
    ) -> Result<StartedTrack, PlaybackError<M::Error, R::Error>> {
        if self.inner.shutdown.is_cancelled() {
            return Err(PlaybackError::Shutdown);
        }
        if !self.session_is_current(guild_id, session_id) {
            return Err(PlaybackError::SessionExpired);
        }
        if cancel.is_cancelled() {
            return Err(PlaybackError::TrackSkipped);
        }

        let playback_started = Instant::now();
        let media_started = Instant::now();
        let mut prepared = tokio::select! {
            biased;
            _ = self.inner.shutdown.cancelled() => return Err(PlaybackError::Shutdown),
            _ = cancel.cancelled() => return Err(PlaybackError::TrackSkipped),
            result = self.inner.media.prepare_playback(request) => {
                result.map_err(PlaybackError::Resolve)?
            }
        }
        .with_request_id(request.request_id);
        operational_metrics().observe_media_resolve(media_started.elapsed());
        append_debug_log(format!(
            "voice: prepare_playback ok guild_id={} session_id={} provider={} key={} title={}",
            guild_id.get(),
            session_id,
            prepared.provider_id.as_ref(),
            prepared.canonical_key.as_ref(),
            prepared.metadata.title.as_ref()
        ));
        if self.inner.shutdown.is_cancelled() {
            return Err(PlaybackError::Shutdown);
        }
        if !self.session_is_current(guild_id, session_id) {
            return Err(PlaybackError::SessionExpired);
        }

        let mut attempt_number = 1;
        let mut current_source_ready = true;
        let mut used_sources = vec![prepared.prepared.clone()];
        let mut last_retry_error = None;
        let mut last_playback_id = None;
        loop {
            if self.inner.shutdown.is_cancelled() {
                return Err(PlaybackError::Shutdown);
            }
            if !self.session_is_current(guild_id, session_id) {
                return Err(PlaybackError::SessionExpired);
            }
            if cancel.is_cancelled() {
                return Err(PlaybackError::TrackSkipped);
            }

            if current_source_ready {
                match wait_for_available_at(&prepared, cancel, &self.inner.shutdown).await {
                    Ok(()) => {}
                    Err(SourceWaitCancelled::Shutdown) => return Err(PlaybackError::Shutdown),
                    Err(SourceWaitCancelled::Skip) => {
                        if !self.session_is_current(guild_id, session_id) {
                            return Err(PlaybackError::SessionExpired);
                        }
                        return Err(PlaybackError::TrackSkipped);
                    }
                }
                if !self.session_is_current(guild_id, session_id) {
                    return Err(PlaybackError::SessionExpired);
                }
                let playback_id = self.next_playback_id();
                if !self.register_pending_start_attempt(
                    guild_id,
                    session_id,
                    request.request_id,
                    playback_id,
                ) {
                    if self.inner.shutdown.is_cancelled() {
                        return Err(PlaybackError::Shutdown);
                    }
                    if !self.session_is_current(guild_id, session_id) {
                        return Err(PlaybackError::SessionExpired);
                    }
                    return Err(PlaybackError::TrackSkipped);
                }
                if resume_from.is_none() {
                    self.begin_telemetry_start(guild_id, session_id, playback_id);
                }
                last_playback_id = Some(playback_id);
                info!(
                    guild_id = guild_id.get(),
                    session_id,
                    playback_id = playback_id.get(),
                    attempt = attempt_number,
                    max_attempts = MAX_PLAYBACK_START_ATTEMPTS,
                    "starting playback source"
                );
                match self
                    .play_prepared_request(
                        guild_id,
                        session_id,
                        playback_id,
                        &prepared,
                        options,
                        playback_started,
                    )
                    .await
                {
                    Ok(started) => {
                        if self.inner.shutdown.is_cancelled() {
                            self.cancel_telemetry_start(guild_id, started.playback_id);
                            started.handle.stop();
                            return Err(PlaybackError::Shutdown);
                        }
                        if !self.session_is_current(guild_id, session_id) {
                            self.cancel_telemetry_start(guild_id, started.playback_id);
                            started.handle.stop();
                            return Err(PlaybackError::SessionExpired);
                        }
                        if cancel.is_cancelled() {
                            self.cancel_telemetry_start(guild_id, started.playback_id);
                            started.handle.stop();
                            return Err(PlaybackError::TrackSkipped);
                        }
                        if resume_from.is_none() {
                            self.start_telemetry(
                                guild_id,
                                session_id,
                                started.playback_id,
                                request,
                                options.enqueue_type_override,
                            );
                        }
                        return Ok(started);
                    }
                    Err(_) if self.inner.shutdown.is_cancelled() => {
                        self.cancel_telemetry_start(guild_id, playback_id);
                        return Err(PlaybackError::Shutdown);
                    }
                    Err(_) if cancel.is_cancelled() => {
                        self.cancel_telemetry_start(guild_id, playback_id);
                        return Err(PlaybackError::TrackSkipped);
                    }
                    Err(PlaybackError::Runtime(error))
                        if self.inner.runtime.is_retryable_playback_error(&error)
                            || (resume_from.is_some()
                                && self.inner.runtime.is_restored_source_start_error(&error)) =>
                    {
                        self.cancel_telemetry_start(guild_id, playback_id);
                        let safe_error = sanitize_log_message(&error.to_string());
                        info!(
                            guild_id = guild_id.get(),
                            session_id,
                            playback_id = playback_id.get(),
                            attempt = attempt_number,
                            error = safe_error.as_str(),
                            "playback source attempt failed"
                        );
                        if attempt_number == MAX_PLAYBACK_START_ATTEMPTS {
                            return Err(PlaybackError::Runtime(error));
                        }
                        last_retry_error = Some(error);
                        attempt_number += 1;
                        current_source_ready = false;
                    }
                    Err(error) => {
                        self.cancel_telemetry_start(guild_id, playback_id);
                        let safe_error = sanitize_log_message(&error.to_string());
                        warn!(
                            guild_id = guild_id.get(),
                            session_id,
                            playback_id = playback_id.get(),
                            attempt = attempt_number,
                            error = safe_error.as_str(),
                            "playback source attempt failed without retry"
                        );
                        return Err(error);
                    }
                }
            }

            let retry_delay = if resume_from.is_some() {
                RESUME_SOURCE_RETRY_DELAYS[attempt_number - 2]
            } else {
                FRESH_SOURCE_RETRY_DELAYS[attempt_number - 2]
            };
            if !retry_delay.is_zero() {
                tokio::select! {
                    biased;
                    _ = self.inner.shutdown.cancelled() => return Err(PlaybackError::Shutdown),
                    _ = cancel.cancelled() => return Err(PlaybackError::TrackSkipped),
                    _ = tokio::time::sleep(retry_delay) => {},
                }
            }
            if self.inner.shutdown.is_cancelled() {
                return Err(PlaybackError::Shutdown);
            }
            if !self.session_is_current(guild_id, session_id) {
                return Err(PlaybackError::SessionExpired);
            }
            if cancel.is_cancelled() {
                return Err(PlaybackError::TrackSkipped);
            }

            let refresh_result = tokio::select! {
                biased;
                _ = self.inner.shutdown.cancelled() => return Err(PlaybackError::Shutdown),
                _ = cancel.cancelled() => return Err(PlaybackError::TrackSkipped),
                result = self.inner.media.prepare_playback_fresh(&prepared) => result,
            };
            match refresh_result {
                Ok(refreshed)
                    if resume_from.is_none()
                        && used_sources.iter().any(|used| used == &refreshed.prepared) =>
                {
                    warn!(
                        guild_id = guild_id.get(),
                        session_id,
                        playback_id = last_playback_id.map(PlaybackId::get),
                        attempt = attempt_number,
                        "fresh playback source matched a source already attempted"
                    );
                    if attempt_number == MAX_PLAYBACK_START_ATTEMPTS {
                        return Err(PlaybackError::Runtime(
                            last_retry_error.expect("a duplicate source follows a retryable error"),
                        ));
                    }
                    attempt_number += 1;
                }
                Ok(refreshed) => {
                    used_sources.push(refreshed.prepared.clone());
                    prepared = refreshed.with_request_id(prepared.request_id);
                    current_source_ready = true;
                }
                Err(refresh_error) => {
                    let safe_error = sanitize_log_message(&refresh_error.to_string());
                    warn!(
                        guild_id = guild_id.get(),
                        session_id,
                        playback_id = last_playback_id.map(PlaybackId::get),
                        attempt = attempt_number,
                        error = safe_error.as_str(),
                        "fresh playback source acquisition failed"
                    );
                    if resume_from.is_some() {
                        // Keep trying the last source when the provider cannot
                        // refresh it yet. The next bounded retry will ask for a
                        // fresh source again before starting at the same offset.
                        current_source_ready = true;
                    } else {
                        return Err(PlaybackError::Resolve(refresh_error));
                    }
                }
            }
        }
    }

    async fn play_prepared_request(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        prepared: &TrackRequest,
        options: PlayRequestOptions<'_>,
        playback_started: Instant,
    ) -> Result<StartedTrack, PlaybackError<M::Error, R::Error>> {
        let analysis_key = track_analysis_key(prepared);
        let automix_analysis_enabled = self
            .get_session(guild_id)
            .filter(|session| session.id == session_id)
            .is_some_and(|session| session.playback.lock().automix_enabled);
        let cache_lookup_enabled = automix_analysis_enabled || self.inner.loudness.enabled;
        let cached_analysis = if cache_lookup_enabled {
            let in_memory = self
                .get_session(guild_id)
                .filter(|session| session.id == session_id)
                .and_then(|session| {
                    session
                        .playback
                        .lock()
                        .analysis_by_key
                        .get(&analysis_key)
                        .cloned()
                });
            match in_memory {
                Some(analysis) => Some(analysis),
                None => {
                    self.inner
                        .runtime
                        .cached_track_analysis_async(prepared)
                        .await
                }
            }
        } else {
            None
        };
        // Only an analysis already held by the AutoMix cache may affect the
        // initial gain.  Never decode or await a new loudness measurement on
        // the user-facing play path: an unanalysed source starts immediately
        // at its requested base volume.
        let normalization_analysis_available_at_start =
            self.inner.loudness.enabled && cached_analysis.is_some();
        if self.inner.loudness.enabled && normalization_analysis_available_at_start {
            operational_metrics().record_loudness_cache_hit();
        } else if self.inner.loudness.enabled {
            operational_metrics().record_loudness_cache_miss();
        }
        let normalization_gain =
            loudness_normalization_gain(&self.inner.loudness, cached_analysis.as_ref());
        let effective_initial_gain = options.initial_gain * normalization_gain;
        if self.inner.loudness.enabled && normalization_analysis_available_at_start {
            operational_metrics().record_normalized_at_start();
        }

        info!(
            guild_id = guild_id.get(),
            session_id,
            provider_id = prepared.provider_id.as_ref(),
            canonical_key = prepared.canonical_key.as_ref(),
            title = prepared.metadata.title.as_ref(),
            detailed_analysis_available_at_start =
                automix_analysis_enabled && cached_analysis.is_some(),
            normalization_analysis_available_at_start,
            normalization_gain_selected_at_start = normalization_gain,
            "prepared track for runtime playback"
        );
        let mut track_options = track_start_options(
            &self.inner.automix,
            prepared.automix_duration(),
            effective_initial_gain,
        );
        if let Some(source_start) = options.source_start {
            track_options.source_start = source_start;
            track_options.seek_container_before_playback =
                !source_start.is_zero() && is_seekable_restore_source(prepared);
            compensate_trimmed_source_events(&mut track_options);
        }
        let handle = self
            .inner
            .runtime
            .play_track_with_options(
                guild_id,
                session_id,
                playback_id,
                prepared,
                self.inner.events.clone(),
                track_options,
            )
            .await
            .map_err(|error| {
                operational_metrics().record_playback_failure();
                PlaybackError::Runtime(error)
            })?;
        operational_metrics().observe_playback_start(playback_started.elapsed());
        append_debug_log(format!(
            "voice: runtime.play_track ok guild_id={} session_id={} playback_id={} provider={} key={} title={}",
            guild_id.get(),
            session_id,
            playback_id.get(),
            prepared.provider_id.as_ref(),
            prepared.canonical_key.as_ref(),
            prepared.metadata.title.as_ref()
        ));
        info!(
            guild_id = guild_id.get(),
            session_id,
            playback_id = playback_id.get(),
            provider_id = prepared.provider_id.as_ref(),
            canonical_key = prepared.canonical_key.as_ref(),
            title = prepared.metadata.title.as_ref(),
            "runtime accepted track"
        );

        if !self.session_is_current(guild_id, session_id) {
            handle.stop();
            return Err(PlaybackError::SessionExpired);
        }

        Ok(StartedTrack {
            playback_id,
            handle,
            analysis: cached_analysis,
            base_gain: effective_initial_gain,
        })
    }

    async fn prepare_incoming_with_retry(
        &self,
        context: PrefetchPrepareContext<'_>,
        prepared: &mut TrackRequest,
        options: TrackStartOptions,
        refresh_attempted: &mut bool,
    ) -> Result<Arc<dyn RuntimeTrackHandle>, PrefetchPrepareError<R::Error>> {
        if wait_for_available_at(prepared, context.cancel, &self.inner.shutdown)
            .await
            .is_err()
            || !self.session_is_current(context.guild_id, context.session_id)
        {
            return Err(PrefetchPrepareError::Cancelled);
        }
        let first = self
            .inner
            .runtime
            .prepare_track_with_options(
                context.guild_id,
                context.session_id,
                context.incoming_id,
                prepared,
                self.inner.events.clone(),
                options,
            )
            .await
            .map_err(PrefetchPrepareError::Runtime);
        let Err(PrefetchPrepareError::Runtime(error)) = first else {
            return first;
        };
        if *refresh_attempted || !self.inner.runtime.is_retryable_playback_error(&error) {
            return Err(PrefetchPrepareError::Runtime(error));
        }
        *refresh_attempted = true;

        let refreshed = match self.inner.media.prepare_playback_fresh(prepared).await {
            Ok(refreshed) if refreshed.prepared != prepared.prepared => {
                refreshed.with_request_id(prepared.request_id)
            }
            Ok(_) => {
                warn!(
                    guild_id = context.guild_id.get(),
                    session_id = context.session_id,
                    incoming_playback_id = context.incoming_id.get(),
                    "fresh AutoMix source was identical; refusing retry loop"
                );
                return Err(PrefetchPrepareError::Runtime(error));
            }
            Err(refresh_error) => {
                let safe_error = sanitize_log_message(&refresh_error.to_string());
                warn!(
                    guild_id = context.guild_id.get(),
                    session_id = context.session_id,
                    incoming_playback_id = context.incoming_id.get(),
                    error = safe_error.as_str(),
                    "fresh AutoMix source acquisition failed"
                );
                return Err(PrefetchPrepareError::Runtime(error));
            }
        };
        *prepared = refreshed;
        if wait_for_available_at(prepared, context.cancel, &self.inner.shutdown)
            .await
            .is_err()
            || !self.session_is_current(context.guild_id, context.session_id)
        {
            return Err(PrefetchPrepareError::Cancelled);
        }
        self.inner
            .runtime
            .prepare_track_with_options(
                context.guild_id,
                context.session_id,
                context.incoming_id,
                prepared,
                self.inner.events.clone(),
                options,
            )
            .await
            .map_err(PrefetchPrepareError::Runtime)
    }
}

fn track_transition_timing(
    config: &AutoMixConfig,
    duration: std::time::Duration,
) -> Option<TransitionTiming> {
    if !config.enabled {
        return None;
    }
    plan_transition_timing(duration, duration, config.crossfade)
}

fn track_start_options(
    config: &AutoMixConfig,
    duration: Option<std::time::Duration>,
    initial_gain: f32,
) -> TrackStartOptions {
    let timing = duration.and_then(|duration| track_transition_timing(config, duration));
    let transition_after = timing.map(transition_event_after);
    TrackStartOptions {
        initial_gain,
        prefetch_after: transition_after
            .map(|transition_after| transition_after.saturating_sub(TRANSITION_PREPARE_LEAD)),
        transition_after,
        source_start: std::time::Duration::ZERO,
        seek_container_before_playback: false,
        tempo_envelope: None,
        equalizer_enabled: config.enabled,
        equalizer_transition: None,
    }
}

fn compensate_trimmed_source_events(options: &mut TrackStartOptions) {
    if options.tempo_envelope.is_some() || options.source_start.is_zero() {
        return;
    }
    options.prefetch_after = options
        .prefetch_after
        .map(|position| position.saturating_sub(options.source_start));
    options.transition_after = options
        .transition_after
        .map(|position| position.saturating_sub(options.source_start));
}

fn reset_beatmatched_options(options: &mut TrackStartOptions) {
    options.tempo_envelope = None;
    options.equalizer_transition = None;
    compensate_trimmed_source_events(options);
}

fn timing_for_plan(plan: &TransitionPlan) -> TransitionTiming {
    let fade_duration = if plan.kind == TransitionKind::Gapless {
        std::time::Duration::ZERO
    } else {
        plan.duration
    };
    TransitionTiming {
        prefetch_after: plan.outgoing_start.saturating_sub(fade_duration),
        transition_after: plan.outgoing_start,
        fade_duration,
    }
}

fn apply_native_plan_options(
    plan: &TransitionPlan,
    incoming_id: PlaybackId,
    options: &mut TrackStartOptions,
    outgoing_equalizer_transition: &mut Option<EqTransition>,
) {
    options.source_start = plan.incoming_start;
    options.tempo_envelope = plan.tempo_envelope;
    options.equalizer_transition = None;
    *outgoing_equalizer_transition = None;
    if plan.kind != TransitionKind::Gapless && plan.duration >= MIN_EQUALIZER_TRANSITION {
        let id = incoming_id.get();
        *outgoing_equalizer_transition = Some(EqTransition {
            id,
            source_start: plan.outgoing_start,
            duration: plan.duration,
            role: EqTransitionRole::Outgoing,
            harmonic_compatibility: plan.harmonic_compatibility,
        });
        options.equalizer_transition = Some(EqTransition {
            id,
            source_start: plan.incoming_start,
            duration: plan.duration,
            role: EqTransitionRole::Incoming,
            harmonic_compatibility: plan.harmonic_compatibility,
        });
    }
}

fn target_frame_scheduler_supported(support: FrameScheduledTransitionSupport) -> bool {
    matches!(
        support,
        FrameScheduledTransitionSupport::TrackPositionDelayedEvent
            | FrameScheduledTransitionSupport::SharedOutputFrame
    )
}

fn transition_event_after(timing: TransitionTiming) -> std::time::Duration {
    let early = timing
        .transition_after
        .saturating_sub(BEAT_ALIGNMENT_LOOKAHEAD);
    if early.is_zero() {
        timing.transition_after.min(MIN_TRANSITION_ARM_DELAY)
    } else {
        early
    }
}

fn transition_remaining_delay(
    current_position: std::time::Duration,
    transition_after: std::time::Duration,
    current_tempo: Option<(std::time::Duration, TempoEnvelope)>,
) -> std::time::Duration {
    current_tempo.map_or_else(
        || transition_after.saturating_sub(current_position),
        |(source_start, envelope)| {
            envelope
                .output_elapsed(transition_after.saturating_sub(source_start))
                .saturating_sub(
                    envelope.output_elapsed(current_position.saturating_sub(source_start)),
                )
        },
    )
}

async fn run_automix_fade(
    outgoing: Arc<dyn RuntimeTrackHandle>,
    incoming: Arc<dyn RuntimeTrackHandle>,
    duration: std::time::Duration,
    kind: TransitionKind,
    outgoing_base_gain: f32,
    incoming_base_gain: f32,
    peak_guard: AutoMixPeakGuard,
) {
    let steps = (duration.as_millis() / 50).clamp(1, 200) as u32;
    let interval = duration / steps;
    for step in 1..=steps {
        tokio::time::sleep(interval).await;
        let progress = step as f32 / steps as f32;
        let (outgoing_gain, incoming_gain) =
            automix_peak_safe_mix_gains(kind, progress, peak_guard);
        outgoing.set_volume(outgoing_base_gain * outgoing_gain);
        incoming.set_volume(incoming_base_gain * incoming_gain);
    }
}

struct StartedTrack {
    playback_id: PlaybackId,
    handle: Arc<dyn RuntimeTrackHandle>,
    analysis: Option<TrackAnalysis>,
    base_gain: f32,
}

#[async_trait]
impl<M, R> PlaybackService for PlaybackCoordinator<M, R>
where
    M: MediaBackend,
    R: VoiceRuntime,
{
    type Error = PlaybackError<M::Error, R::Error>;

    fn notify_state_update(&self, guild_id: GuildKey) {
        self.notify_state(guild_id);
    }

    fn subscribe_playback_notices(&self) -> Option<broadcast::Receiver<PlaybackNotice>> {
        Some(PlaybackCoordinator::subscribe_playback_notices(self))
    }

    async fn preflight_source(&self, source_url: &str) -> Result<(), Self::Error> {
        self.inner
            .media
            .resolve(source_url)
            .await
            .map(|_| ())
            .map_err(PlaybackError::Resolve)
    }

    async fn enqueue(
        &self,
        guild_id: GuildKey,
        source_url: &str,
    ) -> Result<EnqueueOutcome, Self::Error> {
        self.enqueue_impl(guild_id, source_url).await
    }

    async fn enqueue_as(
        &self,
        guild_id: GuildKey,
        source_url: &str,
        requested_by: UserKey,
    ) -> Result<EnqueueOutcome, Self::Error> {
        self.enqueue_impl_with_requester(guild_id, source_url, Some(requested_by))
            .await
    }

    fn playback_failure_kind(&self, error: &Self::Error) -> Option<PlaybackFailureKind> {
        match error {
            PlaybackError::Resolve(error) => self.inner.media.playback_failure_kind(error),
            PlaybackError::Runtime(error) => self.inner.runtime.playback_failure_kind(error),
            PlaybackError::SessionExpired
            | PlaybackError::Shutdown
            | PlaybackError::TrackSkipped
            | PlaybackError::QueueFull => None,
        }
    }

    fn queue_preview(&self, guild_id: GuildKey, limit: usize) -> Option<QueuePreview> {
        Self::queue_preview(self, guild_id, limit)
    }

    fn requester_for(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<UserKey> {
        Self::requester_for(self, guild_id, request_id)
    }

    fn voice_member_ids(&self, guild_id: GuildKey) -> Vec<UserKey> {
        Self::voice_member_ids(self, guild_id)
    }

    async fn now_playing_snapshot(&self, guild_id: GuildKey) -> Option<NowPlayingSnapshot> {
        Self::now_playing_snapshot(self, guild_id).await
    }

    async fn toggle_loop(&self, guild_id: GuildKey) -> Option<bool> {
        Self::toggle_loop(self, guild_id).await
    }

    async fn toggle_loop_for_request(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<bool> {
        Self::toggle_loop_for_request(self, guild_id, request_id).await
    }

    async fn skip(&self, guild_id: GuildKey) -> Option<bool> {
        Self::skip(self, guild_id).await
    }

    async fn skip_for_request(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<bool> {
        Self::skip_for_request(self, guild_id, request_id).await
    }

    fn has_current_track(&self, guild_id: GuildKey) -> bool {
        Self::has_current_track(self, guild_id)
    }

    fn current_voice_session_id(&self, guild_id: GuildKey) -> Option<u64> {
        Self::current_voice_session_id(self, guild_id)
    }

    async fn toggle_shuffle(&self, guild_id: GuildKey) -> Option<bool> {
        Self::toggle_shuffle(self, guild_id).await
    }

    async fn toggle_shuffle_for_request(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<bool> {
        Self::toggle_shuffle_for_request(self, guild_id, request_id).await
    }

    fn shuffle_enabled(&self, guild_id: GuildKey) -> bool {
        Self::shuffle_enabled(self, guild_id)
    }

    fn automix_enabled(&self, guild_id: GuildKey) -> bool {
        Self::automix_enabled(self, guild_id)
    }

    async fn toggle_automix(&self, guild_id: GuildKey) -> Option<bool> {
        Self::toggle_automix(self, guild_id).await
    }

    async fn toggle_automix_for_request(
        &self,
        guild_id: GuildKey,
        request_id: wotoha_core::TrackRequestId,
    ) -> Option<bool> {
        Self::toggle_automix_for_request(self, guild_id, request_id).await
    }

    async fn restart_snapshot(&self, guild_id: GuildKey) -> Option<PlaybackRestartSnapshot> {
        Self::restart_snapshot(self, guild_id).await
    }

    async fn restore_restart_snapshot(
        &self,
        guild_id: GuildKey,
        snapshot: PlaybackRestartSnapshot,
    ) -> bool {
        Self::restore_restart_snapshot(self, guild_id, snapshot).await
    }

    async fn disconnect_guild(&self, guild_id: GuildKey) {
        Self::disconnect_guild(self, guild_id).await;
    }

    fn bootstrap_voice_state(
        &self,
        guild_id: GuildKey,
        bot_channel: ChannelKey,
        peers: Vec<VoicePeerSnapshot>,
    ) -> VoiceUpdateDecision {
        Self::bootstrap_voice_state(self, guild_id, bot_channel, peers)
    }

    fn update_bot_voice_channel(&self, guild_id: GuildKey, new_channel: Option<ChannelKey>) {
        Self::update_bot_voice_channel(self, guild_id, new_channel);
    }

    fn clear_voice_state(&self, guild_id: GuildKey) {
        Self::clear_voice_state(self, guild_id);
    }

    fn apply_peer_voice_state(
        &self,
        guild_id: GuildKey,
        user_id: UserKey,
        old_channel: Option<ChannelKey>,
        new_channel: Option<ChannelKey>,
    ) -> VoiceUpdateDecision {
        Self::apply_peer_voice_state(self, guild_id, user_id, old_channel, new_channel)
    }

    fn voice_action_access(
        &self,
        guild_id: GuildKey,
        actor_channel: Option<ChannelKey>,
    ) -> VoiceActionAccess {
        Self::voice_action_access(self, guild_id, actor_channel)
    }

    fn voice_action_access_for_user(
        &self,
        guild_id: GuildKey,
        user_id: UserKey,
    ) -> VoiceActionAccess {
        Self::voice_action_access_for_user(self, guild_id, user_id)
    }

    fn voice_connected(&self, guild_id: GuildKey) -> bool {
        Self::voice_connected(self, guild_id)
    }

    fn loop_enabled(&self, guild_id: GuildKey) -> bool {
        Self::loop_enabled(self, guild_id)
    }
}

impl GuildVoiceIndex {
    fn bootstrap(
        &mut self,
        bot_channel: ChannelKey,
        peers: Vec<VoicePeerSnapshot>,
    ) -> VoiceUpdateDecision {
        self.clear();
        self.bot_channel = Some(bot_channel);
        self.bootstrapped = true;

        for peer in peers {
            if !peer.is_bot {
                self.set_peer_channel(peer.user_id, Some(peer.channel_id));
                if peer.is_deafened {
                    self.deafened_users.insert(peer.user_id);
                }
            }
        }

        self.decision()
    }

    fn update_bot_channel(&mut self, new_channel: Option<ChannelKey>) {
        self.bot_channel = new_channel;
    }

    fn clear(&mut self) {
        self.bot_channel = None;
        self.peers_by_user.clear();
        self.deafened_users.clear();
        self.peer_counts_by_channel.clear();
        self.bootstrapped = false;
    }

    fn apply_peer_update(
        &mut self,
        user_id: UserKey,
        old_channel: Option<ChannelKey>,
        new_channel: Option<ChannelKey>,
    ) -> VoiceUpdateDecision {
        if !self.bootstrapped {
            return VoiceUpdateDecision::Ignore;
        }

        let tracked_old = self.peers_by_user.get(&user_id).copied();
        let effective_old = tracked_old.or(old_channel);
        if effective_old == new_channel {
            return self.decision();
        }

        self.set_peer_channel(user_id, new_channel);
        self.decision()
    }

    fn action_access(&self, actor_channel: Option<ChannelKey>) -> VoiceActionAccess {
        let Some(actor_channel) = actor_channel else {
            return VoiceActionAccess::UserNotInVoice;
        };
        let Some(bot_channel) = self.bot_channel else {
            return VoiceActionAccess::NoActiveChannel;
        };

        if actor_channel == bot_channel {
            VoiceActionAccess::SameChannel {
                channel_id: bot_channel,
            }
        } else {
            VoiceActionAccess::DifferentChannel {
                active_channel: bot_channel,
                actor_channel,
            }
        }
    }

    fn set_peer_channel(&mut self, user_id: UserKey, new_channel: Option<ChannelKey>) {
        if let Some(previous_channel) = self.peers_by_user.remove(&user_id) {
            self.decrement_channel(previous_channel);
        }

        if let Some(channel_id) = new_channel {
            self.peers_by_user.insert(user_id, channel_id);
            *self.peer_counts_by_channel.entry(channel_id).or_default() += 1;
        } else {
            self.deafened_users.remove(&user_id);
        }
    }

    fn decrement_channel(&mut self, channel_id: ChannelKey) {
        let remove_entry = match self.peer_counts_by_channel.get_mut(&channel_id) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            Some(_) => true,
            None => false,
        };

        if remove_entry {
            self.peer_counts_by_channel.remove(&channel_id);
        }
    }

    fn decision(&self) -> VoiceUpdateDecision {
        if !self.bootstrapped {
            return VoiceUpdateDecision::Ignore;
        }

        let Some(bot_channel) = self.bot_channel else {
            return VoiceUpdateDecision::Ignore;
        };

        if self
            .peer_counts_by_channel
            .get(&bot_channel)
            .copied()
            .unwrap_or_default()
            == 0
        {
            VoiceUpdateDecision::DisconnectAlone
        } else {
            VoiceUpdateDecision::StayConnected
        }
    }
}

fn take_flush_action<ME, RE>(playback: &mut PlaybackRuntime<ME, RE>) -> FlushAction<ME, RE>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    while {
        let next = playback.next_commit_seq;
        playback.cancelled_enqueues.remove(&next)
    } {
        playback.next_commit_seq += 1;
    }
    let sequence = playback.next_commit_seq;
    let Some(pending) = playback.pending_enqueues.get_mut(&sequence) else {
        return FlushAction::WaitForEarlier;
    };
    let Some(outcome) = pending.outcome.take() else {
        return FlushAction::WaitForEarlier;
    };

    let Some(mut pending) = playback.pending_enqueues.remove(&sequence) else {
        return FlushAction::WaitForEarlier;
    };
    playback.next_commit_seq += 1;

    match outcome {
        Err(error) => FlushAction::Fail {
            completion: pending.completion.take(),
            error,
        },
        Ok(request) => {
            let now_playing = playback.logical.enqueue(request.clone());
            if now_playing {
                FlushAction::StartCurrent {
                    completion: pending.completion.take(),
                    request,
                    source_start: pending.source_start,
                }
            } else {
                FlushAction::CommitQueued {
                    completion: pending.completion.take(),
                    request,
                }
            }
        }
    }
}

fn invalidate_prepared_transition<ME, RE>(
    playback: &mut PlaybackRuntime<ME, RE>,
) -> Option<Arc<dyn RuntimeTrackHandle>>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    cancel_active_equalizer(playback);
    playback.expected_end_override = None;
    bump_prefetch_generation(playback);
    playback.fallback_replacement_generation = None;
    playback.transition_due = None;
    playback.automix_rearm_in_progress = None;
    playback.prepared_transition.take().map(|prepared| {
        cancel_prepared_equalizer(&prepared, playback.active_handle.as_ref());
        prepared.incoming.handle
    })
}

fn bump_prefetch_generation<ME, RE>(playback: &mut PlaybackRuntime<ME, RE>)
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    playback.prefetch_generation = playback.prefetch_generation.wrapping_add(1);
    if let Some((_, cancel)) = playback.pending_prefetch.take() {
        cancel.cancel();
    }
}

fn unix_now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs().min(i64::MAX as u64) as i64)
}

fn unix_after_duration(now_unix_seconds: i64, duration: Duration) -> i64 {
    let whole_seconds = duration.as_secs().min(i64::MAX as u64) as i64;
    let round_up = i64::from(duration.subsec_nanos() > 0);
    now_unix_seconds
        .saturating_add(whole_seconds)
        .saturating_add(round_up)
}

fn expected_end_after_transition(
    stable_end: i64,
    duration: Duration,
    transition_after: Duration,
    fade_duration: Duration,
    current_tempo: Option<(Duration, TempoEnvelope)>,
) -> Option<i64> {
    let remaining_after_transition = current_tempo.map_or_else(
        || duration.saturating_sub(transition_after),
        |(source_start, envelope)| {
            envelope
                .output_elapsed(duration.saturating_sub(source_start))
                .saturating_sub(
                    envelope.output_elapsed(transition_after.saturating_sub(source_start)),
                )
        },
    );
    let shortened_by = remaining_after_transition.saturating_sub(fade_duration);
    let whole_seconds = shortened_by.as_secs().min(i64::MAX as u64) as i64;
    let proposed_end = stable_end.saturating_sub(whole_seconds);
    (proposed_end < stable_end).then_some(proposed_end)
}

fn expected_end_for_snapshot(
    stable_end: &mut Option<(PlaybackId, i64)>,
    committed_override: Option<(PlaybackId, i64)>,
    playback_id: PlaybackId,
    now_unix_seconds: i64,
    duration: Option<Duration>,
    position: Option<Duration>,
    current_tempo: Option<(Duration, TempoEnvelope)>,
) -> Option<i64> {
    let duration = duration?;
    let override_end = committed_override
        .filter(|(current_id, _)| *current_id == playback_id)
        .map(|(_, end)| end);
    let stable = match position {
        Some(position) => {
            let remaining = current_tempo.map_or_else(
                || duration.saturating_sub(position),
                |(source_start, envelope)| {
                    envelope
                        .output_elapsed(duration.saturating_sub(source_start))
                        .saturating_sub(
                            envelope.output_elapsed(position.saturating_sub(source_start)),
                        )
                },
            );
            let end = unix_after_duration(now_unix_seconds, remaining);
            match *stable_end {
                Some((current_id, stable))
                    if current_id == playback_id
                        && stable.abs_diff(end) <= EXPECTED_END_DRIFT_THRESHOLD.as_secs() =>
                {
                    Some(stable)
                }
                _ => {
                    *stable_end = Some((playback_id, end));
                    Some(end)
                }
            }
        }
        None => (*stable_end)
            .filter(|(current_id, _)| *current_id == playback_id)
            .map(|(_, stable)| stable),
    };
    stable.into_iter().chain(override_end).min()
}

fn commit_earlier_expected_end(
    committed_override: &mut Option<(PlaybackId, i64)>,
    playback_id: PlaybackId,
    natural_end: i64,
    stable_end: Option<i64>,
    proposed_end: i64,
) -> bool {
    if proposed_end >= natural_end
        || stable_end.is_some_and(|current| proposed_end >= current)
        || committed_override.is_some_and(|(current_id, current)| {
            current_id == playback_id && proposed_end >= current
        })
    {
        return false;
    }
    *committed_override = Some((playback_id, proposed_end));
    true
}

fn cancel_active_equalizer<ME, RE>(playback: &mut PlaybackRuntime<ME, RE>)
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    let Some((_, transition_id)) = playback.active_equalizer_transition.take() else {
        return;
    };
    let active = playback.active_handle.clone();
    let retiring = playback
        .retiring_handle
        .as_ref()
        .map(|(_, handle)| handle.clone());
    if let Some(handle) = active {
        handle.cancel_equalizer_transition(transition_id);
    }
    if let Some(handle) = retiring {
        handle.cancel_equalizer_transition(transition_id);
    }
}

fn cancel_prepared_equalizer(
    prepared: &PreparedTransition,
    outgoing: Option<&Arc<dyn RuntimeTrackHandle>>,
) {
    let Some(transition) = prepared.outgoing_equalizer_transition else {
        return;
    };
    if let Some(outgoing) = outgoing {
        outgoing.cancel_equalizer_transition(transition.id);
    }
    prepared
        .incoming
        .handle
        .cancel_equalizer_transition(transition.id);
}

fn abort_analysis_tasks<ME, RE>(playback: &mut PlaybackRuntime<ME, RE>)
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    for (_, task) in playback.analysis_tasks.drain() {
        task.abort();
    }
    playback.analysis_in_flight.clear();
}

fn drain_pending<ME, RE>(playback: &mut PlaybackRuntime<ME, RE>) -> Vec<CompletionSender<ME, RE>>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    playback.cancelled_enqueues.clear();
    std::mem::take(&mut playback.pending_enqueues)
        .into_values()
        .filter_map(|mut pending| pending.completion.take())
        .collect()
}

fn remove_pending<ME, RE>(
    session: &GuildSession<ME, RE>,
    sequence: u64,
) -> Option<CompletionSender<ME, RE>>
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
{
    let mut playback = session.playback.lock();
    playback
        .pending_enqueues
        .remove(&sequence)
        .and_then(|mut pending| pending.completion.take())
}

fn complete_all<ME, RE, F>(pending: Vec<CompletionSender<ME, RE>>, error: F)
where
    ME: std::error::Error + Send + Sync + 'static,
    RE: std::error::Error + Send + Sync + 'static,
    F: Fn() -> PlaybackError<ME, RE>,
{
    for completion in pending {
        let _ = completion.send(Err(error()));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GuildVoiceIndex, MAX_CRITICAL_EVENT_OVERFLOW, MAX_PENDING_ENQUEUES, PendingEnqueue,
        PlayRequestOptions, PlaybackCoordinator, PlaybackError, SourceWaitCancelled,
        TelemetryPlaybackState, TempoEnvelope, available_at_wait_duration, classify_track_end,
        commit_earlier_expected_end, compensate_trimmed_source_events,
        expected_end_after_transition, expected_end_for_snapshot, queue_critical_overflow,
        run_automix_fade, track_error_is_abnormal, track_start_options, wait_for_available_at,
    };
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use std::{
        collections::{HashMap, VecDeque},
        fmt,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::{
        sync::{Notify, oneshot},
        task::JoinHandle,
        time::timeout,
    };
    use tokio_util::sync::CancellationToken;
    use wotoha_contracts::{
        ChannelKey, EnqueueOutcome, FrameScheduledTransitionSupport, GuildKey, MediaBackend,
        PlaybackId, PlaybackRestartSnapshot, PlaybackRuntimeEvent, RuntimeEventSink,
        RuntimeTrackHandle, TrackEndReason, TrackEndSourceOutcome, TrackStartOptions,
        TransitionArmFailureKind, TransitionArmResult, UserKey, VoiceActionAccess,
        VoicePeerSnapshot, VoiceRuntime,
    };
    use wotoha_core::{
        PreparedSource, TrackMetadata, TrackRequest,
        automix::{
            AutoMixConfig, AutoMixPeakGuard, EqTransition, EqTransitionRole, TrackAnalysis,
            TransitionKind, automix_mix_gains, automix_peak_safe_mix_gains,
        },
        config::LoudnessConfig,
    };
    use wotoha_telemetry::TelemetryRecorder;
    use wotoha_telemetry::{SessionHistory, SessionHistoryConfig};

    #[test]
    fn track_end_classifier_handles_metadata_and_source_outcomes() {
        let cases = [
            (
                "15 second video ended at 14.7 seconds",
                TrackEndReason::Completed,
                Some(Duration::from_millis(14_700)),
                Some(Duration::from_secs(15)),
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::UnexpectedEof),
                false,
                false,
            ),
            (
                "known failure with three seconds or less remaining",
                TrackEndReason::Completed,
                Some(Duration::from_secs(147)),
                Some(Duration::from_secs(150)),
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::UnexpectedEof),
                false,
                false,
            ),
            (
                "known failed source without a position",
                TrackEndReason::Completed,
                None,
                Some(Duration::from_secs(150)),
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::ConnectionReset),
                false,
                true,
            ),
            (
                "whole-second metadata rounding",
                TrackEndReason::Completed,
                Some(Duration::from_secs(148)),
                Some(Duration::from_secs(150)),
                TrackEndSourceOutcome::Incomplete,
                false,
                false,
            ),
            (
                "unread container trailer",
                TrackEndReason::Completed,
                Some(Duration::from_secs(96)),
                Some(Duration::from_secs(100)),
                TrackEndSourceOutcome::Incomplete,
                false,
                false,
            ),
            (
                "failed live stream with unknown duration",
                TrackEndReason::Completed,
                Some(Duration::from_secs(35)),
                None,
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::ConnectionReset),
                true,
                false,
            ),
            (
                "preview shorter than metadata",
                TrackEndReason::Completed,
                Some(Duration::from_secs(30)),
                Some(Duration::from_secs(180)),
                TrackEndSourceOutcome::Complete,
                false,
                true,
            ),
            (
                "stopped track is never abnormal",
                TrackEndReason::Stopped,
                Some(Duration::from_secs(5)),
                Some(Duration::from_secs(180)),
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::BrokenPipe),
                false,
                false,
            ),
            (
                "incomplete live source has no duration evidence",
                TrackEndReason::Completed,
                Some(Duration::from_secs(35)),
                None,
                TrackEndSourceOutcome::Incomplete,
                false,
                false,
            ),
        ];

        for (name, reason, position, duration, source_outcome, abnormal, metadata_mismatch) in cases
        {
            let actual = classify_track_end(reason, position, duration, source_outcome);
            assert_eq!(
                actual.abnormal, abnormal,
                "unexpected abnormal classification for {name}"
            );
            assert_eq!(
                actual.metadata_mismatch, metadata_mismatch,
                "unexpected metadata warning classification for {name}"
            );
        }
    }

    #[test]
    fn track_error_classifier_uses_position_and_duration_for_every_source_outcome() {
        let outcomes = [
            TrackEndSourceOutcome::Unknown,
            TrackEndSourceOutcome::Complete,
            TrackEndSourceOutcome::Incomplete,
            TrackEndSourceOutcome::Failed(std::io::ErrorKind::UnexpectedEof),
        ];
        let cases = [
            (
                "much time remains",
                Some(Duration::from_secs(60)),
                Some(Duration::from_secs(120)),
                true,
            ),
            (
                "five seconds remain",
                Some(Duration::from_secs(115)),
                Some(Duration::from_secs(120)),
                true,
            ),
            (
                "two seconds remain",
                Some(Duration::from_secs(118)),
                Some(Duration::from_secs(120)),
                false,
            ),
            (
                "duration is unknown",
                Some(Duration::from_secs(60)),
                None,
                true,
            ),
            (
                "position is unknown",
                None,
                Some(Duration::from_secs(120)),
                true,
            ),
        ];

        for outcome in outcomes {
            for (name, position, duration, expected) in cases {
                assert_eq!(
                    track_error_is_abnormal(position, duration),
                    expected,
                    "unexpected classification for {name} with {outcome:?} source outcome"
                );
            }
        }
    }

    #[tokio::test]
    async fn abnormal_end_resumes_at_the_interrupted_position_and_keeps_the_request() {
        let guild_id = GuildKey::new(290);
        let (playback, _, runtime, request, first) =
            start_seekable_track(guild_id, "resume-position").await;
        let position = Duration::from_secs(47);
        playback
            .get_session(guild_id)
            .unwrap()
            .playback
            .lock()
            .current_tempo = Some((
            Duration::ZERO,
            TempoEnvelope::new(0.9, 1.0, Duration::from_secs(20), Duration::from_secs(10)),
        ));
        runtime.set_position(first.playback_id, position);

        send_failed_end(
            &playback,
            guild_id,
            first.session_id,
            first.playback_id,
            position,
        )
        .await;

        let played = runtime.played();
        assert_eq!(played.len(), 2);
        assert_eq!(runtime.start_options()[1].1.source_start, position);
        assert!(runtime.start_options()[1].1.seek_container_before_playback);
        assert!(runtime.start_options()[1].1.tempo_envelope.is_none());
        let snapshot = playback
            .now_playing_snapshot(guild_id)
            .await
            .expect("resumed request should remain current");
        assert_eq!(snapshot.request_id, request.request_id);
        assert_eq!(snapshot.playback_id, played[1].playback_id);
        assert_eq!(snapshot.position, Some(position));
        assert!(snapshot.expected_end_unix_seconds.is_some());
        assert!(
            playback
                .get_session(guild_id)
                .unwrap()
                .playback
                .lock()
                .current_tempo
                .is_none()
        );

        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Completed,
            )
            .await;
        assert_eq!(
            playback
                .get_session(guild_id)
                .unwrap()
                .playback
                .lock()
                .current_playback_id,
            Some(played[1].playback_id)
        );
    }

    #[tokio::test]
    async fn resume_budget_is_three_and_each_resume_needs_five_seconds_of_progress() {
        let guild_id = GuildKey::new(291);
        let (playback, _, runtime, _, first) =
            start_seekable_track(guild_id, "resume-budget").await;
        let mut current = first;
        for position_seconds in [20, 25, 30] {
            send_failed_end(
                &playback,
                guild_id,
                current.session_id,
                current.playback_id,
                Duration::from_secs(position_seconds),
            )
            .await;
            current = runtime.played().last().unwrap().clone();
        }
        assert_eq!(runtime.played().len(), 4);
        assert_eq!(
            runtime.start_options()[1].1.source_start,
            Duration::from_secs(20)
        );
        assert_eq!(
            runtime.start_options()[2].1.source_start,
            Duration::from_secs(25)
        );
        assert_eq!(
            runtime.start_options()[3].1.source_start,
            Duration::from_secs(30)
        );

        send_failed_end(
            &playback,
            guild_id,
            current.session_id,
            current.playback_id,
            Duration::from_secs(35),
        )
        .await;
        assert_eq!(runtime.played().len(), 4);
        wait_for_current_playback(&playback, guild_id, None).await;

        let guild_id = GuildKey::new(292);
        let (playback, _, runtime, _, first) =
            start_seekable_track(guild_id, "resume-progress").await;
        send_failed_end(
            &playback,
            guild_id,
            first.session_id,
            first.playback_id,
            Duration::from_secs(20),
        )
        .await;
        let resumed = runtime.played()[1].clone();
        send_failed_end(
            &playback,
            guild_id,
            resumed.session_id,
            resumed.playback_id,
            Duration::from_millis(24_999),
        )
        .await;
        assert_eq!(runtime.played().len(), 2);
        wait_for_current_playback(&playback, guild_id, None).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_retries_failed_starts_at_one_three_and_six_seconds() {
        let guild_id = GuildKey::new(302);
        let (playback, media, runtime, request, first) =
            start_seekable_track(guild_id, "resume-start-retries").await;
        for version in 1..=3 {
            media.fresh_with(
                "resume-start-retries",
                Ok(seekable_fresh_source(&request, version)),
            );
        }
        for message in [
            "connection failed 1",
            "connection failed 2",
            "connection failed 3",
        ] {
            runtime.fail_play_for(
                "resume-start-retries",
                TestRuntimeError::restored_start(message),
            );
        }
        let task_playback = playback.clone();
        let task = tokio::spawn(async move {
            send_failed_end(
                &task_playback,
                guild_id,
                first.session_id,
                first.playback_id,
                Duration::from_secs(42),
            )
            .await;
        });

        yield_until_attempt_count(&runtime, 2).await;
        yield_until_play_failure_count(&runtime, 1).await;
        tokio::time::advance(Duration::from_millis(999)).await;
        tokio::task::yield_now().await;
        assert_eq!(runtime.attempts().len(), 2);
        tokio::time::advance(Duration::from_millis(1)).await;
        yield_until_attempt_count(&runtime, 3).await;
        yield_until_play_failure_count(&runtime, 2).await;

        tokio::time::advance(Duration::from_secs(3)).await;
        yield_until_attempt_count(&runtime, 4).await;
        yield_until_play_failure_count(&runtime, 3).await;

        tokio::time::advance(Duration::from_secs(6)).await;
        yield_until_attempt_count(&runtime, 5).await;
        task.await.unwrap();

        assert_eq!(runtime.played().len(), 2);
        assert_eq!(media.fresh_call_count(), 3);
        assert!(
            runtime.start_options()[1..]
                .iter()
                .all(
                    |(_, options)| options.source_start == Duration::from_secs(42)
                        && options.seek_container_before_playback
                        && options.tempo_envelope.is_none()
                )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn skip_disconnect_and_shutdown_cancel_resume_retry_delays() {
        let guild_id = GuildKey::new(303);
        let (playback, media, runtime, _, first) =
            start_seekable_track(guild_id, "resume-delay-skip").await;
        runtime.fail_play_for(
            "resume-delay-skip",
            TestRuntimeError::restored_start("temporary connection failure"),
        );
        let task_playback = playback.clone();
        let task = tokio::spawn(async move {
            send_failed_end(
                &task_playback,
                guild_id,
                first.session_id,
                first.playback_id,
                Duration::from_secs(42),
            )
            .await;
        });
        yield_until_attempt_count(&runtime, 2).await;
        yield_until_play_failure_count(&runtime, 1).await;
        assert_eq!(playback.skip(guild_id).await, Some(false));
        task.await.unwrap();
        assert_eq!(runtime.attempts().len(), 2);
        assert_eq!(media.fresh_call_count(), 0);

        let guild_id = GuildKey::new(304);
        let (playback, media, runtime, _, first) =
            start_seekable_track(guild_id, "resume-delay-disconnect").await;
        runtime.fail_play_for(
            "resume-delay-disconnect",
            TestRuntimeError::restored_start("temporary connection failure"),
        );
        let task_playback = playback.clone();
        let task = tokio::spawn(async move {
            send_failed_end(
                &task_playback,
                guild_id,
                first.session_id,
                first.playback_id,
                Duration::from_secs(42),
            )
            .await;
        });
        yield_until_attempt_count(&runtime, 2).await;
        yield_until_play_failure_count(&runtime, 1).await;
        playback.disconnect_guild(guild_id).await;
        task.await.unwrap();
        assert_eq!(runtime.attempts().len(), 2);
        assert_eq!(media.fresh_call_count(), 0);

        let guild_id = GuildKey::new(305);
        let (playback, media, runtime, _, first) =
            start_seekable_track(guild_id, "resume-delay-shutdown").await;
        runtime.fail_play_for(
            "resume-delay-shutdown",
            TestRuntimeError::restored_start("temporary connection failure"),
        );
        let task_playback = playback.clone();
        let task = tokio::spawn(async move {
            send_failed_end(
                &task_playback,
                guild_id,
                first.session_id,
                first.playback_id,
                Duration::from_secs(42),
            )
            .await;
        });
        yield_until_attempt_count(&runtime, 2).await;
        yield_until_play_failure_count(&runtime, 1).await;
        playback.shutdown();
        task.await.unwrap();
        assert_eq!(runtime.attempts().len(), 2);
        assert_eq!(media.fresh_call_count(), 0);
    }

    #[tokio::test]
    async fn loop_replay_resets_resume_budget_but_keeps_one_notice_per_request() {
        let guild_id = GuildKey::new(306);
        let (playback, _, runtime, _, first) =
            start_seekable_track(guild_id, "resume-loop-budget").await;
        let mut notices = playback.subscribe_playback_notices();
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        let mut current = first;
        for position in [20, 25, 30] {
            send_failed_end(
                &playback,
                guild_id,
                current.session_id,
                current.playback_id,
                Duration::from_secs(position),
            )
            .await;
            current = runtime.played().last().unwrap().clone();
        }
        send_failed_end(
            &playback,
            guild_id,
            current.session_id,
            current.playback_id,
            Duration::from_secs(35),
        )
        .await;
        let replay = runtime.played().last().unwrap().clone();
        assert_eq!(runtime.played().len(), 5);
        assert!(
            playback
                .get_session(guild_id)
                .unwrap()
                .playback
                .lock()
                .resume_progress
                .is_none()
        );

        send_failed_end(
            &playback,
            guild_id,
            replay.session_id,
            replay.playback_id,
            Duration::from_secs(35),
        )
        .await;

        assert_eq!(runtime.played().len(), 6);
        assert_eq!(
            runtime.start_options()[5].1.source_start,
            Duration::from_secs(35)
        );
        assert!(notices.try_recv().is_ok());
        assert!(matches!(
            notices.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_resume_seek_gives_up_without_starting_at_zero() {
        let guild_id = GuildKey::new(293);
        let (playback, _, runtime, _, first) =
            start_seekable_track(guild_id, "resume-seek-fails").await;
        for attempt in 1..=4 {
            runtime.fail_play_for(
                "resume-seek-fails",
                TestRuntimeError::restored_start(format!("seek failed {attempt}")),
            );
        }
        let task_playback = playback.clone();
        let task = tokio::spawn(async move {
            send_failed_end(
                &task_playback,
                guild_id,
                first.session_id,
                first.playback_id,
                Duration::from_secs(61),
            )
            .await;
        });

        yield_until_attempt_count(&runtime, 2).await;
        yield_until_play_failure_count(&runtime, 1).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        yield_until_attempt_count(&runtime, 3).await;
        yield_until_play_failure_count(&runtime, 2).await;
        tokio::time::advance(Duration::from_secs(3)).await;
        yield_until_attempt_count(&runtime, 4).await;
        yield_until_play_failure_count(&runtime, 3).await;
        tokio::time::advance(Duration::from_secs(6)).await;
        yield_until_attempt_count(&runtime, 5).await;
        task.await.unwrap();

        assert_eq!(runtime.played().len(), 1);
        assert_eq!(runtime.start_options().len(), 5);
        assert!(
            runtime.start_options()[1..]
                .iter()
                .all(
                    |(_, options)| options.source_start == Duration::from_secs(61)
                        && options.seek_container_before_playback
                )
        );
        wait_for_current_playback(&playback, guild_id, None).await;
    }

    #[tokio::test]
    async fn non_seekable_source_gives_up_without_a_resume_attempt() {
        let guild_id = GuildKey::new(294);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let request =
            track_request_with_duration("resume-nonseekable", Some(Duration::from_secs(300)));
        media.resolve_with("resume-nonseekable", Ok(request));
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        playback
            .enqueue_impl(guild_id, "resume-nonseekable")
            .await
            .unwrap();
        let first = runtime.played()[0].clone();

        send_failed_end(
            &playback,
            guild_id,
            first.session_id,
            first.playback_id,
            Duration::from_secs(120),
        )
        .await;

        assert_eq!(runtime.played().len(), 1);
        assert_eq!(runtime.start_options().len(), 1);
        wait_for_current_playback(&playback, guild_id, None).await;
    }

    #[tokio::test]
    async fn hls_track_error_with_unknown_source_notifies_before_advancing() {
        let guild_id = GuildKey::new(302);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let mut broken_request =
            track_request_with_duration("hls-midstream-error", Some(Duration::from_secs(300)));
        broken_request.prepared = PreparedSource::hls(
            "https://media.example.invalid/hls-midstream-error.m3u8",
            Vec::<wotoha_core::PreparedHeader>::new().into_boxed_slice(),
            None,
        );
        let next_request =
            track_request_with_duration("hls-next-track", Some(Duration::from_secs(180)));
        media.resolve_with("hls-midstream-error", Ok(broken_request));
        media.resolve_with("hls-next-track", Ok(next_request.clone()));
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        let mut notices = playback.subscribe_playback_notices();

        playback
            .enqueue_impl(guild_id, "hls-midstream-error")
            .await
            .expect("HLS-like track should start");
        runtime.wait_for_play_count(1).await;
        playback
            .enqueue_impl(guild_id, "hls-next-track")
            .await
            .expect("next track should queue");
        let first = runtime.played()[0].clone();

        playback
            .handle_track_error(
                guild_id,
                first.session_id,
                first.playback_id,
                Some(Duration::from_secs(120)),
                TrackEndSourceOutcome::Unknown,
                "midstream decoder error",
            )
            .await;

        let notice = notices
            .try_recv()
            .expect("the failed HLS-like track should notify listeners");
        assert_eq!(notice.guild_id, guild_id);
        assert_eq!(notice.title.as_ref(), "hls-midstream-error");
        assert!(notice.next_track_follows);
        assert!(!notice.looping);
        assert!(matches!(
            notices.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        runtime.wait_for_play_count(2).await;
        assert_eq!(runtime.played().len(), 2);
        assert_eq!(runtime.played()[1].key, "hls-next-track");
        assert_eq!(
            playback
                .now_playing_snapshot(guild_id)
                .await
                .expect("next track should be current")
                .metadata
                .title
                .as_ref(),
            "hls-next-track"
        );
    }

    #[tokio::test]
    async fn track_error_with_three_seconds_remaining_advances_without_resume_or_notice() {
        let guild_id = GuildKey::new(301);
        let (playback, _, runtime, _, first) =
            start_seekable_track(guild_id, "resume-near-end-error").await;
        let mut notices = playback.subscribe_playback_notices();

        playback
            .handle_track_error(
                guild_id,
                first.session_id,
                first.playback_id,
                Some(Duration::from_secs(297)),
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::UnexpectedEof),
                "damaged trailing frame",
            )
            .await;

        assert_eq!(runtime.played().len(), 1);
        assert_eq!(runtime.start_options().len(), 1);
        assert!(matches!(
            notices.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        wait_for_current_playback(&playback, guild_id, None).await;
    }

    #[tokio::test]
    async fn track_error_resumes_and_loop_settings_survive_the_replacement() {
        let guild_id = GuildKey::new(298);
        let (playback, _, runtime, request, first) =
            start_seekable_track(guild_id, "resume-track-error").await;
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        playback
            .handle_track_error(
                guild_id,
                first.session_id,
                first.playback_id,
                Some(Duration::from_secs(71)),
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::InvalidData),
                "decoder error",
            )
            .await;
        let played = runtime.played();
        assert_eq!(played.len(), 2);
        assert_eq!(
            runtime.start_options()[1].1.source_start,
            Duration::from_secs(71)
        );
        assert_eq!(
            playback
                .now_playing_snapshot(guild_id)
                .await
                .unwrap()
                .request_id,
            request.request_id
        );
        assert!(playback.loop_enabled(guild_id));
        assert!(!playback.shuffle_enabled(guild_id));
    }

    #[tokio::test]
    async fn track_error_resume_keeps_shuffle_enabled() {
        let guild_id = GuildKey::new(300);
        let (playback, _, runtime, _, first) =
            start_seekable_track(guild_id, "resume-track-error-shuffle").await;
        assert_eq!(playback.toggle_shuffle(guild_id).await, Some(true));
        playback
            .handle_track_error(
                guild_id,
                first.session_id,
                first.playback_id,
                Some(Duration::from_secs(71)),
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::InvalidData),
                "decoder error",
            )
            .await;

        assert_eq!(runtime.played().len(), 2);
        assert_eq!(
            runtime.start_options()[1].1.source_start,
            Duration::from_secs(71)
        );
        assert!(playback.shuffle_enabled(guild_id));
        assert!(!playback.loop_enabled(guild_id));
    }

    #[tokio::test]
    async fn failed_resume_notice_is_bounded_and_looping_requests_are_not_repeated() {
        let guild_id = GuildKey::new(299);
        let (playback, _, runtime, request, first) =
            start_seekable_track(guild_id, "resume-notice").await;
        let mut notices = playback.subscribe_playback_notices();
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        runtime.fail_play_for(
            "resume-notice",
            TestRuntimeError::restored_start("resume seek failed"),
        );

        send_failed_end(
            &playback,
            guild_id,
            first.session_id,
            first.playback_id,
            Duration::from_secs(40),
        )
        .await;
        runtime.wait_for_play_count(2).await;
        let loop_replay = runtime.played()[1].clone();
        send_failed_end(
            &playback,
            guild_id,
            loop_replay.session_id,
            loop_replay.playback_id,
            Duration::from_secs(40),
        )
        .await;
        runtime.wait_for_play_count(3).await;

        let notice = notices.try_recv().expect("one notice should be emitted");
        assert_eq!(notice.guild_id, guild_id);
        assert_eq!(notice.title.as_ref(), request.metadata.title.as_ref());
        assert!(notice.next_track_follows);
        assert!(notice.looping);
        assert!(matches!(
            notices.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn resume_keeps_one_history_play_open_until_the_replacement_ends() {
        let directory = tempfile::tempdir().unwrap();
        let history = Arc::new(SessionHistory::open(
            SessionHistoryConfig::new(
                "http://127.0.0.1:1",
                "history-test-token-0123456789abcdef",
                "http://127.0.0.1:1",
            )
            .unwrap(),
            directory.path().join("session-history.json"),
        ));
        let guild_id = GuildKey::new(300);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let source_url = "https://www.youtube.com/watch?v=resume-history";
        media.resolve_with(
            source_url,
            Ok(youtube_track_request(source_url, "resume-history")),
        );
        let playback =
            PlaybackCoordinator::new(media, runtime.clone()).with_session_history(history.clone());
        let request = playback
            .enqueue_impl(guild_id, source_url)
            .await
            .unwrap()
            .request;
        let first = runtime.played()[0].clone();
        send_failed_end(
            &playback,
            guild_id,
            first.session_id,
            first.playback_id,
            Duration::from_secs(55),
        )
        .await;
        assert_eq!(
            history
                .active_panel_summary(guild_id.get())
                .unwrap()
                .play_count,
            1
        );
        let resumed = runtime.played()[1].clone();
        tokio::time::sleep(Duration::from_millis(2)).await;
        playback
            .handle_track_end(
                guild_id,
                resumed.session_id,
                resumed.playback_id,
                TrackEndReason::Completed,
                Some(request.metadata.duration.unwrap()),
                TrackEndSourceOutcome::Complete,
            )
            .await;
        let summary = history.active_panel_summary(guild_id.get()).unwrap();
        assert_eq!(summary.play_count, 1);
        assert!(summary.total_played_ms > 0);
        history.flush().await.unwrap();
    }

    #[tokio::test]
    async fn abnormal_end_discards_prepared_automix_instead_of_promoting_it() {
        let guild_id = GuildKey::new(301);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let source_url = "https://www.youtube.com/watch?v=resume-automix";
        let current_request = youtube_track_request(source_url, "resume-automix");
        media.resolve_with(source_url, Ok(current_request));
        media.resolve_with(
            "automix-next",
            Ok(track_request_with_duration(
                "automix-next",
                Some(Duration::from_secs(300)),
            )),
        );
        let playback = PlaybackCoordinator::new_with_automix(
            media,
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        let request = playback
            .enqueue_impl(guild_id, source_url)
            .await
            .unwrap()
            .request;
        playback
            .enqueue_impl(guild_id, "automix-next")
            .await
            .unwrap();
        let first = runtime.played()[0].clone();
        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        runtime.wait_for_play_count(2).await;
        let prepared = runtime.played()[1].clone();
        assert!(
            playback
                .get_session(guild_id)
                .unwrap()
                .playback
                .lock()
                .prepared_transition
                .is_some()
        );

        send_failed_end(
            &playback,
            guild_id,
            first.session_id,
            first.playback_id,
            Duration::from_secs(90),
        )
        .await;

        let played = runtime.played();
        assert_eq!(played.len(), 3);
        assert_eq!(played[2].key, "resume-automix");
        assert_eq!(
            runtime.start_options()[2].1.source_start,
            Duration::from_secs(90)
        );
        assert!(runtime.stopped().contains(&prepared.playback_id));
        let session = playback.get_session(guild_id).unwrap();
        let state = session.playback.lock();
        assert_eq!(
            state.logical.current().unwrap().request_id,
            request.request_id
        );
        assert_eq!(
            state
                .logical
                .peek_next_track()
                .unwrap()
                .canonical_key
                .as_ref(),
            "automix-next"
        );
        assert!(state.prepared_transition.is_none());
        assert!(state.automix_enabled);
    }

    #[tokio::test]
    async fn retiring_deck_end_does_not_resume_or_notify_for_the_current_track() {
        let guild_id = GuildKey::new(302);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        media.resolve_with(
            "retiring",
            Ok(track_request_with_duration(
                "retiring",
                Some(Duration::from_secs(300)),
            )),
        );
        media.resolve_with(
            "current",
            Ok(track_request_with_duration(
                "current",
                Some(Duration::from_secs(300)),
            )),
        );
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        playback.enqueue_impl(guild_id, "retiring").await.unwrap();
        playback.enqueue_impl(guild_id, "current").await.unwrap();
        let first = runtime.played()[0].clone();
        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Completed,
            )
            .await;
        let current = runtime.played()[1].clone();
        {
            let session = playback.get_session(guild_id).unwrap();
            let mut state = session.playback.lock();
            let current_handle = state.active_handle.clone().unwrap();
            state.retiring_handle = Some((first.playback_id, current_handle));
        }
        let mut notices = playback.subscribe_playback_notices();

        playback
            .handle_track_end(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Completed,
                Some(Duration::from_secs(100)),
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::ConnectionReset),
            )
            .await;

        assert_eq!(runtime.played().len(), 2);
        assert_eq!(
            playback
                .get_session(guild_id)
                .unwrap()
                .playback
                .lock()
                .current_playback_id,
            Some(current.playback_id)
        );
        assert!(matches!(
            notices.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn skip_disconnect_and_shutdown_cancel_an_in_flight_resume() {
        let guild_id = GuildKey::new(295);
        let (playback, _, runtime, _, first) = start_seekable_track(guild_id, "resume-skip").await;
        let blocker = runtime.block_play("resume-skip");
        let task_playback = playback.clone();
        let task = tokio::spawn(async move {
            send_failed_end(
                &task_playback,
                guild_id,
                first.session_id,
                first.playback_id,
                Duration::from_secs(42),
            )
            .await;
        });
        yield_until_attempt_count(&runtime, 2).await;
        assert_eq!(playback.skip(guild_id).await, Some(false));
        task.await.unwrap();
        drop(blocker);
        wait_for_current_playback(&playback, guild_id, None).await;
        assert_eq!(runtime.played().len(), 1);

        let guild_id = GuildKey::new(296);
        let (playback, _, runtime, _, first) =
            start_seekable_track(guild_id, "resume-disconnect").await;
        let blocker = runtime.block_play("resume-disconnect");
        let task_playback = playback.clone();
        let task = tokio::spawn(async move {
            send_failed_end(
                &task_playback,
                guild_id,
                first.session_id,
                first.playback_id,
                Duration::from_secs(42),
            )
            .await;
        });
        yield_until_attempt_count(&runtime, 2).await;
        playback.disconnect_guild(guild_id).await;
        task.await.unwrap();
        drop(blocker);
        assert_eq!(runtime.played().len(), 1);
        assert_eq!(runtime.disconnects(), vec![guild_id]);

        let guild_id = GuildKey::new(297);
        let (playback, _, runtime, _, first) =
            start_seekable_track(guild_id, "resume-shutdown").await;
        runtime.set_position(first.playback_id, Duration::from_secs(42));
        let blocker = runtime.block_play("resume-shutdown");
        let task_playback = playback.clone();
        let task = tokio::spawn(async move {
            send_failed_end(
                &task_playback,
                guild_id,
                first.session_id,
                first.playback_id,
                Duration::from_secs(42),
            )
            .await;
        });
        yield_until_attempt_count(&runtime, 2).await;
        runtime.clear_position(first.playback_id);
        let live_snapshot = playback
            .now_playing_snapshot(guild_id)
            .await
            .expect("interrupted request stays current during resume");
        assert_eq!(live_snapshot.position, Some(Duration::from_secs(42)));
        let restart_snapshot = playback.restart_snapshot(guild_id).await.unwrap();
        assert_eq!(restart_snapshot.position, Duration::from_secs(42));
        playback.shutdown();
        task.await.unwrap();
        drop(blocker);
        assert_eq!(runtime.played().len(), 1);
    }

    #[test]
    fn available_at_wait_is_absent_past_future_and_capped() {
        assert_eq!(available_at_wait_duration(100, None), Duration::ZERO);
        assert_eq!(available_at_wait_duration(100, Some(99)), Duration::ZERO);
        assert_eq!(
            available_at_wait_duration(100, Some(104)),
            Duration::from_secs(4)
        );
        assert_eq!(
            available_at_wait_duration(100, Some(200)),
            Duration::from_secs(15)
        );
    }

    #[tokio::test]
    async fn available_at_wait_can_be_cancelled_by_skip_or_shutdown() {
        let request = track_request("available-later");
        let request = TrackRequest {
            prepared: request.prepared.with_available_at_unix(Some(u64::MAX)),
            ..request
        };
        let cancel = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let skip_wait = tokio::spawn({
            let request = request.clone();
            let cancel = cancel.clone();
            let shutdown = shutdown.clone();
            async move { wait_for_available_at(&request, &cancel, &shutdown).await }
        });
        cancel.cancel();
        assert_eq!(skip_wait.await.unwrap(), Err(SourceWaitCancelled::Skip));

        let cancel = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let shutdown_wait = tokio::spawn({
            let request = request.clone();
            let cancel = cancel.clone();
            let shutdown = shutdown.clone();
            async move { wait_for_available_at(&request, &cancel, &shutdown).await }
        });
        shutdown.cancel();
        assert_eq!(
            shutdown_wait.await.unwrap(),
            Err(SourceWaitCancelled::Shutdown)
        );
    }

    #[test]
    fn expected_end_is_stable_across_position_jitter() {
        let playback_id = PlaybackId::new(77);
        let mut stable_end = None;
        let first = expected_end_for_snapshot(
            &mut stable_end,
            None,
            playback_id,
            1_800_000_000,
            Some(Duration::from_secs(300)),
            Some(Duration::from_secs(41)),
            None,
        );
        let jittered = expected_end_for_snapshot(
            &mut stable_end,
            None,
            playback_id,
            1_800_000_003,
            Some(Duration::from_secs(300)),
            Some(Duration::from_secs(45)),
            None,
        );

        assert_eq!(first, Some(1_800_000_259));
        assert_eq!(jittered, first);
    }

    #[test]
    fn expected_end_waits_for_a_position_and_uses_a_restored_position() {
        let playback_id = PlaybackId::new(76);
        let mut stable_end = None;
        assert_eq!(
            expected_end_for_snapshot(
                &mut stable_end,
                None,
                playback_id,
                1_800_000_000,
                Some(Duration::from_secs(300)),
                None,
                None,
            ),
            None
        );
        assert_eq!(stable_end, None);

        assert_eq!(
            expected_end_for_snapshot(
                &mut stable_end,
                None,
                playback_id,
                1_800_000_000,
                Some(Duration::from_secs(300)),
                Some(Duration::from_secs(120)),
                None,
            ),
            Some(1_800_000_180)
        );
        assert_eq!(stable_end, Some((playback_id, 1_800_000_180)));
    }

    #[test]
    fn expected_end_keeps_two_second_jitter_and_replaces_larger_drift() {
        let playback_id = PlaybackId::new(75);
        let mut stable_end = None;
        let first = expected_end_for_snapshot(
            &mut stable_end,
            None,
            playback_id,
            1_800_000_000,
            Some(Duration::from_secs(300)),
            Some(Duration::from_secs(60)),
            None,
        );
        let jittered = expected_end_for_snapshot(
            &mut stable_end,
            None,
            playback_id,
            1_800_000_003,
            Some(Duration::from_secs(300)),
            Some(Duration::from_secs(61)),
            None,
        );
        let drifted = expected_end_for_snapshot(
            &mut stable_end,
            None,
            playback_id,
            1_800_000_010,
            Some(Duration::from_secs(300)),
            Some(Duration::from_secs(61)),
            None,
        );

        assert_eq!(first, Some(1_800_000_240));
        assert_eq!(jittered, first);
        assert_eq!(drifted, Some(1_800_000_249));
    }

    #[test]
    fn expected_end_uses_tempo_adjusted_wall_clock_and_stays_stable() {
        let playback_id = PlaybackId::new(74);
        let tempo = Some((
            Duration::from_secs(40),
            TempoEnvelope::new(0.5, 0.5, Duration::from_secs(1_000), Duration::ZERO),
        ));
        let mut stable_end = None;
        let first = expected_end_for_snapshot(
            &mut stable_end,
            None,
            playback_id,
            1_800_000_000,
            Some(Duration::from_secs(300)),
            Some(Duration::from_secs(50)),
            tempo,
        );
        let later = expected_end_for_snapshot(
            &mut stable_end,
            None,
            playback_id,
            1_800_000_010,
            Some(Duration::from_secs(300)),
            Some(Duration::from_secs(55)),
            tempo,
        );

        assert_eq!(first, Some(1_800_000_500));
        assert_eq!(later, first);
    }

    #[test]
    fn expected_end_without_tempo_uses_source_time_unchanged() {
        let playback_id = PlaybackId::new(73);
        let mut stable_end = None;

        let end = expected_end_for_snapshot(
            &mut stable_end,
            None,
            playback_id,
            1_800_000_000,
            Some(Duration::from_secs(300)),
            Some(Duration::from_secs(50)),
            None,
        );

        assert_eq!(end, Some(1_800_000_250));
    }

    #[test]
    fn committed_transition_shortens_a_tempo_adjusted_end_once() {
        let playback_id = PlaybackId::new(72);
        let tempo = Some((
            Duration::from_secs(40),
            TempoEnvelope::new(0.5, 0.5, Duration::from_secs(1_000), Duration::ZERO),
        ));
        let mut stable_end = None;
        let natural_end = expected_end_for_snapshot(
            &mut stable_end,
            None,
            playback_id,
            1_800_000_000,
            Some(Duration::from_secs(300)),
            Some(Duration::from_secs(50)),
            tempo,
        )
        .expect("tempo-adjusted natural end");
        let transition_end = expected_end_after_transition(
            natural_end,
            Duration::from_secs(300),
            Duration::from_secs(250),
            Duration::from_secs(20),
            tempo,
        )
        .expect("transition ends before the natural end");
        let mut committed_override = None;

        assert_eq!(natural_end, 1_800_000_500);
        assert_eq!(transition_end, 1_800_000_420);
        assert!(commit_earlier_expected_end(
            &mut committed_override,
            playback_id,
            natural_end,
            Some(natural_end),
            transition_end,
        ));
        assert_eq!(
            expected_end_for_snapshot(
                &mut stable_end,
                committed_override,
                playback_id,
                1_800_000_010,
                Some(Duration::from_secs(300)),
                Some(Duration::from_secs(55)),
                tempo,
            ),
            Some(transition_end)
        );
    }

    #[test]
    fn committed_automix_end_shortening_changes_once() {
        let playback_id = PlaybackId::new(78);
        let mut committed = None;

        assert!(commit_earlier_expected_end(
            &mut committed,
            playback_id,
            1_800_000_300,
            None,
            1_800_000_250,
        ));
        assert!(!commit_earlier_expected_end(
            &mut committed,
            playback_id,
            1_800_000_300,
            None,
            1_800_000_250,
        ));
        assert!(!commit_earlier_expected_end(
            &mut committed,
            playback_id,
            1_800_000_300,
            Some(1_800_000_240),
            1_800_000_245,
        ));
        assert_eq!(committed, Some((playback_id, 1_800_000_250)));
    }

    #[test]
    fn transition_end_estimate_uses_committed_timing_without_position_reads() {
        assert_eq!(
            expected_end_after_transition(
                1_800_000_300,
                Duration::from_secs(300),
                Duration::from_secs(260),
                Duration::from_secs(20),
                None,
            ),
            Some(1_800_000_280)
        );
        assert_eq!(
            expected_end_after_transition(
                1_800_000_300,
                Duration::from_secs(300),
                Duration::from_secs(260),
                Duration::from_secs(40),
                None,
            ),
            None
        );
    }

    type TestPlayback = PlaybackCoordinator<MockMedia, MockRuntime>;
    type TestPlaybackError = PlaybackError<TestMediaError, TestRuntimeError>;
    type EnqueueJoinHandle = JoinHandle<Result<EnqueueOutcome, TestPlaybackError>>;

    #[test]
    fn equal_power_fade_preserves_power_and_endpoints() {
        assert_eq!(
            automix_mix_gains(TransitionKind::Crossfade, 0.0),
            (1.0, 0.0)
        );
        let (outgoing, incoming) = automix_mix_gains(TransitionKind::Crossfade, 0.5);
        assert!((outgoing * outgoing + incoming * incoming - 1.0).abs() < 0.0001);
        let (outgoing, incoming) = automix_mix_gains(TransitionKind::Crossfade, 1.0);
        assert!(outgoing.abs() < 0.0001);
        assert_eq!(incoming, 1.0);
    }

    #[test]
    fn critical_overflow_is_bounded_and_coalesces_duplicate_lifecycle_events() {
        let mut overflow = VecDeque::new();
        let event = PlaybackRuntimeEvent::TrackEnded {
            guild_id: GuildKey::new(1),
            session_id: 2,
            playback_id: PlaybackId::new(3),
            reason: TrackEndReason::Completed,
            position: None,
            source_outcome: TrackEndSourceOutcome::Unknown,
        };
        assert!(queue_critical_overflow(&mut overflow, event.clone()));
        assert!(queue_critical_overflow(&mut overflow, event));
        assert_eq!(overflow.len(), 1);

        for index in 0..MAX_CRITICAL_EVENT_OVERFLOW.saturating_sub(1) {
            assert!(queue_critical_overflow(
                &mut overflow,
                PlaybackRuntimeEvent::VoiceDisconnected {
                    guild_id: GuildKey::new(index as u64 + 10),
                    reason: "test".into(),
                },
            ));
        }
        assert_eq!(overflow.len(), MAX_CRITICAL_EVENT_OVERFLOW);
        assert!(!queue_critical_overflow(
            &mut overflow,
            PlaybackRuntimeEvent::VoiceDisconnected {
                guild_id: GuildKey::new(99_999),
                reason: "bounded".into(),
            },
        ));
    }

    #[test]
    fn beatmatched_fade_brings_incoming_forward_without_changing_endpoints() {
        assert_eq!(
            automix_mix_gains(TransitionKind::BeatMatched, 0.0),
            (1.0, 0.0)
        );
        let (_, crossfade_incoming) = automix_mix_gains(TransitionKind::Crossfade, 0.5);
        let (_, beatmatched_incoming) = automix_mix_gains(TransitionKind::BeatMatched, 0.5);
        assert!(beatmatched_incoming > crossfade_incoming);
        let (outgoing, incoming) = automix_mix_gains(TransitionKind::BeatMatched, 1.0);
        assert!(outgoing.abs() < 0.0001);
        assert_eq!(incoming, 1.0);
    }

    #[test]
    fn transition_prefetch_is_always_armed_before_transition() {
        let config = automix_config(Duration::from_secs(8));
        for duration in [
            Duration::from_secs(1),
            Duration::from_secs(30),
            Duration::from_secs(180),
        ] {
            let options = track_start_options(&config, Some(duration), 1.0);
            assert!(options.prefetch_after < options.transition_after);
        }
        let long = track_start_options(&config, Some(Duration::from_secs(180)), 1.0);
        assert_eq!(long.prefetch_after, Some(Duration::from_secs(97)));
        assert_eq!(long.transition_after, Some(Duration::from_secs(112)));
        assert!(long.equalizer_enabled);
        assert!(long.equalizer_transition.is_none());
    }

    #[test]
    fn attachment_duration_does_not_enable_automix_scheduling() {
        let config = automix_config(Duration::from_secs(8));
        let duration = Duration::from_secs(180);
        let mut attachment = track_request_with_duration("attachment", Some(duration));
        attachment.provider_id = Arc::from("discord");

        assert_eq!(attachment.metadata.duration, Some(duration));
        assert!(attachment.automix_duration().is_none());
        assert_eq!(
            track_start_options(&config, attachment.automix_duration(), 1.0).transition_after,
            None
        );
        assert!(
            track_start_options(&config, Some(duration), 1.0)
                .transition_after
                .is_some()
        );
    }

    #[test]
    fn native_fallback_replacement_keeps_incoming_event_clock() {
        let config = automix_config(Duration::from_secs(8));
        let incoming_duration = Duration::from_secs(330);
        let outgoing_start = Duration::from_secs(180);
        let incoming_source_start = Duration::from_secs(37);

        // This is the replacement path used after an unstarted arm failure:
        // construct the incoming deck's own metadata clock, apply only its
        // source cue, then compensate that cue once.  The outgoing handoff
        // position must never become an event time on this new deck.
        let mut options = track_start_options(&config, Some(incoming_duration), 0.0);
        let metadata_prefetch = options.prefetch_after.expect("prefetch metadata");
        let metadata_transition = options.transition_after.expect("transition metadata");
        options.source_start = incoming_source_start;
        compensate_trimmed_source_events(&mut options);

        assert_eq!(
            options.prefetch_after,
            Some(metadata_prefetch.saturating_sub(incoming_source_start))
        );
        assert_eq!(
            options.transition_after,
            Some(metadata_transition.saturating_sub(incoming_source_start))
        );
        assert_ne!(options.transition_after, Some(outgoing_start));
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct TestMediaError(Arc<str>);

    impl TestMediaError {
        fn new(message: impl Into<Arc<str>>) -> Self {
            Self(message.into())
        }
    }

    impl fmt::Display for TestMediaError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "{}", self.0)
        }
    }

    impl std::error::Error for TestMediaError {}

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct TestRuntimeError(Arc<str>, bool, bool);

    impl TestRuntimeError {
        fn new(message: impl Into<Arc<str>>) -> Self {
            Self(message.into(), false, false)
        }

        fn retryable(message: impl Into<Arc<str>>) -> Self {
            Self(message.into(), true, false)
        }

        fn restored_start(message: impl Into<Arc<str>>) -> Self {
            Self(message.into(), false, true)
        }
    }

    impl fmt::Display for TestRuntimeError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "{}", self.0)
        }
    }

    impl std::error::Error for TestRuntimeError {}

    enum ResolveScript {
        Immediate(Box<Result<TrackRequest, TestMediaError>>),
        Deferred(Box<oneshot::Receiver<Result<TrackRequest, TestMediaError>>>),
    }

    #[derive(Clone, Default)]
    struct MockMedia {
        state: Arc<MockMediaState>,
    }

    #[derive(Default)]
    struct MockMediaState {
        scripts: Mutex<HashMap<String, ResolveScript>>,
        prepare_scripts:
            Mutex<HashMap<String, oneshot::Receiver<Result<TrackRequest, TestMediaError>>>>,
        fresh_results: Mutex<HashMap<String, VecDeque<Result<TrackRequest, TestMediaError>>>>,
        prepared_keys: Mutex<Vec<String>>,
        resolve_calls: AtomicUsize,
        prepare_calls: AtomicUsize,
        fresh_calls: AtomicUsize,
        resolve_notify: Notify,
        prepare_notify: Notify,
    }

    impl MockMedia {
        fn resolve_with(&self, source_url: &str, result: Result<TrackRequest, TestMediaError>) {
            let previous = self.state.scripts.lock().insert(
                source_url.to_owned(),
                ResolveScript::Immediate(Box::new(result)),
            );
            assert!(previous.is_none());
        }

        fn block_resolve(
            &self,
            source_url: &str,
        ) -> oneshot::Sender<Result<TrackRequest, TestMediaError>> {
            let (sender, receiver) = oneshot::channel();
            let previous = self.state.scripts.lock().insert(
                source_url.to_owned(),
                ResolveScript::Deferred(Box::new(receiver)),
            );
            assert!(previous.is_none());
            sender
        }

        fn block_prepare(
            &self,
            canonical_key: &str,
        ) -> oneshot::Sender<Result<TrackRequest, TestMediaError>> {
            let (sender, receiver) = oneshot::channel();
            let previous = self
                .state
                .prepare_scripts
                .lock()
                .insert(canonical_key.to_owned(), receiver);
            assert!(previous.is_none());
            sender
        }

        fn fresh_with(&self, canonical_key: &str, result: Result<TrackRequest, TestMediaError>) {
            self.state
                .fresh_results
                .lock()
                .entry(canonical_key.to_owned())
                .or_default()
                .push_back(result);
        }

        async fn wait_for_resolve_count(&self, expected: usize) {
            timeout(Duration::from_secs(3), async {
                while self.state.resolve_calls.load(Ordering::SeqCst) < expected {
                    self.state.resolve_notify.notified().await;
                }
            })
            .await
            .expect("resolve count wait timed out");
        }

        async fn wait_for_prepare_count(&self, expected: usize) {
            timeout(Duration::from_secs(3), async {
                while self.state.prepare_calls.load(Ordering::SeqCst) < expected {
                    self.state.prepare_notify.notified().await;
                }
            })
            .await
            .expect("prepare count wait timed out");
        }

        fn resolve_count(&self) -> usize {
            self.state.resolve_calls.load(Ordering::SeqCst)
        }

        fn prepared_keys(&self) -> Vec<String> {
            self.state.prepared_keys.lock().clone()
        }

        fn fresh_call_count(&self) -> usize {
            self.state.fresh_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl MediaBackend for MockMedia {
        type Error = TestMediaError;

        async fn resolve(&self, source_url: &str) -> Result<TrackRequest, Self::Error> {
            let script = self.state.scripts.lock().remove(source_url);
            self.state.resolve_calls.fetch_add(1, Ordering::SeqCst);
            self.state.resolve_notify.notify_waiters();

            match script {
                Some(ResolveScript::Immediate(result)) => *result,
                Some(ResolveScript::Deferred(receiver)) => (*receiver)
                    .await
                    .unwrap_or_else(|_| Err(TestMediaError::new("resolve sender dropped"))),
                None => Ok(track_request(source_url)),
            }
        }

        async fn prepare_playback(
            &self,
            request: &TrackRequest,
        ) -> Result<TrackRequest, Self::Error> {
            self.state
                .prepared_keys
                .lock()
                .push(request.canonical_key.to_string());
            self.state.prepare_calls.fetch_add(1, Ordering::SeqCst);
            self.state.prepare_notify.notify_waiters();

            let receiver = self
                .state
                .prepare_scripts
                .lock()
                .remove(request.canonical_key.as_ref());

            match receiver {
                Some(receiver) => receiver
                    .await
                    .unwrap_or_else(|_| Err(TestMediaError::new("prepare sender dropped"))),
                None => Ok(request.clone()),
            }
        }

        async fn prepare_playback_fresh(
            &self,
            request: &TrackRequest,
        ) -> Result<TrackRequest, Self::Error> {
            self.state.fresh_calls.fetch_add(1, Ordering::SeqCst);
            self.state
                .fresh_results
                .lock()
                .get_mut(request.canonical_key.as_ref())
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| Ok(request.clone()))
        }
    }

    #[derive(Clone, Default)]
    struct MockRuntime {
        state: Arc<MockRuntimeState>,
    }

    #[derive(Default)]
    struct MockRuntimeState {
        played: Mutex<Vec<PlayedTrack>>,
        attempts: Mutex<Vec<AttemptedTrack>>,
        attempted_sources: Mutex<Vec<String>>,
        play_failures: Mutex<HashMap<String, VecDeque<TestRuntimeError>>>,
        play_blockers: Mutex<HashMap<String, oneshot::Receiver<()>>>,
        play_failure_count: AtomicUsize,
        analyses: Mutex<HashMap<String, TrackAnalysis>>,
        cached_analyses: Mutex<HashMap<String, TrackAnalysis>>,
        analysis_blockers: Mutex<HashMap<String, oneshot::Receiver<()>>>,
        analysis_calls: Mutex<Vec<String>>,
        start_options: Mutex<Vec<(String, TrackStartOptions)>>,
        stopped: Mutex<Vec<PlaybackId>>,
        paused: Mutex<Vec<PlaybackId>>,
        resumed: Mutex<Vec<PlaybackId>>,
        seeks: Mutex<Vec<(PlaybackId, Duration)>>,
        positions: Mutex<HashMap<PlaybackId, Duration>>,
        equalizer_schedules: Mutex<Vec<(PlaybackId, EqTransition)>>,
        equalizer_cancellations: Mutex<Vec<(PlaybackId, u64)>>,
        volumes: Mutex<Vec<(PlaybackId, f32)>>,
        arm_result: Mutex<Option<TransitionArmResult>>,
        disconnects: Mutex<Vec<GuildKey>>,
        play_notify: Notify,
        attempt_notify: Notify,
        failure_notify: Notify,
        analysis_notify: Notify,
    }

    #[derive(Clone)]
    struct PlayedTrack {
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        key: String,
        events: RuntimeEventSink,
    }

    #[derive(Clone)]
    struct AttemptedTrack {
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        key: String,
        events: RuntimeEventSink,
    }

    impl MockRuntime {
        fn block_play(&self, key: &str) -> oneshot::Sender<()> {
            let (sender, receiver) = oneshot::channel();
            let previous = self
                .state
                .play_blockers
                .lock()
                .insert(key.to_owned(), receiver);
            assert!(previous.is_none());
            sender
        }

        fn fail_play_for(&self, key: &str, error: TestRuntimeError) {
            self.state
                .play_failures
                .lock()
                .entry(key.to_owned())
                .or_default()
                .push_back(error);
        }

        fn analyze_with(&self, key: &str, analysis: TrackAnalysis) {
            self.state.analyses.lock().insert(key.to_owned(), analysis);
        }

        fn cache_analysis_with(&self, key: &str, analysis: TrackAnalysis) {
            self.state
                .cached_analyses
                .lock()
                .insert(key.to_owned(), analysis);
        }

        fn block_analysis(&self, key: &str) -> oneshot::Sender<()> {
            let (sender, receiver) = oneshot::channel();
            self.state
                .analysis_blockers
                .lock()
                .insert(key.to_owned(), receiver);
            sender
        }

        async fn wait_for_analysis_count(&self, expected: usize) {
            timeout(Duration::from_secs(3), async {
                while self.state.analysis_calls.lock().len() < expected {
                    self.state.analysis_notify.notified().await;
                }
            })
            .await
            .expect("analysis count wait timed out");
        }

        fn analysis_calls(&self) -> Vec<String> {
            self.state.analysis_calls.lock().clone()
        }

        fn start_options(&self) -> Vec<(String, TrackStartOptions)> {
            self.state.start_options.lock().clone()
        }

        async fn wait_for_play_count(&self, expected: usize) {
            timeout(Duration::from_secs(3), async {
                while self.state.played.lock().len() < expected {
                    self.state.play_notify.notified().await;
                }
            })
            .await
            .expect("play count wait timed out");
        }

        fn attempted_sources(&self) -> Vec<String> {
            self.state.attempted_sources.lock().clone()
        }

        fn attempts(&self) -> Vec<AttemptedTrack> {
            self.state.attempts.lock().clone()
        }

        async fn wait_for_attempt_count(&self, expected: usize) {
            timeout(Duration::from_secs(3), async {
                while self.state.attempts.lock().len() < expected {
                    self.state.attempt_notify.notified().await;
                }
            })
            .await
            .expect("attempt count wait timed out");
        }

        async fn wait_for_play_failure_count(&self, expected: usize) {
            timeout(Duration::from_secs(3), async {
                while self.state.play_failure_count.load(Ordering::SeqCst) < expected {
                    self.state.failure_notify.notified().await;
                }
            })
            .await
            .expect("play failure wait timed out");
        }

        fn played(&self) -> Vec<PlayedTrack> {
            self.state.played.lock().clone()
        }

        fn play_failure_count(&self) -> usize {
            self.state.play_failure_count.load(Ordering::SeqCst)
        }

        fn stopped(&self) -> Vec<PlaybackId> {
            self.state.stopped.lock().clone()
        }

        fn volumes(&self) -> Vec<(PlaybackId, f32)> {
            self.state.volumes.lock().clone()
        }

        fn paused(&self) -> Vec<PlaybackId> {
            self.state.paused.lock().clone()
        }

        fn resumed(&self) -> Vec<PlaybackId> {
            self.state.resumed.lock().clone()
        }

        fn seeks(&self) -> Vec<(PlaybackId, Duration)> {
            self.state.seeks.lock().clone()
        }

        fn set_position(&self, playback_id: PlaybackId, position: Duration) {
            self.state.positions.lock().insert(playback_id, position);
        }

        fn clear_position(&self, playback_id: PlaybackId) {
            self.state.positions.lock().remove(&playback_id);
        }

        fn arm_with(&self, result: TransitionArmResult) {
            *self.state.arm_result.lock() = Some(result);
        }

        fn equalizer_schedules(&self) -> Vec<(PlaybackId, EqTransition)> {
            self.state.equalizer_schedules.lock().clone()
        }

        fn equalizer_cancellations(&self) -> Vec<(PlaybackId, u64)> {
            self.state.equalizer_cancellations.lock().clone()
        }

        fn disconnects(&self) -> Vec<GuildKey> {
            self.state.disconnects.lock().clone()
        }
    }

    struct MockTrackHandle {
        playback_id: PlaybackId,
        state: Arc<MockRuntimeState>,
    }

    #[async_trait]
    impl RuntimeTrackHandle for MockTrackHandle {
        fn stop(&self) {
            self.state.stopped.lock().push(self.playback_id);
        }

        fn set_volume(&self, volume: f32) {
            self.state.volumes.lock().push((self.playback_id, volume));
        }

        fn frame_scheduled_transition_support(&self) -> FrameScheduledTransitionSupport {
            FrameScheduledTransitionSupport::TrackPositionDelayedEvent
        }

        fn pause(&self) {
            self.state.paused.lock().push(self.playback_id);
        }

        fn resume(&self) {
            self.state.resumed.lock().push(self.playback_id);
        }

        async fn position(&self) -> Option<Duration> {
            self.state.positions.lock().get(&self.playback_id).copied()
        }

        async fn seek(&self, position: Duration) -> bool {
            self.state.seeks.lock().push((self.playback_id, position));
            false
        }

        fn schedule_equalizer_transition(&self, transition: EqTransition) -> bool {
            self.state
                .equalizer_schedules
                .lock()
                .push((self.playback_id, transition));
            true
        }

        fn cancel_equalizer_transition(&self, id: u64) {
            self.state
                .equalizer_cancellations
                .lock()
                .push((self.playback_id, id));
        }
    }

    #[async_trait]
    impl VoiceRuntime for MockRuntime {
        type Error = TestRuntimeError;

        async fn play_track(
            &self,
            guild_id: GuildKey,
            session_id: u64,
            playback_id: PlaybackId,
            request: &TrackRequest,
            events: RuntimeEventSink,
        ) -> Result<Arc<dyn RuntimeTrackHandle>, Self::Error> {
            let prepared_url = match &request.prepared {
                PreparedSource::Http { stream_url, .. } => stream_url.to_string(),
                PreparedSource::Hls { playlist_url, .. } => playlist_url.to_string(),
            };
            self.state.attempted_sources.lock().push(prepared_url);
            self.state.attempts.lock().push(AttemptedTrack {
                guild_id,
                session_id,
                playback_id,
                key: request.canonical_key.to_string(),
                events: events.clone(),
            });
            self.state.attempt_notify.notify_waiters();
            let blocker = self
                .state
                .play_blockers
                .lock()
                .remove(request.canonical_key.as_ref());
            if let Some(blocker) = blocker {
                let _ = blocker.await;
            }
            let error = self
                .state
                .play_failures
                .lock()
                .get_mut(request.canonical_key.as_ref())
                .and_then(VecDeque::pop_front);
            if let Some(error) = error {
                self.state.play_failure_count.fetch_add(1, Ordering::SeqCst);
                self.state.failure_notify.notify_waiters();
                return Err(error);
            }

            let handle = Arc::new(MockTrackHandle {
                playback_id,
                state: self.state.clone(),
            });
            self.state.played.lock().push(PlayedTrack {
                guild_id,
                session_id,
                playback_id,
                key: request.canonical_key.to_string(),
                events,
            });
            self.state.play_notify.notify_waiters();
            Ok(handle)
        }

        fn is_retryable_playback_error(&self, error: &Self::Error) -> bool {
            error.1
        }

        fn is_restored_source_start_error(&self, error: &Self::Error) -> bool {
            error.2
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
            self.state
                .start_options
                .lock()
                .push((request.canonical_key.to_string(), options));
            let handle = self
                .play_track(guild_id, session_id, playback_id, request, events)
                .await?;
            if options.seek_container_before_playback {
                self.state
                    .positions
                    .lock()
                    .insert(playback_id, options.source_start);
            }
            handle.set_volume(options.initial_gain);
            Ok(handle)
        }

        async fn disconnect_guild(&self, guild_id: GuildKey) -> Result<(), Self::Error> {
            self.state.disconnects.lock().push(guild_id);
            Ok(())
        }

        async fn arm_transition(
            &self,
            _guild_id: GuildKey,
            _session_id: u64,
            _outgoing_playback_id: PlaybackId,
            _incoming_playback_id: PlaybackId,
            _target_position: Duration,
            _generation: u64,
            _events: RuntimeEventSink,
        ) -> TransitionArmResult {
            self.state
                .arm_result
                .lock()
                .take()
                .unwrap_or(TransitionArmResult::Unsupported)
        }

        async fn analyze_track(&self, request: &TrackRequest) -> Option<TrackAnalysis> {
            self.state
                .analysis_calls
                .lock()
                .push(request.canonical_key.to_string());
            self.state.analysis_notify.notify_waiters();
            let blocker = self
                .state
                .analysis_blockers
                .lock()
                .remove(request.canonical_key.as_ref());
            if let Some(blocker) = blocker {
                let _ = blocker.await;
            }
            self.state
                .analyses
                .lock()
                .get(request.canonical_key.as_ref())
                .cloned()
        }

        fn cached_track_analysis(&self, request: &TrackRequest) -> Option<TrackAnalysis> {
            self.state
                .cached_analyses
                .lock()
                .get(request.canonical_key.as_ref())
                .cloned()
        }
    }

    fn track_request(key: &str) -> TrackRequest {
        track_request_with_duration(key, None)
    }

    fn track_request_with_fresh_source(request: &TrackRequest, version: usize) -> TrackRequest {
        let mut refreshed = request.clone();
        refreshed.prepared = PreparedSource::http(
            format!(
                "https://stream.example.invalid/{}-fresh-{version}.opus",
                request.canonical_key
            ),
            Vec::new(),
            None,
            None,
        );
        refreshed
    }

    fn seekable_fresh_source(request: &TrackRequest, version: usize) -> TrackRequest {
        let mut refreshed = request.clone();
        refreshed.prepared = PreparedSource::http_with_range_mode(
            format!(
                "https://stream.example.invalid/{}-fresh-{version}.webm",
                request.canonical_key
            ),
            Vec::new(),
            Some(1_000),
            Some(128),
            wotoha_core::PreparedRangeMode::QueryParam,
            None,
        );
        refreshed
    }

    async fn yield_until_attempt_count(runtime: &MockRuntime, expected: usize) {
        for _ in 0..64 {
            if runtime.attempted_sources().len() >= expected {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            runtime.attempted_sources().len() >= expected,
            "runtime did not reach attempt {expected}"
        );
    }

    async fn yield_until_play_failure_count(runtime: &MockRuntime, expected: usize) {
        for _ in 0..64 {
            if runtime.play_failure_count() >= expected {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            runtime.play_failure_count() >= expected,
            "runtime did not reach play failure {expected}"
        );
    }

    async fn yield_until_fresh_count(media: &MockMedia, expected: usize) {
        for _ in 0..64 {
            if media.fresh_call_count() >= expected {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            media.fresh_call_count() >= expected,
            "media did not refresh {expected} times"
        );
    }

    fn track_request_with_duration(key: &str, duration: Option<Duration>) -> TrackRequest {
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
            TrackMetadata::new(key, "tester", track_url, None, duration),
        )
    }

    fn youtube_track_request(source_url: &str, key: &str) -> TrackRequest {
        TrackRequest::new(
            "youtube",
            key,
            source_url,
            source_url,
            source_url,
            PreparedSource::http_with_range_mode(
                format!("https://video.example.invalid/{key}?sig=hidden"),
                Vec::new(),
                Some(1_000),
                Some(128),
                wotoha_core::PreparedRangeMode::QueryParam,
                None,
            ),
            TrackMetadata::new(
                key,
                "youtube",
                source_url,
                None,
                Some(Duration::from_secs(300)),
            ),
        )
    }

    async fn start_seekable_track(
        guild_id: GuildKey,
        key: &str,
    ) -> (
        TestPlayback,
        MockMedia,
        MockRuntime,
        TrackRequest,
        PlayedTrack,
    ) {
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let source_url = format!("https://www.youtube.com/watch?v={key}");
        let request = youtube_track_request(&source_url, key);
        media.resolve_with(&source_url, Ok(request));
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let outcome = playback
            .enqueue_impl(guild_id, &source_url)
            .await
            .expect("seekable track should start");
        runtime.wait_for_play_count(1).await;
        let first = runtime.played().into_iter().next().unwrap();
        (playback, media, runtime, outcome.request, first)
    }

    async fn wait_for_current_playback(
        playback: &TestPlayback,
        guild_id: GuildKey,
        expected: Option<PlaybackId>,
    ) {
        timeout(Duration::from_secs(3), async {
            loop {
                let current = playback
                    .get_session(guild_id)
                    .and_then(|session| session.playback.lock().current_playback_id);
                if current == expected {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("current playback identity did not settle");
    }

    async fn send_failed_end(
        playback: &TestPlayback,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        position: Duration,
    ) {
        playback
            .handle_track_end(
                guild_id,
                session_id,
                playback_id,
                TrackEndReason::Completed,
                Some(position),
                TrackEndSourceOutcome::Failed(std::io::ErrorKind::ConnectionReset),
            )
            .await;
    }

    fn automix_config(crossfade: Duration) -> AutoMixConfig {
        AutoMixConfig {
            enabled: true,
            crossfade,
            max_tempo_adjustment: 0.06,
            min_beat_confidence: 0.7,
        }
    }

    fn loudness_config() -> LoudnessConfig {
        LoudnessConfig {
            enabled: true,
            target_lufs: -16.0,
            max_boost_db: 6.0,
            true_peak_ceiling_dbtp: -2.0,
        }
    }

    fn disabled_automix_config() -> AutoMixConfig {
        AutoMixConfig {
            enabled: false,
            crossfade: Duration::ZERO,
            max_tempo_adjustment: 0.0,
            min_beat_confidence: 1.0,
        }
    }

    fn loudness_analysis(
        duration: Duration,
        integrated_lufs: f32,
        true_peak_dbtp: Option<f32>,
    ) -> TrackAnalysis {
        let mut analysis = TrackAnalysis::unanalyzed(duration);
        analysis.integrated_lufs = Some(integrated_lufs);
        analysis.true_peak_dbtp = true_peak_dbtp;
        analysis
    }

    fn beat_analysis(duration: Duration, bpm: f32) -> TrackAnalysis {
        let bins = (duration.as_secs() as usize).saturating_mul(4);
        TrackAnalysis {
            duration,
            audible_start: Duration::ZERO,
            audible_end: duration,
            intro_end: None,
            intro_confidence: 0.0,
            outro_start: None,
            outro_confidence: 0.0,
            vocal_activity: vec![0; bins],
            vocal_activity_confidences: vec![u8::MAX; bins],
            vocal_activity_rate: 4,
            energy_profile: Vec::new(),
            energy_profile_rate: 0,
            bpm: Some(bpm),
            beat_confidence: 1.0,
            first_beat: Some(Duration::ZERO),
            beat_markers: Vec::new(),
            beat_marker_confidences: Vec::new(),
            first_downbeat: Some(Duration::ZERO),
            downbeat_confidence: 1.0,
            musical_key: None,
            rms_dbfs: None,
            sample_peak_dbfs: None,
            integrated_lufs: None,
            true_peak_dbtp: None,
        }
    }

    fn vocal_gapless_analysis(
        duration: Duration,
        audible_start: Duration,
        audible_end: Duration,
    ) -> TrackAnalysis {
        let mut analysis = beat_analysis(duration, 120.0);
        let bins = (duration.as_secs_f64() * 4.0).ceil() as usize;
        analysis.audible_start = audible_start;
        analysis.audible_end = audible_end;
        analysis.vocal_activity = vec![u8::MAX; bins];
        analysis.vocal_activity_confidences = vec![u8::MAX; bins];
        analysis
    }

    fn spawn_enqueue(
        playback: TestPlayback,
        guild_id: GuildKey,
        source_url: String,
    ) -> EnqueueJoinHandle {
        tokio::spawn(async move { playback.enqueue_impl(guild_id, &source_url).await })
    }

    async fn join_enqueue(handle: EnqueueJoinHandle) -> Result<EnqueueOutcome, TestPlaybackError> {
        timeout(Duration::from_secs(3), handle)
            .await
            .expect("enqueue wait timed out")
            .expect("enqueue task panicked")
    }

    async fn wait_for_pending_outcome(playback: &TestPlayback, guild_id: GuildKey, sequence: u64) {
        timeout(Duration::from_secs(3), async {
            loop {
                if let Some(session) = playback.get_session(guild_id) {
                    let runtime = session.playback.lock();
                    let ready = runtime
                        .pending_enqueues
                        .get(&sequence)
                        .and_then(|pending| pending.outcome.as_ref())
                        .is_some();
                    if ready {
                        return;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending outcome wait timed out");
    }

    fn pending_len(playback: &TestPlayback, guild_id: GuildKey) -> usize {
        playback
            .get_session(guild_id)
            .map(|session| session.playback.lock().pending_enqueues.len())
            .unwrap_or_default()
    }

    async fn wait_for_current_analysis(playback: &TestPlayback, guild_id: GuildKey) {
        timeout(Duration::from_secs(3), async {
            loop {
                let available = playback
                    .get_session(guild_id)
                    .is_some_and(|session| session.playback.lock().current_analysis.is_some());
                if available {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("current analysis wait timed out");
    }

    #[tokio::test]
    async fn loop_replaces_automix_and_automix_replaces_loop() {
        let playback = PlaybackCoordinator::new(MockMedia::default(), MockRuntime::default());
        playback
            .enqueue_impl(GuildKey::new(1), "track")
            .await
            .expect("track should start");

        assert_eq!(playback.toggle_loop(GuildKey::new(1)).await, Some(true));
        assert_eq!(playback.toggle_automix(GuildKey::new(1)).await, Some(true));
        assert!(playback.automix_enabled(GuildKey::new(1)));
        assert_eq!(playback.toggle_loop(GuildKey::new(1)).await, Some(true));
        assert!(!playback.automix_enabled(GuildKey::new(1)));
    }

    #[tokio::test]
    async fn repeated_queue_entries_get_distinct_ids_and_snapshot_keeps_current_id() {
        let guild_id = GuildKey::new(199);
        let media = MockMedia::default();
        let playback = PlaybackCoordinator::new(media.clone(), MockRuntime::default());
        media.resolve_with("same-track", Ok(track_request("same-track")));

        let first = playback.enqueue_impl(guild_id, "same-track").await.unwrap();
        let second = playback.enqueue_impl(guild_id, "same-track").await.unwrap();
        let snapshot = playback
            .now_playing_snapshot(guild_id)
            .await
            .expect("first queue entry remains current");

        assert!(first.now_playing);
        assert!(!second.now_playing);
        assert_ne!(first.request.request_id, second.request.request_id);
        assert_eq!(snapshot.request_id, first.request.request_id);
    }

    #[tokio::test]
    async fn disabled_loudness_preserves_unity_and_does_not_start_analysis() {
        let guild_id = GuildKey::new(200);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        runtime.cache_analysis_with(
            "track",
            loudness_analysis(Duration::from_secs(30), -10.0, None),
        );
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with("track", Ok(track_request("track")));

        playback.enqueue_impl(guild_id, "track").await.unwrap();

        let options = runtime.start_options();
        assert_eq!(options[0].1.initial_gain, 1.0);
        assert!(runtime.analysis_calls().is_empty());
    }

    #[tokio::test]
    async fn unanalysed_playback_does_not_wait_for_loudness_or_automix_analysis() {
        let guild_id = GuildKey::new(201);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        runtime.analyze_with(
            "track",
            loudness_analysis(Duration::from_secs(30), -10.0, None),
        );
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            disabled_automix_config(),
            loudness_config(),
        );
        media.resolve_with("track", Ok(track_request("track")));

        playback.enqueue_impl(guild_id, "track").await.unwrap();

        assert_eq!(runtime.analysis_calls(), Vec::<String>::new());
        assert_eq!(runtime.start_options()[0].1.initial_gain, 1.0);
        assert!(!playback.automix_enabled(guild_id));
    }

    #[tokio::test]
    async fn cached_loudness_is_applied_to_initial_gain_once() {
        let guild_id = GuildKey::new(202);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        runtime.cache_analysis_with(
            "track",
            loudness_analysis(Duration::from_secs(30), -10.0, None),
        );
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            disabled_automix_config(),
            loudness_config(),
        );
        media.resolve_with("track", Ok(track_request("track")));

        playback.enqueue_impl(guild_id, "track").await.unwrap();

        let expected = 10.0_f32.powf(-6.0 / 20.0);
        let options = runtime.start_options();
        assert!((options[0].1.initial_gain - expected).abs() < 0.0001);
        let playback_id = runtime.played()[0].playback_id;
        assert_eq!(
            runtime
                .volumes()
                .into_iter()
                .filter(|(id, _)| *id == playback_id)
                .count(),
            1
        );
        assert!(runtime.analysis_calls().is_empty());
    }

    async fn unanalysed_track_starts_at_requested_gain() {
        let guild_id = GuildKey::new(203);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        runtime.analyze_with(
            "track",
            loudness_analysis(Duration::from_secs(30), -10.0, None),
        );
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            disabled_automix_config(),
            loudness_config(),
        );
        media.resolve_with("track", Ok(track_request("track")));

        playback.enqueue_impl(guild_id, "track").await.unwrap();
        let playback_id = runtime.played()[0].playback_id;
        let gains = runtime
            .volumes()
            .into_iter()
            .filter_map(|(id, gain)| (id == playback_id).then_some(gain))
            .collect::<Vec<_>>();
        assert_eq!(gains, vec![1.0]);
        let state = playback.get_session(guild_id).unwrap();
        let playback = state.playback.lock();
        assert_eq!(playback.current_gain, 1.0);
        assert!(playback.current_analysis.is_none());
        assert!(runtime.analysis_calls().is_empty());
    }

    #[tokio::test]
    async fn missing_true_peak_does_not_block_playback() {
        unanalysed_track_starts_at_requested_gain().await;
    }

    #[tokio::test]
    async fn queued_track_uses_completed_loudness_analysis_at_start() {
        let guild_id = GuildKey::new(210);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        runtime.analyze_with(
            "first",
            loudness_analysis(Duration::from_secs(30), -16.0, None),
        );
        runtime.analyze_with(
            "second",
            loudness_analysis(Duration::from_secs(30), -10.0, None),
        );
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            disabled_automix_config(),
            loudness_config(),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request(key)));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }

        let first = runtime.played()[0].clone();
        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Completed,
            )
            .await;
        runtime.wait_for_play_count(2).await;
        let options = runtime.start_options();
        assert_eq!(options[1].1.initial_gain, 1.0);
        let second = runtime.played()[1].playback_id;
        assert_eq!(
            runtime
                .volumes()
                .into_iter()
                .filter(|(id, _)| *id == second)
                .collect::<Vec<_>>(),
            vec![(second, 1.0)]
        );
    }

    #[tokio::test]
    async fn queued_track_preplay_loudness_is_not_blocked_by_detailed_analysis() {
        let guild_id = GuildKey::new(211);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        runtime.analyze_with(
            "first",
            loudness_analysis(Duration::from_secs(30), -16.0, None),
        );
        runtime.analyze_with(
            "second",
            loudness_analysis(Duration::from_secs(30), -10.0, None),
        );
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            disabled_automix_config(),
            loudness_config(),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request(key)));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }

        let first = runtime.played()[0].clone();
        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Completed,
            )
            .await;
        runtime.wait_for_play_count(2).await;
        let second = runtime.played()[1].playback_id;
        assert_eq!(
            runtime
                .volumes()
                .into_iter()
                .filter(|(id, _)| *id == second)
                .collect::<Vec<_>>(),
            vec![(second, 1.0)]
        );
        assert_eq!(
            playback
                .get_session(guild_id)
                .unwrap()
                .playback
                .lock()
                .current_gain,
            1.0
        );
        assert!(runtime.analysis_calls().is_empty());
    }

    #[tokio::test]
    async fn preplay_loudness_does_not_retarget_during_transition() {
        let guild_id = GuildKey::new(204);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        runtime.analyze_with(
            "track",
            loudness_analysis(Duration::from_secs(30), -10.0, None),
        );
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            disabled_automix_config(),
            loudness_config(),
        );
        media.resolve_with("track", Ok(track_request("track")));

        playback.enqueue_impl(guild_id, "track").await.unwrap();
        let played = runtime.played()[0].clone();
        {
            let session = playback.get_session(guild_id).unwrap();
            session.playback.lock().transition_due = Some(played.playback_id);
        }
        tokio::time::sleep(Duration::from_millis(150)).await;

        let gains = runtime
            .volumes()
            .into_iter()
            .filter(|(id, _)| *id == played.playback_id)
            .collect::<Vec<_>>();
        assert_eq!(gains, vec![(played.playback_id, 1.0)]);
        assert!(runtime.analysis_calls().is_empty());
    }

    #[tokio::test]
    async fn preplay_loudness_remains_fixed_without_prepared_transition() {
        let guild_id = GuildKey::new(207);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let release = runtime.block_analysis("track");
        runtime.analyze_with(
            "track",
            loudness_analysis(Duration::from_secs(30), -10.0, None),
        );
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
            loudness_config(),
        );
        media.resolve_with(
            "track",
            Ok(track_request_with_duration(
                "track",
                Some(Duration::from_secs(30)),
            )),
        );

        playback.enqueue_impl(guild_id, "track").await.unwrap();
        runtime.wait_for_analysis_count(1).await;
        let played = runtime.played()[0].clone();
        playback
            .transition(guild_id, played.session_id, played.playback_id)
            .await;
        assert_eq!(
            playback
                .get_session(guild_id)
                .unwrap()
                .playback
                .lock()
                .transition_due,
            None
        );

        release.send(()).unwrap();
        wait_for_current_analysis(&playback, guild_id).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            playback
                .get_session(guild_id)
                .unwrap()
                .playback
                .lock()
                .current_gain,
            1.0
        );
        assert_eq!(runtime.volumes(), vec![(played.playback_id, 1.0)]);
    }

    #[tokio::test]
    async fn cancelling_prepared_transition_keeps_current_gain_fixed() {
        let guild_id = GuildKey::new(208);
        let duration = Duration::from_secs(30);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let release = runtime.block_analysis("first");
        let mut first_analysis = beat_analysis(duration, 120.0);
        first_analysis.integrated_lufs = Some(-10.0);
        let second_analysis = beat_analysis(duration, 120.0);
        runtime.analyze_with("first", first_analysis);
        runtime.analyze_with("second", second_analysis);
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
            loudness_config(),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        let first = runtime.played()[0].clone();
        release.send(()).unwrap();

        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        {
            let session = playback.get_session(guild_id).unwrap();
            let state = session.playback.lock();
            assert!(state.prepared_transition.is_some());
        }

        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        assert_eq!(
            playback
                .get_session(guild_id)
                .unwrap()
                .playback
                .lock()
                .current_gain,
            1.0
        );
        assert_eq!(
            runtime
                .volumes()
                .into_iter()
                .filter(|(id, _)| *id == first.playback_id)
                .collect::<Vec<_>>(),
            vec![(first.playback_id, 1.0)]
        );
    }

    #[tokio::test]
    async fn preplay_loudness_cannot_change_the_next_track_later() {
        let guild_id = GuildKey::new(205);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        runtime.analyze_with(
            "first",
            loudness_analysis(Duration::from_secs(30), -10.0, None),
        );
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            disabled_automix_config(),
            loudness_config(),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request(key)));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let first = runtime.played()[0].clone();

        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Completed,
            )
            .await;
        runtime.wait_for_play_count(2).await;
        let second = runtime.played()[1].playback_id;
        tokio::time::sleep(Duration::from_millis(150)).await;

        let second_gains = runtime
            .volumes()
            .into_iter()
            .filter_map(|(id, gain)| (id == second).then_some(gain))
            .collect::<Vec<_>>();
        assert_eq!(second_gains, vec![1.0]);
        let session = playback.get_session(guild_id).unwrap();
        assert_eq!(session.playback.lock().current_gain, 1.0);
        assert!(runtime.analysis_calls().is_empty());
    }

    #[tokio::test]
    async fn automix_fade_applies_each_deck_base_gain_exactly_once() {
        for (offset, kind) in [TransitionKind::Crossfade, TransitionKind::BeatMatched]
            .into_iter()
            .enumerate()
        {
            let state = Arc::new(MockRuntimeState::default());
            let outgoing_id = PlaybackId::new(300 + offset as u64 * 2);
            let incoming_id = PlaybackId::new(outgoing_id.get() + 1);
            let outgoing: Arc<dyn RuntimeTrackHandle> = Arc::new(MockTrackHandle {
                playback_id: outgoing_id,
                state: state.clone(),
            });
            let incoming: Arc<dyn RuntimeTrackHandle> = Arc::new(MockTrackHandle {
                playback_id: incoming_id,
                state: state.clone(),
            });
            let guard = AutoMixPeakGuard::new(0.25, 0.5);

            run_automix_fade(
                outgoing,
                incoming,
                Duration::from_millis(100),
                kind,
                0.25,
                0.5,
                guard,
            )
            .await;

            let incoming_gains = state
                .volumes
                .lock()
                .iter()
                .filter_map(|(id, gain)| (*id == incoming_id).then_some(*gain))
                .collect::<Vec<_>>();
            let (_, midpoint_curve) = automix_peak_safe_mix_gains(kind, 0.5, guard);
            assert!((incoming_gains[0] - 0.5 * midpoint_curve).abs() < 0.0001);
            assert!((incoming_gains[1] - 0.5).abs() < 0.0001);
        }
    }

    #[tokio::test]
    async fn metadata_gapless_handoff_applies_incoming_normalization_once() {
        let guild_id = GuildKey::new(206);
        let duration = Duration::from_secs(30);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        runtime.analyze_with("second", loudness_analysis(duration, -10.0, None));
        let playback = PlaybackCoordinator::new_with_automix_and_loudness(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
            loudness_config(),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();

        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        runtime.wait_for_play_count(2).await;
        let second = runtime.played()[1].playback_id;
        let expected = 10.0_f32.powf(-6.0 / 20.0);
        {
            let session = playback.get_session(guild_id).unwrap();
            let state = session.playback.lock();
            let prepared = state.prepared_transition.as_ref().unwrap();
            assert_eq!(prepared.transition_kind, TransitionKind::Gapless);
            assert!((prepared.incoming_gain - expected).abs() < 0.0001);
        }

        runtime.set_position(first.playback_id, duration);
        playback
            .transition(guild_id, first.session_id, first.playback_id)
            .await;

        let gains = runtime
            .volumes()
            .into_iter()
            .filter_map(|(id, gain)| (id == second).then_some(gain))
            .collect::<Vec<_>>();
        assert_eq!(gains.len(), 2);
        assert_eq!(gains[0], 0.0);
        assert!((gains[1] - expected).abs() < 0.0001);
        let session = playback.get_session(guild_id).unwrap();
        assert!((session.playback.lock().current_gain - expected).abs() < 0.0001);
    }

    #[test]
    fn action_access_requires_same_voice_channel() {
        let mut voice = GuildVoiceIndex::default();
        voice.update_bot_channel(Some(ChannelKey::new(10)));

        assert_eq!(voice.action_access(None), VoiceActionAccess::UserNotInVoice);
        assert_eq!(
            voice.action_access(Some(ChannelKey::new(10))),
            VoiceActionAccess::SameChannel {
                channel_id: ChannelKey::new(10),
            }
        );
        assert_eq!(
            voice.action_access(Some(ChannelKey::new(11))),
            VoiceActionAccess::DifferentChannel {
                active_channel: ChannelKey::new(10),
                actor_channel: ChannelKey::new(11),
            }
        );
    }

    #[test]
    fn voice_snapshot_excludes_bots_and_tracks_deafened_members() {
        let channel = ChannelKey::new(10);
        let mut voice = GuildVoiceIndex::default();
        voice.bootstrap(
            channel,
            vec![
                VoicePeerSnapshot {
                    user_id: UserKey::new(1),
                    channel_id: channel,
                    is_bot: false,
                    is_deafened: false,
                },
                VoicePeerSnapshot {
                    user_id: UserKey::new(2),
                    channel_id: channel,
                    is_bot: true,
                    is_deafened: false,
                },
                VoicePeerSnapshot {
                    user_id: UserKey::new(3),
                    channel_id: channel,
                    is_bot: false,
                    is_deafened: true,
                },
            ],
        );

        assert!(voice.peers_by_user.contains_key(&UserKey::new(1)));
        assert!(!voice.peers_by_user.contains_key(&UserKey::new(2)));
        assert!(voice.deafened_users.contains(&UserKey::new(3)));
    }

    #[tokio::test]
    async fn enqueue_preserves_reservation_order_when_resolution_finishes_out_of_order() {
        let guild_id = GuildKey::new(1);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let first_release = media.block_resolve("first");
        let second_release = media.block_resolve("second");

        let first = spawn_enqueue(playback.clone(), guild_id, "first".to_owned());
        let second = spawn_enqueue(playback.clone(), guild_id, "second".to_owned());

        media.wait_for_resolve_count(2).await;
        second_release
            .send(Ok(track_request("second")))
            .expect("second resolve receiver dropped");
        first_release
            .send(Ok(track_request("first")))
            .expect("first resolve receiver dropped");

        let first_outcome = join_enqueue(first).await.expect("first enqueue failed");
        let second_outcome = join_enqueue(second).await.expect("second enqueue failed");
        runtime.wait_for_play_count(1).await;

        assert!(first_outcome.now_playing);
        assert!(!second_outcome.now_playing);
        assert_eq!(first_outcome.request.canonical_key.as_ref(), "first");
        assert_eq!(second_outcome.request.canonical_key.as_ref(), "second");
        assert_eq!(media.prepared_keys(), vec!["first"]);

        let played = runtime.played();
        assert_eq!(played.len(), 1);
        assert_eq!(played[0].key, "first");

        let preview = playback
            .queue_preview(guild_id, 8)
            .expect("queue preview missing");
        assert_eq!(
            preview
                .current()
                .expect("current track missing")
                .metadata
                .title
                .as_ref(),
            "first"
        );
        assert_eq!(preview.upcoming().len(), 1);
        assert_eq!(preview.upcoming()[0].metadata.title.as_ref(), "second");
    }

    #[tokio::test]
    async fn resolve_failure_releases_following_enqueue() {
        let guild_id = GuildKey::new(2);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let failed_release = media.block_resolve("failed");
        let next_release = media.block_resolve("next");

        let failed = spawn_enqueue(playback.clone(), guild_id, "failed".to_owned());
        let next = spawn_enqueue(playback.clone(), guild_id, "next".to_owned());

        media.wait_for_resolve_count(2).await;
        next_release
            .send(Ok(track_request("next")))
            .expect("next resolve receiver dropped");
        failed_release
            .send(Err(TestMediaError::new("resolve failed")))
            .expect("failed resolve receiver dropped");

        let failed_outcome = join_enqueue(failed).await;
        let next_outcome = join_enqueue(next)
            .await
            .expect("next enqueue should start after earlier failure");
        runtime.wait_for_play_count(1).await;

        assert!(matches!(
            failed_outcome,
            Err(PlaybackError::Resolve(error)) if error == TestMediaError::new("resolve failed")
        ));
        assert!(next_outcome.now_playing);
        assert_eq!(next_outcome.request.canonical_key.as_ref(), "next");

        let played = runtime.played();
        assert_eq!(played.len(), 1);
        assert_eq!(played[0].key, "next");

        let preview = playback
            .queue_preview(guild_id, 8)
            .expect("queue preview missing");
        assert_eq!(
            preview
                .current()
                .expect("current track missing")
                .metadata
                .title
                .as_ref(),
            "next"
        );
        assert!(preview.upcoming().is_empty());
    }

    #[tokio::test]
    async fn stale_track_end_does_not_advance_queue() {
        let guild_id = GuildKey::new(3);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with("current", Ok(track_request("current")));
        media.resolve_with("queued", Ok(track_request("queued")));

        let current = playback
            .enqueue_impl(guild_id, "current")
            .await
            .expect("current enqueue failed");
        let queued = playback
            .enqueue_impl(guild_id, "queued")
            .await
            .expect("queued enqueue failed");
        runtime.wait_for_play_count(1).await;

        assert!(current.now_playing);
        assert!(!queued.now_playing);

        let first_play = runtime.played()[0].clone();
        assert_eq!(first_play.guild_id, guild_id);
        playback
            .advance(
                guild_id,
                first_play.session_id,
                PlaybackId::new(first_play.playback_id.get() + 1000),
                TrackEndReason::Completed,
            )
            .await;

        let played_after_stale = runtime.played();
        assert_eq!(played_after_stale.len(), 1);
        assert_eq!(played_after_stale[0].key, "current");

        let preview_after_stale = playback
            .queue_preview(guild_id, 8)
            .expect("queue preview missing");
        assert_eq!(
            preview_after_stale
                .current()
                .expect("current track missing")
                .metadata
                .title
                .as_ref(),
            "current"
        );
        assert_eq!(preview_after_stale.upcoming().len(), 1);
        assert_eq!(
            preview_after_stale.upcoming()[0].metadata.title.as_ref(),
            "queued"
        );

        playback
            .advance(
                guild_id,
                first_play.session_id,
                first_play.playback_id,
                TrackEndReason::Completed,
            )
            .await;
        runtime.wait_for_play_count(2).await;

        let played_after_current_end = runtime.played();
        assert_eq!(played_after_current_end.len(), 2);
        assert_eq!(played_after_current_end[1].key, "queued");
        assert_eq!(runtime.stopped(), Vec::<PlaybackId>::new());
    }

    #[tokio::test]
    async fn track_end_after_skip_advances_to_next_track_and_duplicate_end_is_ignored() {
        let guild_id = GuildKey::new(4);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with("current", Ok(track_request("current")));
        media.resolve_with("queued", Ok(track_request("queued")));
        media.resolve_with("after", Ok(track_request("after")));

        let current = playback
            .enqueue_impl(guild_id, "current")
            .await
            .expect("current enqueue failed");
        let queued = playback
            .enqueue_impl(guild_id, "queued")
            .await
            .expect("queued enqueue failed");
        let after = playback
            .enqueue_impl(guild_id, "after")
            .await
            .expect("after enqueue failed");
        runtime.wait_for_play_count(1).await;

        assert!(current.now_playing);
        assert!(!queued.now_playing);
        assert!(!after.now_playing);

        let first_play = runtime.played()[0].clone();
        let mut state_updates = playback.subscribe_state_updates();
        assert_eq!(playback.skip(guild_id).await, Some(false));
        assert_eq!(
            state_updates
                .recv()
                .await
                .expect("skip state update missing"),
            guild_id
        );
        assert_eq!(runtime.stopped(), vec![first_play.playback_id]);

        runtime.wait_for_play_count(2).await;
        timeout(Duration::from_secs(3), state_updates.recv())
            .await
            .expect("advance state update timed out")
            .expect("advance state update missing");
        assert_eq!(
            playback
                .now_playing_snapshot(guild_id)
                .await
                .expect("next track snapshot missing")
                .metadata
                .title
                .as_ref(),
            "queued"
        );

        first_play
            .events
            .send(PlaybackRuntimeEvent::TrackEnded {
                guild_id,
                session_id: first_play.session_id,
                playback_id: first_play.playback_id,
                reason: TrackEndReason::Stopped,
                position: None,
                source_outcome: TrackEndSourceOutcome::Unknown,
            })
            .expect("runtime event receiver dropped");
        runtime.wait_for_play_count(2).await;

        let played_after_skip = runtime.played();
        assert_eq!(played_after_skip.len(), 2);
        assert_eq!(played_after_skip[1].key, "queued");

        playback
            .advance(
                guild_id,
                first_play.session_id,
                first_play.playback_id,
                TrackEndReason::Stopped,
            )
            .await;

        let played_after_duplicate_end = runtime.played();
        assert_eq!(played_after_duplicate_end.len(), 2);

        let preview = playback
            .queue_preview(guild_id, 8)
            .expect("queue preview missing");
        assert_eq!(
            preview
                .current()
                .expect("current track missing")
                .metadata
                .title
                .as_ref(),
            "queued"
        );
        assert_eq!(preview.upcoming().len(), 1);
        assert_eq!(preview.upcoming()[0].metadata.title.as_ref(), "after");
    }

    #[tokio::test]
    async fn disconnect_guild_expires_waiting_pending_completion() {
        let guild_id = GuildKey::new(5);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let first_release = media.block_resolve("first");
        media.resolve_with("second", Ok(track_request("second")));

        let first = spawn_enqueue(playback.clone(), guild_id, "first".to_owned());
        media.wait_for_resolve_count(1).await;
        let second = spawn_enqueue(playback.clone(), guild_id, "second".to_owned());
        media.wait_for_resolve_count(2).await;
        wait_for_pending_outcome(&playback, guild_id, 1).await;

        playback.disconnect_guild(guild_id).await;

        let second_outcome = join_enqueue(second).await;
        assert!(matches!(second_outcome, Err(PlaybackError::SessionExpired)));
        assert_eq!(runtime.disconnects(), vec![guild_id]);

        first_release
            .send(Ok(track_request("first")))
            .expect("first resolve receiver dropped");
        let first_outcome = join_enqueue(first).await;
        assert!(matches!(first_outcome, Err(PlaybackError::SessionExpired)));
    }

    #[tokio::test]
    async fn runtime_play_failure_does_not_block_following_ready_enqueue() {
        let guild_id = GuildKey::new(6);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        runtime.fail_play_for("bad", TestRuntimeError::new("runtime failed"));
        let bad_release = media.block_resolve("bad");
        let good_release = media.block_resolve("good");

        let bad = spawn_enqueue(playback.clone(), guild_id, "bad".to_owned());
        media.wait_for_resolve_count(1).await;
        let good = spawn_enqueue(playback.clone(), guild_id, "good".to_owned());
        media.wait_for_resolve_count(2).await;

        good_release
            .send(Ok(track_request("good")))
            .expect("good resolve receiver dropped");
        wait_for_pending_outcome(&playback, guild_id, 1).await;
        bad_release
            .send(Ok(track_request("bad")))
            .expect("bad resolve receiver dropped");

        let bad_outcome = join_enqueue(bad).await;
        let good_outcome = join_enqueue(good)
            .await
            .expect("good enqueue should start after runtime failure");
        runtime.wait_for_play_count(1).await;

        assert!(matches!(
            bad_outcome,
            Err(PlaybackError::Runtime(error)) if error == TestRuntimeError::new("runtime failed")
        ));
        assert!(good_outcome.now_playing);
        assert_eq!(good_outcome.request.canonical_key.as_ref(), "good");

        let played = runtime.played();
        assert_eq!(played.len(), 1);
        assert_eq!(played[0].key, "good");

        let preview = playback
            .queue_preview(guild_id, 8)
            .expect("queue preview missing");
        assert_eq!(
            preview
                .current()
                .expect("current track missing")
                .metadata
                .title
                .as_ref(),
            "good"
        );
        assert!(preview.upcoming().is_empty());
    }

    #[tokio::test]
    async fn retryable_stream_failure_refreshes_source_once_without_duplicate_playback() {
        let guild_id = GuildKey::new(60);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());

        let initial = track_request("refreshable");
        let mut refreshed = initial.clone();
        refreshed.prepared = PreparedSource::http(
            "https://stream.example.invalid/refreshable-fresh.opus",
            Vec::new(),
            None,
            None,
        );
        media.resolve_with("refreshable", Ok(initial));
        media.fresh_with("refreshable", Ok(refreshed));
        runtime.fail_play_for("refreshable", TestRuntimeError::retryable("403"));

        let outcome = playback
            .enqueue_impl(guild_id, "refreshable")
            .await
            .expect("fresh source should recover playback");
        runtime.wait_for_play_count(1).await;

        assert!(outcome.now_playing);
        assert_eq!(runtime.played().len(), 1);
        assert_eq!(media.fresh_call_count(), 1);
        assert_eq!(runtime.attempted_sources().len(), 2);
        let attempts = runtime.attempts();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].key, "refreshable");
        assert_eq!(attempts[1].key, "refreshable");
        assert_ne!(attempts[0].playback_id, attempts[1].playback_id);
        assert_eq!(runtime.played()[0].playback_id, attempts[1].playback_id);

        let mut updates = playback.subscribe_state_updates();
        attempts[0]
            .events
            .send(PlaybackRuntimeEvent::TrackErrored {
                guild_id: attempts[0].guild_id,
                session_id: attempts[0].session_id,
                playback_id: attempts[0].playback_id,
                message: "failed before retry".into(),
                position: None,
                source_outcome: TrackEndSourceOutcome::Unknown,
            })
            .expect("late failed-attempt event should be delivered");
        timeout(Duration::from_secs(3), updates.recv())
            .await
            .expect("late event handling timed out")
            .expect("late event state update missing");
        assert!(playback.has_current_track(guild_id));
        let session = playback.get_session(guild_id).expect("session exists");
        assert_eq!(
            session.playback.lock().current_playback_id,
            Some(attempts[1].playback_id)
        );
    }

    #[tokio::test]
    async fn early_track_end_during_flush_start_advances_to_the_queued_track() {
        let guild_id = GuildKey::new(70);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let release_start = runtime.block_play("early-flush-start");
        media.resolve_with("early-flush-start", Ok(track_request("early-flush-start")));
        media.resolve_with("early-flush-next", Ok(track_request("early-flush-next")));

        let queued_playback = playback.clone();
        let starting = tokio::spawn(async move {
            queued_playback
                .enqueue_impl(guild_id, "early-flush-start")
                .await
        });
        runtime.wait_for_attempt_count(1).await;
        let queued = playback
            .enqueue_impl(guild_id, "early-flush-next")
            .await
            .expect("next track should queue during start");
        assert!(!queued.now_playing);

        let mut updates = playback.subscribe_state_updates();
        let attempt = runtime.attempts()[0].clone();
        attempt
            .events
            .send(PlaybackRuntimeEvent::TrackEnded {
                guild_id,
                session_id: attempt.session_id,
                playback_id: attempt.playback_id,
                reason: TrackEndReason::Completed,
                position: None,
                source_outcome: TrackEndSourceOutcome::Unknown,
            })
            .expect("early end event should be delivered");
        timeout(Duration::from_secs(3), updates.recv())
            .await
            .expect("early end handler timed out")
            .expect("early end state update missing");

        release_start
            .send(())
            .expect("blocked start receiver exists");
        runtime.wait_for_play_count(2).await;
        starting
            .await
            .unwrap()
            .expect("flush start should return its successful attempt");
        assert_eq!(runtime.played()[1].key, "early-flush-next");
        assert_eq!(
            playback
                .now_playing_snapshot(guild_id)
                .await
                .unwrap()
                .metadata
                .title
                .as_ref(),
            "early-flush-next"
        );
    }

    #[tokio::test]
    async fn early_track_end_during_advance_start_continues_to_the_following_track() {
        let guild_id = GuildKey::new(71);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with(
            "early-advance-current",
            Ok(track_request("early-advance-current")),
        );
        media.resolve_with(
            "early-advance-next",
            Ok(track_request("early-advance-next")),
        );
        media.resolve_with(
            "early-advance-tail",
            Ok(track_request("early-advance-tail")),
        );
        playback
            .enqueue_impl(guild_id, "early-advance-current")
            .await
            .expect("initial current should start");
        playback
            .enqueue_impl(guild_id, "early-advance-next")
            .await
            .expect("next track should queue");
        playback
            .enqueue_impl(guild_id, "early-advance-tail")
            .await
            .expect("tail track should queue");
        let current = runtime.played()[0].clone();
        let release_next = runtime.block_play("early-advance-next");
        let mut updates = playback.subscribe_state_updates();

        let advancing = playback.clone();
        let advance_task = tokio::spawn(async move {
            advancing
                .advance(
                    guild_id,
                    current.session_id,
                    current.playback_id,
                    TrackEndReason::Completed,
                )
                .await;
        });
        runtime.wait_for_attempt_count(2).await;
        let attempt = runtime.attempts()[1].clone();
        attempt
            .events
            .send(PlaybackRuntimeEvent::TrackEnded {
                guild_id,
                session_id: attempt.session_id,
                playback_id: attempt.playback_id,
                reason: TrackEndReason::Completed,
                position: None,
                source_outcome: TrackEndSourceOutcome::Unknown,
            })
            .expect("early end event should be delivered");
        timeout(Duration::from_secs(3), updates.recv())
            .await
            .expect("early end handler timed out")
            .expect("early end state update missing");

        release_next
            .send(())
            .expect("blocked start receiver exists");
        runtime.wait_for_play_count(3).await;
        advance_task.await.unwrap();
        assert_eq!(runtime.played()[1].key, "early-advance-next");
        assert_eq!(runtime.played()[2].key, "early-advance-tail");
        assert_eq!(
            playback
                .now_playing_snapshot(guild_id)
                .await
                .unwrap()
                .metadata
                .title
                .as_ref(),
            "early-advance-tail"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retryable_stream_failure_can_start_on_the_third_source_attempt() {
        let guild_id = GuildKey::new(61);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());

        let initial = track_request("retry-third");
        media.resolve_with("retry-third", Ok(initial.clone()));
        media.fresh_with(
            "retry-third",
            Ok(track_request_with_fresh_source(&initial, 1)),
        );
        media.fresh_with(
            "retry-third",
            Ok(track_request_with_fresh_source(&initial, 2)),
        );
        runtime.fail_play_for("retry-third", TestRuntimeError::retryable("403 first"));
        runtime.fail_play_for("retry-third", TestRuntimeError::retryable("403 second"));

        let task =
            tokio::spawn(async move { playback.enqueue_impl(guild_id, "retry-third").await });
        yield_until_attempt_count(&runtime, 2).await;
        tokio::time::advance(Duration::from_millis(500)).await;
        yield_until_attempt_count(&runtime, 3).await;

        let outcome = task.await.unwrap().expect("third attempt should succeed");
        assert!(outcome.now_playing);
        assert_eq!(runtime.attempted_sources().len(), 3);
        assert_eq!(media.fresh_call_count(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn retryable_stream_failure_can_start_on_the_fourth_source_attempt() {
        let guild_id = GuildKey::new(63);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());

        let initial = track_request("retry-fourth");
        media.resolve_with("retry-fourth", Ok(initial.clone()));
        for version in 1..=3 {
            media.fresh_with(
                "retry-fourth",
                Ok(track_request_with_fresh_source(&initial, version)),
            );
        }
        for message in ["403 first", "403 second", "403 third"] {
            runtime.fail_play_for("retry-fourth", TestRuntimeError::retryable(message));
        }

        let task =
            tokio::spawn(async move { playback.enqueue_impl(guild_id, "retry-fourth").await });
        yield_until_attempt_count(&runtime, 2).await;
        tokio::time::advance(Duration::from_millis(500)).await;
        yield_until_attempt_count(&runtime, 3).await;
        tokio::time::advance(Duration::from_millis(1_500)).await;
        yield_until_attempt_count(&runtime, 4).await;

        let outcome = task.await.unwrap().expect("fourth attempt should succeed");
        assert!(outcome.now_playing);
        assert_eq!(runtime.attempted_sources().len(), 4);
        assert_eq!(media.fresh_call_count(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn retryable_stream_failure_gives_up_after_the_fourth_attempt() {
        let guild_id = GuildKey::new(64);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());

        let initial = track_request("retry-exhausted");
        media.resolve_with("retry-exhausted", Ok(initial.clone()));
        for version in 1..=3 {
            media.fresh_with(
                "retry-exhausted",
                Ok(track_request_with_fresh_source(&initial, version)),
            );
        }
        for message in ["403 first", "403 second", "403 third", "403 fourth"] {
            runtime.fail_play_for("retry-exhausted", TestRuntimeError::retryable(message));
        }

        let task =
            tokio::spawn(async move { playback.enqueue_impl(guild_id, "retry-exhausted").await });
        yield_until_attempt_count(&runtime, 2).await;
        tokio::time::advance(Duration::from_millis(500)).await;
        yield_until_attempt_count(&runtime, 3).await;
        tokio::time::advance(Duration::from_millis(1_500)).await;
        yield_until_attempt_count(&runtime, 4).await;

        assert!(matches!(
            task.await.unwrap(),
            Err(PlaybackError::Runtime(error))
                if error == TestRuntimeError::retryable("403 fourth")
        ));
        assert_eq!(runtime.attempted_sources().len(), 4);
        assert_eq!(media.fresh_call_count(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn skip_cancels_a_retry_wait_without_waiting_for_its_delay() {
        let guild_id = GuildKey::new(65);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());

        let initial = track_request("skip-during-retry");
        media.resolve_with("skip-during-retry", Ok(initial.clone()));
        media.fresh_with(
            "skip-during-retry",
            Ok(track_request_with_fresh_source(&initial, 1)),
        );
        media.fresh_with(
            "skip-during-retry",
            Ok(track_request_with_fresh_source(&initial, 2)),
        );
        runtime.fail_play_for(
            "skip-during-retry",
            TestRuntimeError::retryable("403 first"),
        );
        runtime.fail_play_for(
            "skip-during-retry",
            TestRuntimeError::retryable("403 second"),
        );

        let queued_playback = playback.clone();
        let task = tokio::spawn(async move {
            queued_playback
                .enqueue_impl(guild_id, "skip-during-retry")
                .await
        });
        yield_until_attempt_count(&runtime, 2).await;
        assert_eq!(playback.skip(guild_id).await, Some(false));

        assert!(matches!(
            task.await.unwrap(),
            Err(PlaybackError::TrackSkipped)
        ));
        assert_eq!(runtime.attempted_sources().len(), 2);
        assert_eq!(media.fresh_call_count(), 1);
    }

    #[tokio::test]
    async fn skip_cancels_a_pending_start_after_loop_is_enabled() {
        let guild_id = GuildKey::new(72);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let release_start = runtime.block_play("loop-on-first-start");
        media.resolve_with(
            "loop-on-first-start",
            Ok(track_request("loop-on-first-start")),
        );

        let queued_playback = playback.clone();
        let starting = tokio::spawn(async move {
            queued_playback
                .enqueue_impl(guild_id, "loop-on-first-start")
                .await
        });
        runtime.wait_for_attempt_count(1).await;
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        assert_eq!(playback.skip(guild_id).await, Some(true));
        release_start.send(()).ok();

        assert!(matches!(
            starting.await.unwrap(),
            Err(PlaybackError::TrackSkipped)
        ));
        assert!(!playback.has_current_track(guild_id));
    }

    #[tokio::test]
    async fn skip_cancels_a_pending_advance_start_after_loop_is_enabled() {
        let guild_id = GuildKey::new(73);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with(
            "loop-advance-current",
            Ok(track_request("loop-advance-current")),
        );
        media.resolve_with("loop-advance-next", Ok(track_request("loop-advance-next")));
        media.resolve_with("loop-advance-tail", Ok(track_request("loop-advance-tail")));
        playback
            .enqueue_impl(guild_id, "loop-advance-current")
            .await
            .expect("initial track should start");
        playback
            .enqueue_impl(guild_id, "loop-advance-next")
            .await
            .expect("next track should queue");
        playback
            .enqueue_impl(guild_id, "loop-advance-tail")
            .await
            .expect("tail track should queue");
        let current = runtime.played()[0].clone();
        let release_next = runtime.block_play("loop-advance-next");

        let advancing = playback.clone();
        let advance_task = tokio::spawn(async move {
            advancing
                .advance(
                    guild_id,
                    current.session_id,
                    current.playback_id,
                    TrackEndReason::Completed,
                )
                .await;
        });
        runtime.wait_for_attempt_count(2).await;
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        assert_eq!(playback.skip(guild_id).await, Some(true));
        release_next.send(()).ok();

        runtime.wait_for_play_count(3).await;
        advance_task.await.unwrap();
        assert_eq!(runtime.played()[2].key, "loop-advance-tail");
        assert_eq!(
            playback
                .now_playing_snapshot(guild_id)
                .await
                .unwrap()
                .metadata
                .title
                .as_ref(),
            "loop-advance-tail"
        );
    }

    #[tokio::test]
    async fn skip_during_a_pending_loop_replay_advances_the_queue() {
        let guild_id = GuildKey::new(74);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with(
            "loop-replay-current",
            Ok(track_request("loop-replay-current")),
        );
        media.resolve_with("loop-replay-next", Ok(track_request("loop-replay-next")));
        playback
            .enqueue_impl(guild_id, "loop-replay-current")
            .await
            .expect("current track should start");
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        playback
            .enqueue_impl(guild_id, "loop-replay-next")
            .await
            .expect("next track should queue");
        let current = runtime.played()[0].clone();
        let release_replay = runtime.block_play("loop-replay-current");

        let advancing = playback.clone();
        let advance_task = tokio::spawn(async move {
            advancing
                .advance(
                    guild_id,
                    current.session_id,
                    current.playback_id,
                    TrackEndReason::Completed,
                )
                .await;
        });
        runtime.wait_for_attempt_count(2).await;
        assert_eq!(playback.skip(guild_id).await, Some(true));
        release_replay.send(()).ok();

        runtime.wait_for_play_count(2).await;
        advance_task.await.unwrap();
        assert_eq!(runtime.played()[1].key, "loop-replay-next");
    }

    #[tokio::test]
    async fn flush_starts_existing_queue_before_a_ready_enqueue_after_failed_start() {
        let guild_id = GuildKey::new(75);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        let session = playback.get_or_create_session(guild_id);
        {
            let mut state = session.playback.lock();
            state.logical.enqueue(track_request("failed-a"));
            state.logical.enqueue(track_request("queued-b"));
            state.logical.enqueue(track_request("queued-c"));
            state.logical.clear_current();
            state.pending_enqueues.insert(
                0,
                PendingEnqueue {
                    outcome: Some(Ok(track_request("late-d"))),
                    completion: None,
                    source_start: None,
                },
            );
            state.next_enqueue_seq = 1;
        }

        playback
            .flush_ready_prefix(guild_id, &session, session.id)
            .await;

        let played = runtime.played();
        assert_eq!(played[0].key, "queued-b");
        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(
            preview.current().unwrap().metadata.title.as_ref(),
            "queued-b"
        );
        assert_eq!(
            preview
                .upcoming()
                .iter()
                .map(|request| request.metadata.title.as_ref())
                .collect::<Vec<_>>(),
            vec!["queued-c", "late-d"]
        );
    }

    #[tokio::test]
    async fn queued_tracks_keep_order_when_a_later_enqueue_is_ready_after_failure() {
        let guild_id = GuildKey::new(77);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with("order-a", Ok(track_request("order-a")));
        media.resolve_with("order-b", Ok(track_request("order-b")));
        media.resolve_with("order-c", Ok(track_request("order-c")));
        runtime.fail_play_for("order-a", TestRuntimeError::new("start failed"));
        let release_a = runtime.block_play("order-a");

        let starting_a = spawn_enqueue(playback.clone(), guild_id, "order-a".to_owned());
        runtime.wait_for_attempt_count(1).await;
        let queued_b = playback
            .enqueue_impl(guild_id, "order-b")
            .await
            .expect("B should queue while A is starting");
        let queued_c = playback
            .enqueue_impl(guild_id, "order-c")
            .await
            .expect("C should queue while A is starting");
        assert!(!queued_b.now_playing);
        assert!(!queued_c.now_playing);

        let release_d = media.block_resolve("order-d");
        let enqueue_d = spawn_enqueue(playback.clone(), guild_id, "order-d".to_owned());
        media.wait_for_resolve_count(4).await;
        let session = playback.get_session(guild_id).expect("session exists");
        let operation = session.operation.lock().await;
        release_a.send(()).expect("blocked A receiver exists");
        runtime.wait_for_play_failure_count(1).await;
        release_d
            .send(Ok(track_request("order-d")))
            .expect("D resolve receiver exists");
        drop(operation);

        assert!(matches!(
            starting_a.await.unwrap(),
            Err(PlaybackError::Runtime(_))
        ));
        let queued_d = enqueue_d
            .await
            .unwrap()
            .expect("D should queue after failure");
        assert!(!queued_d.now_playing);
        runtime.wait_for_play_count(1).await;
        assert_eq!(runtime.played()[0].key, "order-b");
        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(
            preview.current().unwrap().metadata.title.as_ref(),
            "order-b"
        );
        assert_eq!(
            preview
                .upcoming()
                .iter()
                .map(|request| request.metadata.title.as_ref())
                .collect::<Vec<_>>(),
            vec!["order-c", "order-d"]
        );
    }

    #[tokio::test]
    async fn flush_failure_disables_loop_and_starts_the_existing_queue() {
        let guild_id = GuildKey::new(76);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let release_start = runtime.block_play("loop-failed-start");
        media.resolve_with("loop-failed-start", Ok(track_request("loop-failed-start")));
        media.resolve_with("loop-failed-next", Ok(track_request("loop-failed-next")));
        runtime.fail_play_for("loop-failed-start", TestRuntimeError::new("403"));

        let queued_playback = playback.clone();
        let starting = tokio::spawn(async move {
            queued_playback
                .enqueue_impl(guild_id, "loop-failed-start")
                .await
        });
        runtime.wait_for_attempt_count(1).await;
        let queued = playback
            .enqueue_impl(guild_id, "loop-failed-next")
            .await
            .expect("next track should queue during start");
        assert!(!queued.now_playing);
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        release_start
            .send(())
            .expect("blocked start receiver exists");

        assert!(matches!(
            starting.await.unwrap(),
            Err(PlaybackError::Runtime(_))
        ));
        runtime.wait_for_play_count(1).await;
        assert_eq!(runtime.played()[0].key, "loop-failed-next");
        let snapshot = playback.restart_snapshot(guild_id).await.unwrap();
        assert!(!snapshot.looping);
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_cancels_a_retry_wait_and_expires_the_session() {
        let guild_id = GuildKey::new(66);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());

        let initial = track_request("disconnect-during-retry");
        media.resolve_with("disconnect-during-retry", Ok(initial.clone()));
        media.fresh_with(
            "disconnect-during-retry",
            Ok(track_request_with_fresh_source(&initial, 1)),
        );
        media.fresh_with(
            "disconnect-during-retry",
            Ok(track_request_with_fresh_source(&initial, 2)),
        );
        runtime.fail_play_for(
            "disconnect-during-retry",
            TestRuntimeError::retryable("403 first"),
        );
        runtime.fail_play_for(
            "disconnect-during-retry",
            TestRuntimeError::retryable("403 second"),
        );

        let queued_playback = playback.clone();
        let task = tokio::spawn(async move {
            queued_playback
                .enqueue_impl(guild_id, "disconnect-during-retry")
                .await
        });
        yield_until_attempt_count(&runtime, 2).await;
        playback.disconnect_guild(guild_id).await;

        assert!(matches!(
            task.await.unwrap(),
            Err(PlaybackError::SessionExpired)
        ));
        assert_eq!(runtime.attempted_sources().len(), 2);
        assert_eq!(media.fresh_call_count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn bot_shutdown_cancels_a_retry_wait() {
        let guild_id = GuildKey::new(68);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());

        let initial = track_request("shutdown-during-retry");
        media.resolve_with("shutdown-during-retry", Ok(initial.clone()));
        media.resolve_with("shutdown-queued", Ok(track_request("shutdown-queued")));
        media.fresh_with(
            "shutdown-during-retry",
            Ok(track_request_with_fresh_source(&initial, 1)),
        );
        runtime.fail_play_for(
            "shutdown-during-retry",
            TestRuntimeError::retryable("403 first"),
        );
        runtime.fail_play_for(
            "shutdown-during-retry",
            TestRuntimeError::retryable("403 second"),
        );

        let queued_playback = playback.clone();
        let task = tokio::spawn(async move {
            queued_playback
                .enqueue_impl(guild_id, "shutdown-during-retry")
                .await
        });
        yield_until_attempt_count(&runtime, 2).await;
        yield_until_fresh_count(&media, 1).await;
        let queued = playback
            .enqueue_impl(guild_id, "shutdown-queued")
            .await
            .expect("queued track should remain available for restart");
        assert!(!queued.now_playing);
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        playback.shutdown();

        assert!(matches!(task.await.unwrap(), Err(PlaybackError::Shutdown)));
        assert_eq!(runtime.attempted_sources().len(), 2);
        assert_eq!(media.fresh_call_count(), 1);
        let snapshot = playback
            .restart_snapshot(guild_id)
            .await
            .expect("shutdown should preserve restart state");
        assert_eq!(snapshot.current_source_url, initial.source_url.as_ref());
        assert_eq!(
            snapshot.queued_source_urls,
            vec![track_request("shutdown-queued").source_url.to_string()]
        );
        assert!(snapshot.looping);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_advance_retry_preserves_current_queue_and_loop() {
        let guild_id = GuildKey::new(69);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let current = track_request("shutdown-current");
        let next = track_request("shutdown-next");
        let tail = track_request("shutdown-tail");
        media.resolve_with("shutdown-current", Ok(current.clone()));
        media.resolve_with("shutdown-next", Ok(next.clone()));
        media.resolve_with("shutdown-tail", Ok(tail.clone()));
        media.fresh_with(
            "shutdown-next",
            Ok(track_request_with_fresh_source(&next, 1)),
        );
        runtime.fail_play_for("shutdown-next", TestRuntimeError::retryable("403 first"));
        runtime.fail_play_for("shutdown-next", TestRuntimeError::retryable("403 second"));

        playback
            .enqueue_impl(guild_id, "shutdown-current")
            .await
            .expect("current track should start");
        playback
            .enqueue_impl(guild_id, "shutdown-next")
            .await
            .expect("next track should queue");
        playback
            .enqueue_impl(guild_id, "shutdown-tail")
            .await
            .expect("tail track should queue");
        let current_play = runtime.played()[0].clone();
        let advancing = playback.clone();
        let advance_task = tokio::spawn(async move {
            advancing
                .advance(
                    guild_id,
                    current_play.session_id,
                    current_play.playback_id,
                    TrackEndReason::Completed,
                )
                .await;
        });

        runtime.wait_for_attempt_count(3).await;
        runtime.wait_for_play_failure_count(2).await;
        yield_until_fresh_count(&media, 1).await;
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        playback.shutdown();
        advance_task.await.unwrap();

        let snapshot = playback
            .restart_snapshot(guild_id)
            .await
            .expect("advance shutdown should preserve restart state");
        assert_eq!(snapshot.current_source_url, next.source_url.as_ref());
        assert_eq!(
            snapshot.queued_source_urls,
            vec![tail.source_url.to_string()]
        );
        assert!(snapshot.looping);
    }

    #[tokio::test(start_paused = true)]
    async fn identical_fresh_sources_are_not_played_again_and_consume_an_attempt() {
        let guild_id = GuildKey::new(67);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());

        let initial = track_request("duplicate-fresh");
        media.resolve_with("duplicate-fresh", Ok(initial.clone()));
        media.fresh_with("duplicate-fresh", Ok(initial.clone()));
        media.fresh_with(
            "duplicate-fresh",
            Ok(track_request_with_fresh_source(&initial, 2)),
        );
        runtime.fail_play_for("duplicate-fresh", TestRuntimeError::retryable("403 first"));

        let task =
            tokio::spawn(async move { playback.enqueue_impl(guild_id, "duplicate-fresh").await });
        yield_until_attempt_count(&runtime, 1).await;
        yield_until_fresh_count(&media, 1).await;
        assert_eq!(media.fresh_call_count(), 1);
        assert_eq!(runtime.attempted_sources().len(), 1);
        tokio::time::advance(Duration::from_millis(500)).await;
        yield_until_attempt_count(&runtime, 2).await;

        let outcome = task.await.unwrap().expect("new source should play");
        assert!(outcome.now_playing);
        assert_eq!(runtime.attempted_sources().len(), 2);
        assert_ne!(
            runtime.attempted_sources()[0],
            runtime.attempted_sources()[1]
        );
        assert_eq!(media.fresh_call_count(), 2);
    }

    #[tokio::test]
    async fn non_retryable_stream_failure_does_not_refresh_source() {
        let guild_id = GuildKey::new(62);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with("not-found", Ok(track_request("not-found")));
        runtime.fail_play_for("not-found", TestRuntimeError::new("404"));

        let result = playback.enqueue_impl(guild_id, "not-found").await;

        assert!(matches!(
            result,
            Err(PlaybackError::Runtime(error)) if error == TestRuntimeError::new("404")
        ));
        assert_eq!(media.fresh_call_count(), 0);
    }

    #[tokio::test]
    async fn pending_flush_handles_resolve_error_runtime_error_and_success_in_order() {
        let guild_id = GuildKey::new(7);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        runtime.fail_play_for("runtime-bad", TestRuntimeError::new("runtime failed"));
        let resolve_bad_release = media.block_resolve("resolve-bad");
        let runtime_bad_release = media.block_resolve("runtime-bad");
        let good_release = media.block_resolve("good");
        let tail_release = media.block_resolve("tail");

        let resolve_bad = spawn_enqueue(playback.clone(), guild_id, "resolve-bad".to_owned());
        let runtime_bad = spawn_enqueue(playback.clone(), guild_id, "runtime-bad".to_owned());
        let good = spawn_enqueue(playback.clone(), guild_id, "good".to_owned());
        let tail = spawn_enqueue(playback.clone(), guild_id, "tail".to_owned());

        media.wait_for_resolve_count(4).await;
        tail_release
            .send(Ok(track_request("tail")))
            .expect("tail resolve receiver dropped");
        good_release
            .send(Ok(track_request("good")))
            .expect("good resolve receiver dropped");
        runtime_bad_release
            .send(Ok(track_request("runtime-bad")))
            .expect("runtime-bad resolve receiver dropped");
        resolve_bad_release
            .send(Err(TestMediaError::new("resolve failed")))
            .expect("resolve-bad receiver dropped");

        let resolve_bad_outcome = join_enqueue(resolve_bad).await;
        let runtime_bad_outcome = join_enqueue(runtime_bad).await;
        let good_outcome = join_enqueue(good)
            .await
            .expect("good enqueue should start after earlier failures");
        let tail_outcome = join_enqueue(tail)
            .await
            .expect("tail enqueue should remain queued after good starts");
        runtime.wait_for_play_count(1).await;

        assert!(matches!(
            resolve_bad_outcome,
            Err(PlaybackError::Resolve(error)) if error == TestMediaError::new("resolve failed")
        ));
        assert!(matches!(
            runtime_bad_outcome,
            Err(PlaybackError::Runtime(error)) if error == TestRuntimeError::new("runtime failed")
        ));
        assert!(good_outcome.now_playing);
        assert!(!tail_outcome.now_playing);
        assert_eq!(pending_len(&playback, guild_id), 0);

        let played = runtime.played();
        assert_eq!(played.len(), 1);
        assert_eq!(played[0].key, "good");

        let preview = playback
            .queue_preview(guild_id, 8)
            .expect("queue preview missing");
        assert_eq!(
            preview
                .current()
                .expect("current track missing")
                .metadata
                .title
                .as_ref(),
            "good"
        );
        assert_eq!(preview.upcoming().len(), 1);
        assert_eq!(preview.upcoming()[0].metadata.title.as_ref(), "tail");
    }

    #[tokio::test]
    async fn track_end_skips_consecutive_runtime_failures_and_keeps_queue_order() {
        let guild_id = GuildKey::new(8);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        runtime.fail_play_for("bad-1", TestRuntimeError::new("bad-1 failed"));
        runtime.fail_play_for("bad-2", TestRuntimeError::new("bad-2 failed"));
        media.resolve_with("current", Ok(track_request("current")));
        media.resolve_with("bad-1", Ok(track_request("bad-1")));
        media.resolve_with("bad-2", Ok(track_request("bad-2")));
        media.resolve_with("good", Ok(track_request("good")));
        media.resolve_with("tail", Ok(track_request("tail")));

        let current = playback
            .enqueue_impl(guild_id, "current")
            .await
            .expect("current enqueue failed");
        let bad_1 = playback
            .enqueue_impl(guild_id, "bad-1")
            .await
            .expect("bad-1 enqueue failed");
        let bad_2 = playback
            .enqueue_impl(guild_id, "bad-2")
            .await
            .expect("bad-2 enqueue failed");
        let good = playback
            .enqueue_impl(guild_id, "good")
            .await
            .expect("good enqueue failed");
        let tail = playback
            .enqueue_impl(guild_id, "tail")
            .await
            .expect("tail enqueue failed");
        runtime.wait_for_play_count(1).await;

        assert!(current.now_playing);
        assert!(!bad_1.now_playing);
        assert!(!bad_2.now_playing);
        assert!(!good.now_playing);
        assert!(!tail.now_playing);
        assert_eq!(pending_len(&playback, guild_id), 0);

        let first_play = runtime.played()[0].clone();
        first_play
            .events
            .send(PlaybackRuntimeEvent::TrackEnded {
                guild_id,
                session_id: first_play.session_id,
                playback_id: first_play.playback_id,
                reason: TrackEndReason::Completed,
                position: None,
                source_outcome: TrackEndSourceOutcome::Unknown,
            })
            .expect("runtime event receiver dropped");
        runtime.wait_for_play_count(2).await;

        let played = runtime.played();
        assert_eq!(played.len(), 2);
        assert_eq!(played[0].key, "current");
        assert_eq!(played[1].key, "good");
        assert_eq!(
            media.prepared_keys(),
            vec!["current", "bad-1", "bad-2", "good"]
        );

        let preview = playback
            .queue_preview(guild_id, 8)
            .expect("queue preview missing");
        assert_eq!(
            preview
                .current()
                .expect("current track missing")
                .metadata
                .title
                .as_ref(),
            "good"
        );
        assert_eq!(preview.upcoming().len(), 1);
        assert_eq!(preview.upcoming()[0].metadata.title.as_ref(), "tail");
        assert_eq!(preview.total_queued(), 1);
    }

    #[tokio::test]
    async fn disconnect_guild_stops_active_track_and_expires_mixed_pending_requests() {
        let guild_id = GuildKey::new(9);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with("current", Ok(track_request("current")));
        let blocked_release = media.block_resolve("blocked");
        media.resolve_with("ready", Ok(track_request("ready")));

        let current = playback
            .enqueue_impl(guild_id, "current")
            .await
            .expect("current enqueue failed");
        runtime.wait_for_play_count(1).await;
        let current_playback_id = runtime.played()[0].playback_id;
        let blocked = spawn_enqueue(playback.clone(), guild_id, "blocked".to_owned());
        media.wait_for_resolve_count(2).await;
        let ready = spawn_enqueue(playback.clone(), guild_id, "ready".to_owned());
        media.wait_for_resolve_count(3).await;
        wait_for_pending_outcome(&playback, guild_id, 2).await;

        assert!(current.now_playing);
        assert_eq!(pending_len(&playback, guild_id), 2);

        playback.disconnect_guild(guild_id).await;

        let ready_outcome = join_enqueue(ready).await;
        assert!(matches!(ready_outcome, Err(PlaybackError::SessionExpired)));
        assert_eq!(runtime.stopped(), vec![current_playback_id]);
        assert_eq!(runtime.disconnects(), vec![guild_id]);
        assert!(!playback.has_current_track(guild_id));
        assert!(playback.queue_preview(guild_id, 8).is_none());

        blocked_release
            .send(Ok(track_request("blocked")))
            .expect("blocked resolve receiver dropped");
        let blocked_outcome = join_enqueue(blocked).await;
        assert!(matches!(
            blocked_outcome,
            Err(PlaybackError::SessionExpired)
        ));
    }

    #[tokio::test]
    async fn disconnect_guild_returns_while_prepare_playback_is_blocked() {
        let guild_id = GuildKey::new(10);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        media.resolve_with("slow", Ok(track_request("slow")));
        let prepare_release = media.block_prepare("slow");

        let enqueue = spawn_enqueue(playback.clone(), guild_id, "slow".to_owned());
        media.wait_for_prepare_count(1).await;

        timeout(
            Duration::from_millis(100),
            playback.disconnect_guild(guild_id),
        )
        .await
        .expect("disconnect should not wait for blocked prepare");
        assert_eq!(runtime.disconnects(), vec![guild_id]);
        assert!(runtime.played().is_empty());

        prepare_release
            .send(Ok(track_request("slow")))
            .expect("prepare receiver dropped");
        let outcome = join_enqueue(enqueue).await;

        assert!(matches!(outcome, Err(PlaybackError::SessionExpired)));
        assert!(runtime.played().is_empty());
    }

    #[tokio::test]
    async fn pending_enqueue_limit_rejects_new_requests() {
        let guild_id = GuildKey::new(11);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let mut releases = Vec::new();
        let mut tasks = Vec::new();

        for index in 0..MAX_PENDING_ENQUEUES {
            let source_url = format!("pending-{index}");
            releases.push((source_url.clone(), media.block_resolve(&source_url)));
            tasks.push(spawn_enqueue(playback.clone(), guild_id, source_url));
        }

        media.wait_for_resolve_count(MAX_PENDING_ENQUEUES).await;
        let overflow = playback.enqueue_impl(guild_id, "overflow").await;

        assert!(matches!(overflow, Err(PlaybackError::QueueFull)));
        assert_eq!(media.resolve_count(), MAX_PENDING_ENQUEUES);

        for (source_url, release) in releases {
            release
                .send(Ok(track_request(&source_url)))
                .expect("pending resolve receiver dropped");
        }

        for task in tasks {
            let outcome = join_enqueue(task).await.expect("pending enqueue failed");
            assert!(outcome.request.canonical_key.starts_with("pending-"));
        }

        runtime.wait_for_play_count(1).await;
        let preview = playback
            .queue_preview(guild_id, 128)
            .expect("queue preview missing");
        assert_eq!(
            preview
                .current()
                .expect("current track missing")
                .metadata
                .title
                .as_ref(),
            "pending-0"
        );
        assert_eq!(preview.total_queued(), MAX_PENDING_ENQUEUES - 1);
    }

    #[tokio::test]
    async fn cancelled_enqueue_releases_ordered_reservation() {
        let guild_id = GuildKey::new(111);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime);
        let _release = media.block_resolve("cancelled");

        let cancelled = spawn_enqueue(playback.clone(), guild_id, "cancelled".to_owned());
        media.wait_for_resolve_count(1).await;
        cancelled.abort();
        let _ = cancelled.await;

        assert_eq!(pending_len(&playback, guild_id), 0);
        let next = timeout(
            Duration::from_secs(1),
            playback.enqueue_impl(guild_id, "next"),
        )
        .await
        .expect("the cancelled reservation stalled the guild queue")
        .expect("the next enqueue should succeed");
        assert_eq!(next.request.canonical_key.as_ref(), "next");
    }

    #[tokio::test]
    async fn automix_crossfades_to_queued_track() {
        let guild_id = GuildKey::new(12);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(4);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(2)),
        );
        media.resolve_with(
            "first",
            Ok(track_request_with_duration("first", Some(duration))),
        );
        media.resolve_with(
            "second",
            Ok(track_request_with_duration("second", Some(duration))),
        );
        runtime.analyze_with("first", TrackAnalysis::unanalyzed(duration));
        runtime.analyze_with("second", TrackAnalysis::unanalyzed(duration));

        playback.enqueue_impl(guild_id, "first").await.unwrap();
        playback.enqueue_impl(guild_id, "second").await.unwrap();
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();
        first
            .events
            .send(PlaybackRuntimeEvent::TransitionPrefetchDue {
                guild_id,
                session_id: first.session_id,
                playback_id: first.playback_id,
            })
            .unwrap();
        runtime.wait_for_play_count(2).await;
        let second = runtime.played()[1].playback_id;
        assert_eq!(runtime.paused(), vec![second]);
        assert!(runtime.resumed().is_empty());
        first
            .events
            .send(PlaybackRuntimeEvent::TransitionDue {
                guild_id,
                session_id: first.session_id,
                playback_id: first.playback_id,
            })
            .unwrap();

        timeout(Duration::from_secs(4), async {
            while !runtime.stopped().contains(&first.playback_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("crossfade did not finish");

        assert_eq!(runtime.resumed(), vec![second]);
        let volumes = runtime.volumes();
        assert!(
            volumes
                .iter()
                .any(|(id, gain)| *id == first.playback_id && *gain < 0.01)
        );
        assert!(
            volumes
                .iter()
                .any(|(id, gain)| *id == second && *gain > 0.99)
        );
        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(preview.current().unwrap().metadata.title.as_ref(), "second");
        assert_eq!(preview.total_queued(), 0);
    }

    #[tokio::test]
    async fn automix_gapless_guard_handoffs_at_audible_boundary_without_fade() {
        let guild_id = GuildKey::new(133);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(180);
        let audible_start = Duration::from_secs(2);
        let audible_end = Duration::from_secs(170);
        runtime.analyze_with(
            "first",
            vocal_gapless_analysis(duration, audible_start, audible_end),
        );
        runtime.analyze_with(
            "second",
            vocal_gapless_analysis(duration, audible_start, audible_end),
        );
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;

        let first = runtime.played()[0].clone();
        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        runtime.wait_for_play_count(2).await;

        let second = runtime.played()[1].clone();
        let second_options = runtime
            .start_options()
            .into_iter()
            .find(|(key, _)| key == "second")
            .expect("second track options")
            .1;
        assert_eq!(second_options.source_start, audible_start);
        assert_eq!(second_options.prefetch_after, Some(Duration::from_secs(95)));
        assert_eq!(
            second_options.transition_after,
            Some(Duration::from_secs(110))
        );
        assert!(second_options.tempo_envelope.is_none());
        assert!(second_options.equalizer_enabled);
        assert!(second_options.equalizer_transition.is_none());

        {
            let session = playback
                .get_session(guild_id)
                .expect("playback session missing");
            let state = session.playback.lock();
            let prepared = state
                .prepared_transition
                .as_ref()
                .expect("gapless transition was not prepared");
            assert_eq!(prepared.transition_kind, TransitionKind::Gapless);
            assert_eq!(prepared.source_start, audible_start);
            assert_eq!(prepared.timing.transition_after, audible_end);
            assert_eq!(prepared.timing.fade_duration, Duration::ZERO);
        }
        assert!(runtime.equalizer_schedules().is_empty());

        let volumes_before = runtime.volumes();
        runtime.set_position(first.playback_id, audible_end);
        timeout(
            Duration::from_secs(1),
            playback.transition(guild_id, first.session_id, first.playback_id),
        )
        .await
        .expect("gapless handoff waited past the audible boundary");

        assert!(runtime.stopped().contains(&first.playback_id));
        assert_eq!(runtime.resumed(), vec![second.playback_id]);
        let volumes_after = runtime.volumes();
        assert_eq!(volumes_after.len(), volumes_before.len() + 1);
        assert_eq!(
            volumes_after.last().copied(),
            Some((second.playback_id, 1.0))
        );
        assert!(runtime.equalizer_schedules().is_empty());
        assert!(
            playback
                .get_session(guild_id)
                .expect("playback session missing")
                .playback
                .lock()
                .retiring_handle
                .is_none()
        );
        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(preview.current().unwrap().metadata.title.as_ref(), "second");
        assert_eq!(preview.total_queued(), 0);
    }

    #[tokio::test]
    async fn advance_reuses_prepared_gapless_deck_after_outgoing_end() {
        let guild_id = GuildKey::new(134);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(180);
        let audible_start = Duration::from_secs(2);
        let audible_end = Duration::from_secs(170);
        runtime.analyze_with(
            "first",
            vocal_gapless_analysis(duration, audible_start, audible_end),
        );
        runtime.analyze_with(
            "second",
            vocal_gapless_analysis(duration, audible_start, audible_end),
        );
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;

        let first = runtime.played()[0].clone();
        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        runtime.wait_for_play_count(2).await;
        let second = runtime.played()[1].clone();
        let second_options = runtime
            .start_options()
            .into_iter()
            .find(|(key, _)| key == "second")
            .expect("second track options")
            .1;
        assert_eq!(second_options.source_start, audible_start);

        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Completed,
            )
            .await;

        assert_eq!(runtime.played().len(), 2);
        assert!(runtime.stopped().contains(&first.playback_id));
        assert_eq!(runtime.resumed(), vec![second.playback_id]);
        assert_eq!(
            runtime
                .start_options()
                .into_iter()
                .filter(|(key, _)| key == "second")
                .count(),
            1
        );
        assert!(playback.skip(guild_id).await.is_some());
        assert!(runtime.stopped().contains(&second.playback_id));
        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(preview.current().unwrap().metadata.title.as_ref(), "second");
        assert_eq!(preview.total_queued(), 0);
    }

    #[tokio::test]
    async fn automix_missing_analysis_falls_back_to_metadata_gapless_without_eq() {
        let guild_id = GuildKey::new(135);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        let first = runtime.played()[0].clone();

        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        runtime.wait_for_play_count(2).await;
        let second = runtime.played()[1].clone();
        let second_options = runtime
            .start_options()
            .into_iter()
            .find(|(key, _)| key == "second")
            .expect("second track options")
            .1;
        assert_eq!(second_options.source_start, Duration::ZERO);
        assert!(second_options.equalizer_enabled);
        assert!(second_options.equalizer_transition.is_none());
        assert!(second_options.tempo_envelope.is_none());

        {
            let session = playback
                .get_session(guild_id)
                .expect("playback session missing");
            let state = session.playback.lock();
            let prepared = state
                .prepared_transition
                .as_ref()
                .expect("metadata fallback was not prepared");
            assert_eq!(prepared.transition_kind, TransitionKind::Gapless);
            assert_eq!(prepared.timing.transition_after, duration);
            assert_eq!(prepared.timing.fade_duration, Duration::ZERO);
        }
        assert!(runtime.equalizer_schedules().is_empty());

        runtime.set_position(first.playback_id, duration);
        timeout(
            Duration::from_secs(1),
            playback.transition(guild_id, first.session_id, first.playback_id),
        )
        .await
        .expect("metadata Gapless fallback did not hand off");
        assert!(runtime.stopped().contains(&first.playback_id));
        assert_eq!(runtime.resumed(), vec![second.playback_id]);
        assert!(runtime.equalizer_schedules().is_empty());
    }

    #[tokio::test]
    async fn automix_reuses_analysis_started_when_tracks_are_queued() {
        let guild_id = GuildKey::new(120);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        let analysis = TrackAnalysis {
            duration,
            audible_start: Duration::ZERO,
            audible_end: duration,
            intro_end: None,
            intro_confidence: 0.0,
            outro_start: None,
            outro_confidence: 0.0,
            vocal_activity: Vec::new(),
            vocal_activity_confidences: Vec::new(),
            vocal_activity_rate: 0,
            energy_profile: Vec::new(),
            energy_profile_rate: 0,
            bpm: Some(120.0),
            beat_confidence: 1.0,
            first_beat: Some(Duration::ZERO),
            beat_markers: Vec::new(),
            beat_marker_confidences: Vec::new(),
            first_downbeat: Some(Duration::ZERO),
            downbeat_confidence: 1.0,
            musical_key: None,
            rms_dbfs: None,
            sample_peak_dbfs: None,
            integrated_lufs: None,
            true_peak_dbtp: None,
        };
        runtime.analyze_with("first", analysis.clone());
        runtime.analyze_with("second", analysis);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(20)),
        );
        media.resolve_with(
            "first",
            Ok(track_request_with_duration("first", Some(duration))),
        );
        media.resolve_with(
            "second",
            Ok(track_request_with_duration("second", Some(duration))),
        );

        playback.enqueue_impl(guild_id, "first").await.unwrap();
        playback.enqueue_impl(guild_id, "second").await.unwrap();
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;

        let first = runtime.played()[0].clone();
        first
            .events
            .send(PlaybackRuntimeEvent::TransitionPrefetchDue {
                guild_id,
                session_id: first.session_id,
                playback_id: first.playback_id,
            })
            .unwrap();
        runtime.wait_for_play_count(2).await;

        let calls = runtime.analysis_calls();
        assert_eq!(
            calls.iter().filter(|key| key.as_str() == "first").count(),
            1
        );
        assert_eq!(
            calls.iter().filter(|key| key.as_str() == "second").count(),
            1
        );
    }

    #[tokio::test]
    async fn automix_analyzes_queue_lookahead_without_reordering() {
        let guild_id = GuildKey::new(132);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(20)),
        );
        for key in ["first", "second", "third", "fourth", "fifth", "sixth"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            runtime.analyze_with(key, beat_analysis(duration, 120.0));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }

        runtime.wait_for_analysis_count(5).await;

        let mut calls = runtime.analysis_calls();
        calls.sort();
        assert_eq!(calls, vec!["fifth", "first", "fourth", "second", "third"]);
        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(preview.current().unwrap().metadata.title.as_ref(), "first");
        assert_eq!(
            preview
                .upcoming()
                .iter()
                .map(|track| track.metadata.title.as_ref())
                .collect::<Vec<_>>(),
            vec!["second", "third", "fourth", "fifth", "sixth"]
        );
    }

    #[tokio::test]
    async fn disabling_automix_cancels_in_flight_analysis() {
        let guild_id = GuildKey::new(121);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let release = runtime.block_analysis("first");
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(20)),
        );
        media.resolve_with(
            "first",
            Ok(track_request_with_duration(
                "first",
                Some(Duration::from_secs(30)),
            )),
        );

        playback.enqueue_impl(guild_id, "first").await.unwrap();
        runtime.wait_for_analysis_count(1).await;
        assert_eq!(playback.toggle_automix(guild_id).await, Some(false));
        tokio::task::yield_now().await;

        assert!(release.send(()).is_err());
    }

    #[tokio::test]
    async fn automix_passes_tempo_envelope_to_prefetched_track() {
        let guild_id = GuildKey::new(122);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        let analysis = |bpm| {
            let mut analysis = beat_analysis(duration, bpm);
            let beat_interval = Duration::from_secs_f64(60.0 / f64::from(bpm));
            let mut marker = Duration::ZERO;
            while marker <= duration {
                analysis.beat_markers.push(marker);
                marker += beat_interval;
            }
            analysis.beat_marker_confidences = vec![1.0; analysis.beat_markers.len()];
            analysis
        };
        runtime.analyze_with("first", analysis(120.0));
        runtime.analyze_with("second", analysis(124.0));
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        media.resolve_with(
            "first",
            Ok(track_request_with_duration("first", Some(duration))),
        );
        media.resolve_with(
            "second",
            Ok(track_request_with_duration("second", Some(duration))),
        );

        playback.enqueue_impl(guild_id, "first").await.unwrap();
        playback.enqueue_impl(guild_id, "second").await.unwrap();
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();
        first
            .events
            .send(PlaybackRuntimeEvent::TransitionPrefetchDue {
                guild_id,
                session_id: first.session_id,
                playback_id: first.playback_id,
            })
            .unwrap();
        runtime.wait_for_play_count(2).await;

        let options = runtime
            .start_options()
            .into_iter()
            .find(|(key, _)| key == "second")
            .expect("second track options")
            .1;
        let envelope = options.tempo_envelope.expect("tempo envelope");
        let equalizer = options
            .equalizer_transition
            .expect("incoming EQ transition");
        assert!((envelope.initial_speed - 120.0 / 124.0).abs() < 0.0001);
        assert_eq!(equalizer.role, EqTransitionRole::Incoming);
        assert_eq!(equalizer.duration, envelope.source_elapsed(envelope.hold));
    }

    #[tokio::test]
    async fn started_late_keeps_audible_beatmatched_deck_without_restart() {
        let guild_id = GuildKey::new(1234);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        let analysis = |bpm| {
            let mut analysis = beat_analysis(duration, bpm);
            let beat_interval = Duration::from_secs_f64(60.0 / f64::from(bpm));
            let mut marker = Duration::ZERO;
            while marker <= duration {
                analysis.beat_markers.push(marker);
                marker += beat_interval;
            }
            analysis.beat_marker_confidences = vec![1.0; analysis.beat_markers.len()];
            analysis
        };
        runtime.analyze_with("first", analysis(120.0));
        runtime.analyze_with("second", analysis(124.0));
        runtime.arm_with(TransitionArmResult::Armed { target_frame: 1000 });
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();
        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        runtime.wait_for_play_count(2).await;
        let incoming = runtime.played()[1].clone();
        let (source_start, tempo_envelope, generation) = {
            let session = playback
                .get_session(guild_id)
                .expect("playback session missing");
            let state = session.playback.lock();
            let prepared = state
                .prepared_transition
                .as_ref()
                .expect("armed transition was not prepared");
            assert_eq!(prepared.transition_kind, TransitionKind::BeatMatched);
            (
                prepared.source_start,
                prepared.tempo_envelope.expect("beatmatched tempo map"),
                prepared.arm_generation.expect("arm generation"),
            )
        };

        first
            .events
            .send(PlaybackRuntimeEvent::TransitionArmFailed {
                guild_id,
                session_id: first.session_id,
                outgoing_playback_id: first.playback_id,
                incoming_playback_id: incoming.playback_id,
                generation,
                target_position: Duration::from_secs(20),
                target_frame: 1000,
                actual_frame: Some(1002),
                skew_ms: Some(40),
                underflow: false,
                failure_kind: TransitionArmFailureKind::StartedLate,
                reason: "test late mixer event".into(),
            })
            .unwrap();

        timeout(Duration::from_secs(1), async {
            loop {
                let session = playback
                    .get_session(guild_id)
                    .expect("playback session missing");
                if session.playback.lock().current_playback_id == Some(incoming.playback_id) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("StartedLate deck was not promoted");

        // StartedLate is an emergency promotion of the already-running deck:
        // it must not prepare a native fallback or issue a redundant resume.
        assert_eq!(
            runtime
                .start_options()
                .into_iter()
                .filter(|(key, _)| key == "second")
                .count(),
            1
        );
        assert!(!runtime.resumed().contains(&incoming.playback_id));
        let session = playback
            .get_session(guild_id)
            .expect("playback session missing");
        let state = session.playback.lock();
        assert_eq!(
            state.current_tempo,
            Some((source_start, tempo_envelope)),
            "StartedLate must preserve the audible BeatMatched clock"
        );
    }

    #[tokio::test]
    async fn action_failed_replacement_uses_incoming_metadata_event_clock() {
        let guild_id = GuildKey::new(1235);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let outgoing_duration = Duration::from_secs(240);
        let incoming_duration = Duration::from_secs(330);
        let incoming_start = Duration::from_secs(37);
        let with_markers = |mut analysis: TrackAnalysis, bpm: f32, first: Duration| {
            let beat_interval = Duration::from_secs_f64(60.0 / f64::from(bpm));
            let mut marker = first;
            while marker <= analysis.duration {
                analysis.beat_markers.push(marker);
                marker += beat_interval;
            }
            analysis.beat_marker_confidences = vec![1.0; analysis.beat_markers.len()];
            analysis
        };
        let outgoing_analysis = with_markers(
            beat_analysis(outgoing_duration, 120.0),
            120.0,
            Duration::ZERO,
        );
        let mut incoming_analysis = with_markers(
            beat_analysis(incoming_duration, 120.0),
            120.0,
            incoming_start,
        );
        incoming_analysis.audible_start = incoming_start;
        incoming_analysis.first_beat = Some(incoming_start);
        // The observed trusted marker train begins at the incoming cue, so
        // its actionable downbeat anchor must share that phase.
        incoming_analysis.first_downbeat = Some(incoming_start);
        runtime.analyze_with("first", outgoing_analysis);
        runtime.analyze_with("second", incoming_analysis);
        runtime.arm_with(TransitionArmResult::Armed { target_frame: 1000 });
        let config = automix_config(Duration::from_secs(8));
        let playback =
            PlaybackCoordinator::new_with_automix(media.clone(), runtime.clone(), config.clone());
        media.resolve_with(
            "first",
            Ok(track_request_with_duration(
                "first",
                Some(outgoing_duration),
            )),
        );
        media.resolve_with(
            "second",
            Ok(track_request_with_duration(
                "second",
                Some(incoming_duration),
            )),
        );
        playback.enqueue_impl(guild_id, "first").await.unwrap();
        playback.enqueue_impl(guild_id, "second").await.unwrap();
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();
        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        runtime.wait_for_play_count(2).await;
        let incoming = runtime.played()[1].clone();
        let generation = {
            let session = playback
                .get_session(guild_id)
                .expect("playback session missing");
            let state = session.playback.lock();
            let prepared = state
                .prepared_transition
                .as_ref()
                .expect("armed transition was not prepared");
            assert_eq!(prepared.transition_kind, TransitionKind::BeatMatched);
            prepared.arm_generation.expect("arm generation")
        };
        // Let the fallback promotion complete immediately once the fresh
        // deck is installed; this also proves the replacement does not retain
        // the old target-frame sleep.
        runtime.set_position(first.playback_id, outgoing_duration);

        first
            .events
            .send(PlaybackRuntimeEvent::TransitionArmFailed {
                guild_id,
                session_id: first.session_id,
                outgoing_playback_id: first.playback_id,
                incoming_playback_id: incoming.playback_id,
                generation,
                target_position: Duration::from_secs(200),
                target_frame: 1000,
                actual_frame: None,
                skew_ms: None,
                underflow: true,
                failure_kind: TransitionArmFailureKind::ActionFailed,
                reason: "test closed decoder".into(),
            })
            .unwrap();
        timeout(Duration::from_secs(1), async {
            loop {
                if runtime
                    .start_options()
                    .into_iter()
                    .filter(|(key, _)| key == "second")
                    .count()
                    >= 2
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed arm did not prepare a fresh fallback deck");

        timeout(Duration::from_secs(1), async {
            loop {
                if playback
                    .get_session(guild_id)
                    .expect("playback session missing")
                    .playback
                    .lock()
                    .current_playback_id
                    == Some(incoming.playback_id)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fresh fallback deck was not promoted");

        let attempts = runtime
            .start_options()
            .into_iter()
            .filter(|(key, _)| key == "second")
            .map(|(_, options)| options)
            .collect::<Vec<_>>();
        assert_eq!(attempts.len(), 2);
        assert_eq!(
            runtime
                .stopped()
                .into_iter()
                .filter(|id| *id == incoming.playback_id)
                .count(),
            1,
            "only the old speculative handle may be stopped"
        );
        assert!(runtime.resumed().contains(&incoming.playback_id));
        let metadata = track_start_options(&config, Some(incoming_duration), 0.0);
        let fallback = attempts.last().expect("replacement options");
        assert_eq!(fallback.source_start, incoming_start);
        assert_eq!(
            fallback.prefetch_after,
            metadata
                .prefetch_after
                .map(|position| position.saturating_sub(incoming_start))
        );
        assert_eq!(
            fallback.transition_after,
            metadata
                .transition_after
                .map(|position| position.saturating_sub(incoming_start))
        );
        assert!(fallback.tempo_envelope.is_none());
        assert!(fallback.equalizer_transition.is_none());
    }

    #[tokio::test]
    async fn automix_prefetch_guard_replaces_drifted_beatmatch_with_crossfade() {
        let guild_id = GuildKey::new(129);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        let mut incoming = beat_analysis(duration, 120.0);
        incoming.first_beat = Some(Duration::from_millis(50));
        incoming.beat_markers = {
            let mut markers = Vec::new();
            let mut marker = Duration::from_millis(250);
            while marker <= duration {
                markers.push(marker);
                marker += Duration::from_millis(500);
            }
            markers
        };
        incoming.beat_marker_confidences = vec![1.0; incoming.beat_markers.len()];
        runtime.analyze_with("first", beat_analysis(duration, 120.0));
        runtime.analyze_with("second", incoming);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();

        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;

        let options = runtime
            .start_options()
            .into_iter()
            .find(|(key, _)| key == "second")
            .expect("second track options")
            .1;
        assert_eq!(options.source_start, Duration::ZERO);
        assert!(options.tempo_envelope.is_none());
        assert_eq!(
            options
                .equalizer_transition
                .expect("incoming EQ transition")
                .source_start,
            Duration::ZERO
        );
    }

    #[tokio::test]
    async fn automix_prefetch_uses_trusted_kick_marker_after_audible_boundary() {
        let guild_id = GuildKey::new(130);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        let mut outgoing = beat_analysis(duration, 120.0);
        outgoing.beat_markers = (0..60)
            .map(|index| Duration::from_millis(index * 500))
            .collect();
        outgoing.beat_marker_confidences = vec![1.0; outgoing.beat_markers.len()];
        let mut incoming = beat_analysis(duration, 120.0);
        incoming.audible_start = Duration::from_secs(1);
        incoming.first_beat = Some(Duration::from_secs(1));
        incoming.first_downbeat = Some(Duration::from_millis(1_050));
        incoming.beat_markers = std::iter::once(Duration::from_millis(980))
            .chain((0..60).map(|index| Duration::from_millis(1_050 + index * 500)))
            .collect();
        incoming.beat_marker_confidences = vec![1.0; incoming.beat_markers.len()];
        let guarded = wotoha_core::automix::plan_guarded_transition(
            &outgoing,
            &incoming,
            &automix_config(Duration::from_secs(8)),
        );
        assert_eq!(guarded.plan.kind, TransitionKind::BeatMatched);
        assert_eq!(guarded.plan.incoming_start, Duration::from_millis(1_050));
        runtime.analyze_with("first", outgoing);
        runtime.analyze_with("second", incoming);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();

        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;

        let options = runtime
            .start_options()
            .into_iter()
            .find(|(key, _)| key == "second")
            .expect("second track options")
            .1;
        assert_eq!(options.source_start, Duration::from_millis(1_050));
        assert!(options.tempo_envelope.is_none());
        assert_eq!(
            options
                .equalizer_transition
                .expect("incoming EQ transition")
                .source_start,
            Duration::from_millis(1_050)
        );
    }

    #[tokio::test]
    async fn automix_prepares_incoming_eq_and_schedules_outgoing_before_transition() {
        let guild_id = GuildKey::new(126);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        runtime.analyze_with("first", beat_analysis(duration, 120.0));
        runtime.analyze_with("second", beat_analysis(duration, 120.0));
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();

        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;

        let incoming = runtime.played()[1].clone();
        let incoming_options = runtime
            .start_options()
            .into_iter()
            .find(|(key, _)| key == "second")
            .expect("second track options")
            .1;
        let incoming_eq = incoming_options
            .equalizer_transition
            .expect("incoming EQ transition");
        assert!(incoming_options.equalizer_enabled);
        assert_eq!(incoming_eq.role, EqTransitionRole::Incoming);
        assert_eq!(incoming_eq.id, incoming.playback_id.get());
        assert!(runtime.equalizer_schedules().is_empty());

        runtime.set_position(first.playback_id, duration);
        playback
            .transition(guild_id, first.session_id, first.playback_id)
            .await;

        let schedules = runtime.equalizer_schedules();
        assert_eq!(schedules.len(), 1);
        let (scheduled_on, outgoing_eq) = schedules[0];
        assert_eq!(scheduled_on, first.playback_id);
        assert_eq!(outgoing_eq.role, EqTransitionRole::Outgoing);
        assert_eq!(outgoing_eq.id, incoming_eq.id);
        assert_eq!(outgoing_eq.duration, incoming_eq.duration);
    }

    #[tokio::test]
    async fn disabling_automix_cancels_scheduled_eq_on_both_tracks() {
        let guild_id = GuildKey::new(127);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        runtime.analyze_with("first", beat_analysis(duration, 120.0));
        runtime.analyze_with("second", beat_analysis(duration, 120.0));
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();
        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        let incoming = runtime.played()[1].clone();
        runtime.set_position(first.playback_id, duration);
        let transition = {
            let playback = playback.clone();
            let first = first.clone();
            tokio::spawn(async move {
                playback
                    .transition(guild_id, first.session_id, first.playback_id)
                    .await;
            })
        };
        timeout(Duration::from_secs(2), async {
            while runtime.equalizer_schedules().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("outgoing EQ was not scheduled");
        let id = runtime.equalizer_schedules()[0].1.id;

        assert_eq!(playback.toggle_automix(guild_id).await, Some(false));

        let cancellations = runtime.equalizer_cancellations();
        assert!(cancellations.contains(&(first.playback_id, id)));
        assert!(cancellations.contains(&(incoming.playback_id, id)));
        transition.abort();
    }

    #[tokio::test]
    async fn automix_retries_without_tempo_dsp_when_stretched_prepare_fails() {
        let guild_id = GuildKey::new(123);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        let analysis = |bpm, first_beat| {
            let mut analysis = beat_analysis(duration, bpm);
            analysis.first_beat = Some(first_beat);
            analysis.first_downbeat = None;
            analysis.downbeat_confidence = 0.0;
            let beat_interval = Duration::from_secs_f64(60.0 / f64::from(bpm));
            let mut marker = first_beat;
            while marker <= duration {
                analysis.beat_markers.push(marker);
                marker += beat_interval;
            }
            analysis.beat_marker_confidences = vec![1.0; analysis.beat_markers.len()];
            analysis
        };
        let outgoing_analysis = analysis(120.0, Duration::ZERO);
        let incoming_analysis = analysis(124.0, Duration::from_millis(50));
        let native_fallback =
            wotoha_core::automix::plan_guarded_non_beatmatched_transition_with_base_gains(
                &outgoing_analysis,
                &incoming_analysis,
                &automix_config(Duration::from_secs(8)),
                1.0,
                1.0,
            );
        assert_eq!(native_fallback.plan.kind, TransitionKind::Crossfade);
        assert_eq!(native_fallback.plan.incoming_start, Duration::ZERO);
        runtime.analyze_with("first", outgoing_analysis);
        runtime.analyze_with("second", incoming_analysis);
        runtime.fail_play_for("second", TestRuntimeError::new("DSP unavailable"));
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();
        first
            .events
            .send(PlaybackRuntimeEvent::TransitionPrefetchDue {
                guild_id,
                session_id: first.session_id,
                playback_id: first.playback_id,
            })
            .unwrap();
        runtime.wait_for_play_count(2).await;

        let attempts = runtime
            .start_options()
            .into_iter()
            .filter(|(key, _)| key == "second")
            .map(|(_, options)| options)
            .collect::<Vec<_>>();
        assert_eq!(attempts.len(), 2);
        assert!(attempts[0].tempo_envelope.is_some());
        assert!(attempts[0].equalizer_transition.is_some());
        assert_eq!(attempts[0].source_start, Duration::from_millis(50));
        assert_eq!(
            attempts[0].transition_after,
            Some(Duration::from_millis(500))
        );
        assert!(attempts[1].tempo_envelope.is_none());
        assert!(attempts[1].equalizer_transition.is_none());
        assert_eq!(attempts[1].source_start, Duration::ZERO);
        assert_eq!(
            attempts[1].transition_after,
            Some(Duration::from_millis(500))
        );
    }

    #[tokio::test]
    async fn automix_applies_beat_start_during_prepare_without_handle_seek() {
        let guild_id = GuildKey::new(124);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(30);
        let analysis = |first_beat| {
            let mut analysis = TrackAnalysis {
                duration,
                audible_start: Duration::ZERO,
                audible_end: duration,
                intro_end: None,
                intro_confidence: 0.0,
                outro_start: None,
                outro_confidence: 0.0,
                vocal_activity: vec![0; duration.as_secs() as usize * 4],
                vocal_activity_confidences: vec![u8::MAX; duration.as_secs() as usize * 4],
                vocal_activity_rate: 4,
                energy_profile: Vec::new(),
                energy_profile_rate: 0,
                bpm: Some(120.0),
                beat_confidence: 1.0,
                first_beat: Some(first_beat),
                beat_markers: Vec::new(),
                beat_marker_confidences: Vec::new(),
                first_downbeat: None,
                downbeat_confidence: 0.0,
                musical_key: None,
                rms_dbfs: None,
                sample_peak_dbfs: None,
                integrated_lufs: None,
                true_peak_dbtp: None,
            };
            let mut marker = first_beat;
            while marker <= duration {
                analysis.beat_markers.push(marker);
                marker += Duration::from_millis(500);
            }
            analysis.beat_marker_confidences = vec![1.0; analysis.beat_markers.len()];
            analysis
        };
        runtime.analyze_with("first", analysis(Duration::ZERO));
        runtime.analyze_with("second", analysis(Duration::from_millis(50)));
        let guarded = wotoha_core::automix::plan_guarded_transition(
            &analysis(Duration::ZERO),
            &analysis(Duration::from_millis(50)),
            &automix_config(Duration::from_secs(8)),
        );
        assert_eq!(guarded.plan.kind, TransitionKind::BeatMatched);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        tokio::task::yield_now().await;
        let first = runtime.played()[0].clone();

        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;

        let options = runtime
            .start_options()
            .into_iter()
            .find(|(key, _)| key == "second")
            .expect("second track options")
            .1;
        assert_eq!(options.source_start, Duration::from_millis(50));
        assert!(options.tempo_envelope.is_none());
        assert!(runtime.seeks().is_empty());
    }

    #[tokio::test]
    async fn enabling_automix_mid_track_rearms_the_current_transition() {
        let guild_id = GuildKey::new(125);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let duration = Duration::from_secs(1);
        let analysis = TrackAnalysis {
            duration,
            audible_start: Duration::ZERO,
            audible_end: duration,
            intro_end: None,
            intro_confidence: 0.0,
            outro_start: None,
            outro_confidence: 0.0,
            vocal_activity: Vec::new(),
            vocal_activity_confidences: Vec::new(),
            vocal_activity_rate: 0,
            energy_profile: Vec::new(),
            energy_profile_rate: 0,
            bpm: Some(120.0),
            beat_confidence: 1.0,
            first_beat: Some(Duration::ZERO),
            beat_markers: Vec::new(),
            beat_marker_confidences: Vec::new(),
            first_downbeat: None,
            downbeat_confidence: 0.0,
            musical_key: None,
            rms_dbfs: None,
            sample_peak_dbfs: None,
            integrated_lufs: None,
            true_peak_dbtp: None,
        };
        runtime.analyze_with("first", analysis.clone());
        runtime.analyze_with("second", analysis);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(200)),
        );
        for key in ["first", "second"] {
            media.resolve_with(key, Ok(track_request_with_duration(key, Some(duration))));
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        let first = runtime.played()[0].clone();
        assert_eq!(playback.toggle_automix(guild_id).await, Some(false));
        runtime.set_position(first.playback_id, Duration::from_millis(600));

        assert_eq!(playback.toggle_automix(guild_id).await, Some(true));
        runtime.wait_for_play_count(2).await;
        let second = runtime.played()[1].clone();
        timeout(Duration::from_secs(2), async {
            while !runtime.resumed().contains(&second.playback_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("mid-track AutoMix transition did not start");

        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(preview.current().unwrap().metadata.title.as_ref(), "second");
    }

    #[tokio::test]
    async fn enabling_automix_mid_track_uses_analyzed_audible_end_for_rearm() {
        let guild_id = GuildKey::new(128);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let metadata_duration = Duration::from_secs(200);
        let audible_end = Duration::from_secs(100);
        let mut analysis = beat_analysis(metadata_duration, 120.0);
        analysis.audible_end = audible_end;
        runtime.analyze_with("first", analysis.clone());
        runtime.analyze_with("second", analysis);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(
                key,
                Ok(track_request_with_duration(key, Some(metadata_duration))),
            );
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        runtime.wait_for_analysis_count(2).await;
        let first = runtime.played()[0].clone();
        assert_eq!(playback.toggle_automix(guild_id).await, Some(false));
        runtime.set_position(first.playback_id, Duration::from_millis(91_900));

        assert_eq!(playback.toggle_automix(guild_id).await, Some(true));
        runtime.wait_for_play_count(2).await;
        let second = runtime.played()[1].clone();
        timeout(Duration::from_secs(2), async {
            while !runtime.resumed().contains(&second.playback_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("analyzed audible end did not rearm the current AutoMix transition");
    }

    #[tokio::test]
    async fn late_current_analysis_rearms_inside_the_audible_prefetch_window() {
        let guild_id = GuildKey::new(137);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let release = runtime.block_analysis("first");
        let metadata_duration = Duration::from_secs(200);
        let audible_end = Duration::from_secs(100);
        let mut analysis = beat_analysis(metadata_duration, 120.0);
        analysis.audible_end = audible_end;
        runtime.analyze_with("first", analysis.clone());
        runtime.analyze_with("second", analysis);
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_secs(8)),
        );
        for key in ["first", "second"] {
            media.resolve_with(
                key,
                Ok(track_request_with_duration(key, Some(metadata_duration))),
            );
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        let first = runtime.played()[0].clone();
        timeout(Duration::from_secs(2), async {
            while !runtime.analysis_calls().iter().any(|key| key == "first") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("current analysis did not start");
        runtime.set_position(first.playback_id, Duration::from_millis(91_900));
        release.send(()).expect("analysis blocker release failed");

        runtime.wait_for_play_count(2).await;
        let second = runtime.played()[1].clone();
        timeout(Duration::from_secs(2), async {
            while !runtime.resumed().contains(&second.playback_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("late current analysis did not rearm AutoMix");
        assert_eq!(runtime.played().len(), 2);
    }

    #[tokio::test]
    async fn automix_start_failure_preserves_current_and_queue() {
        let guild_id = GuildKey::new(13);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(20)),
        );
        media.resolve_with(
            "first",
            Ok(track_request_with_duration(
                "first",
                Some(Duration::from_secs(1)),
            )),
        );
        media.resolve_with(
            "second",
            Ok(track_request_with_duration(
                "second",
                Some(Duration::from_secs(1)),
            )),
        );
        runtime.fail_play_for("second", TestRuntimeError::new("unplayable"));

        playback.enqueue_impl(guild_id, "first").await.unwrap();
        playback.enqueue_impl(guild_id, "second").await.unwrap();
        let first = runtime.played()[0].clone();
        first
            .events
            .send(PlaybackRuntimeEvent::TransitionPrefetchDue {
                guild_id,
                session_id: first.session_id,
                playback_id: first.playback_id,
            })
            .unwrap();
        media.wait_for_prepare_count(2).await;
        tokio::task::yield_now().await;

        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(preview.current().unwrap().metadata.title.as_ref(), "first");
        assert_eq!(preview.upcoming()[0].metadata.title.as_ref(), "second");
        assert_eq!(runtime.played().len(), 1);
        assert!(runtime.stopped().is_empty());
    }

    #[tokio::test]
    async fn duplicate_automix_transition_and_retired_end_do_not_advance_twice() {
        let guild_id = GuildKey::new(14);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(200)),
        );
        for key in ["first", "second", "third"] {
            media.resolve_with(
                key,
                Ok(track_request_with_duration(
                    key,
                    Some(Duration::from_secs(1)),
                )),
            );
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }

        let first = runtime.played()[0].clone();
        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        playback
            .transition(guild_id, first.session_id, first.playback_id)
            .await;
        playback
            .transition(guild_id, first.session_id, first.playback_id)
            .await;
        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Completed,
            )
            .await;

        let played = runtime.played();
        assert_eq!(played.len(), 2);
        assert_eq!(played[0].key, "first");
        assert_eq!(played[1].key, "second");
        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(preview.current().unwrap().metadata.title.as_ref(), "second");
        assert_eq!(preview.upcoming().len(), 1);
        assert_eq!(preview.upcoming()[0].metadata.title.as_ref(), "third");
    }

    #[tokio::test]
    async fn skip_during_automix_overlap_stops_both_tracks_and_advances_once() {
        let guild_id = GuildKey::new(15);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(200)),
        );
        for key in ["first", "second", "third"] {
            media.resolve_with(
                key,
                Ok(track_request_with_duration(
                    key,
                    Some(Duration::from_secs(1)),
                )),
            );
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }

        let first = runtime.played()[0].clone();
        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        playback
            .transition(guild_id, first.session_id, first.playback_id)
            .await;
        let second = runtime.played()[1].clone();

        assert_eq!(playback.skip(guild_id).await, Some(false));
        let stopped = runtime.stopped();
        assert!(stopped.contains(&first.playback_id));
        assert!(stopped.contains(&second.playback_id));

        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Stopped,
            )
            .await;
        playback
            .advance(
                guild_id,
                second.session_id,
                second.playback_id,
                TrackEndReason::Stopped,
            )
            .await;
        playback
            .advance(
                guild_id,
                second.session_id,
                second.playback_id,
                TrackEndReason::Stopped,
            )
            .await;

        let played = runtime.played();
        assert_eq!(played.len(), 3);
        assert_eq!(played[2].key, "third");
        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(preview.current().unwrap().metadata.title.as_ref(), "third");
        assert_eq!(preview.total_queued(), 0);
    }

    #[tokio::test]
    async fn disconnect_during_automix_overlap_stops_both_tracks_and_ignores_stale_events() {
        let guild_id = GuildKey::new(16);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(200)),
        );
        for key in ["first", "second", "third"] {
            media.resolve_with(
                key,
                Ok(track_request_with_duration(
                    key,
                    Some(Duration::from_secs(1)),
                )),
            );
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }

        let first = runtime.played()[0].clone();
        playback
            .prefetch_transition(guild_id, first.session_id, first.playback_id)
            .await;
        playback
            .transition(guild_id, first.session_id, first.playback_id)
            .await;
        let second = runtime.played()[1].clone();

        playback.disconnect_guild(guild_id).await;
        let stopped = runtime.stopped();
        assert!(stopped.contains(&first.playback_id));
        assert!(stopped.contains(&second.playback_id));
        assert_eq!(runtime.disconnects(), vec![guild_id]);
        assert!(playback.queue_preview(guild_id, 8).is_none());

        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Stopped,
            )
            .await;
        playback
            .advance(
                guild_id,
                second.session_id,
                second.playback_id,
                TrackEndReason::Stopped,
            )
            .await;

        assert_eq!(runtime.played().len(), 2);
        assert!(playback.queue_preview(guild_id, 8).is_none());
    }

    #[tokio::test]
    async fn disconnect_while_automix_prepare_is_blocked_prevents_incoming_track() {
        let guild_id = GuildKey::new(17);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(200)),
        );
        media.resolve_with(
            "first",
            Ok(track_request_with_duration(
                "first",
                Some(Duration::from_secs(1)),
            )),
        );
        media.resolve_with(
            "second",
            Ok(track_request_with_duration(
                "second",
                Some(Duration::from_secs(1)),
            )),
        );

        playback.enqueue_impl(guild_id, "first").await.unwrap();
        playback.enqueue_impl(guild_id, "second").await.unwrap();
        let first = runtime.played()[0].clone();
        let prepare_release = media.block_prepare("second");
        let transition = {
            let playback = playback.clone();
            tokio::spawn(async move {
                playback
                    .prefetch_transition(guild_id, first.session_id, first.playback_id)
                    .await;
            })
        };
        media.wait_for_prepare_count(2).await;

        timeout(
            Duration::from_millis(100),
            playback.disconnect_guild(guild_id),
        )
        .await
        .expect("disconnect should not wait for blocked AutoMix prepare");
        prepare_release
            .send(Ok(track_request_with_duration(
                "second",
                Some(Duration::from_secs(1)),
            )))
            .expect("prepare receiver dropped");
        timeout(Duration::from_secs(1), transition)
            .await
            .expect("transition did not return")
            .expect("transition task panicked");

        assert_eq!(runtime.played().len(), 1);
        assert!(runtime.stopped().contains(&first.playback_id));
        assert_eq!(runtime.disconnects(), vec![guild_id]);
        assert!(playback.queue_preview(guild_id, 8).is_none());
    }

    #[tokio::test]
    async fn late_prefetch_is_discarded_after_transition_deadline() {
        let guild_id = GuildKey::new(19);
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new_with_automix(
            media.clone(),
            runtime.clone(),
            automix_config(Duration::from_millis(20)),
        );
        for key in ["first", "second"] {
            media.resolve_with(
                key,
                Ok(track_request_with_duration(
                    key,
                    Some(Duration::from_secs(1)),
                )),
            );
            playback.enqueue_impl(guild_id, key).await.unwrap();
        }
        let first = runtime.played()[0].clone();
        let prepare_release = media.block_prepare("second");
        let prefetch = {
            let playback = playback.clone();
            tokio::spawn(async move {
                playback
                    .prefetch_transition(guild_id, first.session_id, first.playback_id)
                    .await
            })
        };
        media.wait_for_prepare_count(2).await;

        playback
            .transition(guild_id, first.session_id, first.playback_id)
            .await;
        prepare_release
            .send(Ok(track_request_with_duration(
                "second",
                Some(Duration::from_secs(1)),
            )))
            .unwrap();
        prefetch.await.unwrap();

        assert_eq!(runtime.played().len(), 1);
        let preview = playback.queue_preview(guild_id, 8).unwrap();
        assert_eq!(preview.current().unwrap().metadata.title.as_ref(), "first");
        assert_eq!(preview.upcoming()[0].metadata.title.as_ref(), "second");
    }

    #[tokio::test]
    async fn restart_snapshot_restores_current_queue_and_loop_mode() {
        let guild_id = GuildKey::new(20);
        let source_media = MockMedia::default();
        let source = PlaybackCoordinator::new(source_media.clone(), MockRuntime::default());
        source_media.resolve_with("first", Ok(track_request("first")));
        source_media.resolve_with("second", Ok(track_request("second")));
        source.enqueue_impl(guild_id, "first").await.unwrap();
        source.enqueue_impl(guild_id, "second").await.unwrap();
        assert_eq!(source.toggle_loop(guild_id).await, Some(true));
        let snapshot = source.restart_snapshot(guild_id).await.unwrap();

        let restored_media = MockMedia::default();
        restored_media.resolve_with(
            &snapshot.current_source_url,
            Ok(track_request("restored-first")),
        );
        restored_media.resolve_with(
            &snapshot.queued_source_urls[0],
            Ok(track_request("restored-second")),
        );
        let restored = PlaybackCoordinator::new(restored_media, MockRuntime::default());
        assert!(restored.restore_restart_snapshot(guild_id, snapshot).await);

        let preview = restored.queue_preview(guild_id, 8).unwrap();
        assert_eq!(
            preview.current().unwrap().metadata.title.as_ref(),
            "restored-first"
        );
        assert_eq!(
            preview.upcoming()[0].metadata.title.as_ref(),
            "restored-second"
        );
        assert_eq!(restored.toggle_loop(guild_id).await, Some(false));
    }

    #[tokio::test]
    async fn restored_youtube_position_is_active_before_playback_and_survives_a_second_restart() {
        let guild_id = GuildKey::new(204);
        let source_url = "https://www.youtube.com/watch?v=resume-position";
        let source_media = MockMedia::default();
        let source_runtime = MockRuntime::default();
        source_media.resolve_with(
            source_url,
            Ok(youtube_track_request(source_url, "resume-position")),
        );
        let source = PlaybackCoordinator::new(source_media, source_runtime.clone());
        source.enqueue_impl(guild_id, source_url).await.unwrap();
        source_runtime.set_position(
            source_runtime.played()[0].playback_id,
            Duration::from_secs(47),
        );
        let snapshot = source.restart_snapshot(guild_id).await.unwrap();
        assert_eq!(snapshot.position, Duration::from_secs(47));

        let restored_media = MockMedia::default();
        restored_media.resolve_with(
            &snapshot.current_source_url,
            Ok(youtube_track_request(
                &snapshot.current_source_url,
                "resume-position",
            )),
        );
        let restored_runtime = MockRuntime::default();
        let restored = PlaybackCoordinator::new(restored_media, restored_runtime.clone());
        assert!(restored.restore_restart_snapshot(guild_id, snapshot).await);
        let options = restored_runtime.start_options();
        assert_eq!(options[0].1.source_start, Duration::from_secs(47));
        assert!(options[0].1.seek_container_before_playback);
        assert!(restored_runtime.seeks().is_empty());
        let second_snapshot = restored.restart_snapshot(guild_id).await.unwrap();
        assert_eq!(second_snapshot.position, Duration::from_secs(47));

        let second_media = MockMedia::default();
        second_media.resolve_with(
            &second_snapshot.current_source_url,
            Ok(youtube_track_request(
                &second_snapshot.current_source_url,
                "resume-position",
            )),
        );
        let second_runtime = MockRuntime::default();
        let second_restore = PlaybackCoordinator::new(second_media, second_runtime.clone());
        assert!(
            second_restore
                .restore_restart_snapshot(guild_id, second_snapshot)
                .await
        );
        assert_eq!(
            second_runtime.start_options()[0].1.source_start,
            Duration::from_secs(47)
        );
        assert!(second_runtime.seeks().is_empty());
    }

    #[tokio::test]
    async fn restored_youtube_loop_restarts_at_the_beginning() {
        let guild_id = GuildKey::new(205);
        let source_url = "https://www.youtube.com/watch?v=loop-position";
        let media = MockMedia::default();
        media.resolve_with(
            source_url,
            Ok(youtube_track_request(source_url, "loop-position")),
        );
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        let snapshot = PlaybackRestartSnapshot {
            current_source_url: source_url.to_owned(),
            queued_source_urls: Vec::new(),
            position: Duration::from_secs(31),
            looping: true,
            shuffle_enabled: false,
            automix_enabled: false,
        };
        assert!(playback.restore_restart_snapshot(guild_id, snapshot).await);
        let first = runtime.played()[0].clone();
        playback
            .advance(
                guild_id,
                first.session_id,
                first.playback_id,
                TrackEndReason::Completed,
            )
            .await;
        let options = runtime.start_options();
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].1.source_start, Duration::from_secs(31));
        assert_eq!(options[1].1.source_start, Duration::ZERO);
        assert!(!options[1].1.seek_container_before_playback);
    }

    #[tokio::test]
    async fn restored_youtube_retry_keeps_the_saved_position() {
        let guild_id = GuildKey::new(206);
        let source_url = "https://www.youtube.com/watch?v=retry-position";
        let media = MockMedia::default();
        media.resolve_with(
            source_url,
            Ok(youtube_track_request(source_url, "retry-position")),
        );
        let mut fresh = youtube_track_request(source_url, "retry-position");
        fresh.prepared = PreparedSource::http_with_range_mode(
            "https://video.example.invalid/retry-position-fresh?sig=hidden",
            Vec::new(),
            Some(1_000),
            Some(128),
            wotoha_core::PreparedRangeMode::QueryParam,
            None,
        );
        media.fresh_with("retry-position", Ok(fresh));
        let runtime = MockRuntime::default();
        runtime.fail_play_for(
            "retry-position",
            TestRuntimeError::retryable("temporary 403"),
        );
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        assert!(
            playback
                .restore_restart_snapshot(
                    guild_id,
                    PlaybackRestartSnapshot {
                        current_source_url: source_url.to_owned(),
                        queued_source_urls: Vec::new(),
                        position: Duration::from_secs(52),
                        looping: false,
                        shuffle_enabled: false,
                        automix_enabled: false,
                    },
                )
                .await
        );
        let options = runtime.start_options();
        assert_eq!(options.len(), 2);
        assert!(options.iter().all(|(_, options)| {
            options.source_start == Duration::from_secs(52)
                && options.seek_container_before_playback
        }));
    }

    #[tokio::test]
    async fn failed_restored_seek_falls_back_to_start_and_preserves_the_queue() {
        let guild_id = GuildKey::new(207);
        let youtube_url = "https://www.youtube.com/watch?v=fallback-position";
        let next_url = "https://example.invalid/next";
        let media = MockMedia::default();
        media.resolve_with(
            youtube_url,
            Ok(youtube_track_request(youtube_url, "fallback-position")),
        );
        media.resolve_with(next_url, Ok(track_request("fallback-next")));
        let runtime = MockRuntime::default();
        runtime.fail_play_for(
            "fallback-position",
            TestRuntimeError::restored_start("seek open failed"),
        );
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        assert!(
            playback
                .restore_restart_snapshot(
                    guild_id,
                    PlaybackRestartSnapshot {
                        current_source_url: youtube_url.to_owned(),
                        queued_source_urls: vec![next_url.to_owned()],
                        position: Duration::from_secs(61),
                        looping: false,
                        shuffle_enabled: false,
                        automix_enabled: false,
                    },
                )
                .await
        );
        let options = runtime.start_options();
        assert_eq!(options[0].1.source_start, Duration::from_secs(61));
        assert_eq!(options[1].1.source_start, Duration::ZERO);
        assert!(!options[1].1.seek_container_before_playback);
        assert_eq!(
            playback.queue_preview(guild_id, 8).unwrap().total_queued(),
            1
        );
    }

    #[tokio::test]
    async fn unrelated_prepare_error_does_not_repeat_the_restore_resolve_cycle() {
        let guild_id = GuildKey::new(214);
        let request = youtube_track_request(
            "https://www.youtube.com/watch?v=prepare-error",
            "prepare-error",
        );
        let media = MockMedia::default();
        let prepare_release = media.block_prepare("prepare-error");
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone());
        let session_id = playback.get_or_create_session(guild_id).id;
        let playback_for_task = playback.clone();
        let play = tokio::spawn(async move {
            playback_for_task
                .play_request(
                    guild_id,
                    session_id,
                    &request,
                    PlayRequestOptions {
                        initial_gain: 1.0,
                        enqueue_type_override: None,
                        source_start: Some(Duration::from_secs(20)),
                    },
                    &CancellationToken::new(),
                )
                .await
        });
        media.wait_for_prepare_count(1).await;
        prepare_release
            .send(Err(TestMediaError::new("prepare unavailable")))
            .expect("prepare error receiver dropped");

        assert!(matches!(
            play.await.unwrap(),
            Err(PlaybackError::Resolve(_))
        ));
        assert_eq!(media.prepared_keys(), vec!["prepare-error"]);
        assert_eq!(media.fresh_call_count(), 0);
        assert!(runtime.played().is_empty());
    }

    #[tokio::test]
    async fn saved_youtube_position_at_duration_starts_from_the_beginning() {
        let guild_id = GuildKey::new(210);
        let source_url = "https://www.youtube.com/watch?v=finished-position";
        let media = MockMedia::default();
        media.resolve_with(
            source_url,
            Ok(youtube_track_request(source_url, "finished-position")),
        );
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        assert!(
            playback
                .restore_restart_snapshot(
                    guild_id,
                    PlaybackRestartSnapshot {
                        current_source_url: source_url.to_owned(),
                        queued_source_urls: Vec::new(),
                        position: Duration::from_secs(300),
                        looping: false,
                        shuffle_enabled: false,
                        automix_enabled: false,
                    },
                )
                .await
        );
        assert_eq!(runtime.start_options()[0].1.source_start, Duration::ZERO);
        assert!(!runtime.start_options()[0].1.seek_container_before_playback);
    }

    #[tokio::test]
    async fn restored_upload_keeps_its_seekable_header_position() {
        let guild_id = GuildKey::new(211);
        let source_url = "https://cdn.discordapp.com/attachments/1/2/upload.mp3";
        let mut request = track_request_with_duration("upload", Some(Duration::from_secs(300)));
        request.provider_id = Arc::from("discord");
        request.source_url = Arc::from(source_url);
        request.prepared = PreparedSource::http_with_range_mode(
            "https://cdn.discordapp.com/attachments/1/2/upload.mp3?sig=hidden",
            Vec::new(),
            Some(1_000),
            Some(128),
            wotoha_core::PreparedRangeMode::SeekableHeader,
            None,
        );
        let media = MockMedia::default();
        media.resolve_with(source_url, Ok(request));
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        assert!(
            playback
                .restore_restart_snapshot(
                    guild_id,
                    PlaybackRestartSnapshot {
                        current_source_url: source_url.to_owned(),
                        queued_source_urls: Vec::new(),
                        position: Duration::from_secs(45),
                        looping: false,
                        shuffle_enabled: false,
                        automix_enabled: false,
                    },
                )
                .await
        );
        assert_eq!(
            runtime.start_options()[0].1.source_start,
            Duration::from_secs(45)
        );
        assert!(runtime.seeks().is_empty());
    }

    #[tokio::test]
    async fn non_seekable_provider_restores_from_the_beginning() {
        let guild_id = GuildKey::new(208);
        let source_url = "https://soundcloud.com/example/track";
        let mut request = track_request("non-seekable");
        request.provider_id = Arc::from("soundcloud");
        request.source_url = Arc::from(source_url);
        let media = MockMedia::default();
        media.resolve_with(source_url, Ok(request));
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media, runtime.clone());
        assert!(
            playback
                .restore_restart_snapshot(
                    guild_id,
                    PlaybackRestartSnapshot {
                        current_source_url: source_url.to_owned(),
                        queued_source_urls: Vec::new(),
                        position: Duration::from_secs(45),
                        looping: false,
                        shuffle_enabled: false,
                        automix_enabled: false,
                    },
                )
                .await
        );
        assert_eq!(runtime.start_options()[0].1.source_start, Duration::ZERO);
        assert!(!runtime.start_options()[0].1.seek_container_before_playback);
        assert!(runtime.seeks().is_empty());
    }

    #[tokio::test]
    async fn telemetry_end_before_start_is_closed_once_and_cancelled_starts_leave_no_state() {
        static NEXT_PATH: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wotoha-telemetry-race-{}-{}.sqlite3",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ));
        let recorder = TelemetryRecorder::open(&path).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let history = Arc::new(SessionHistory::open(
            SessionHistoryConfig::new(
                "http://127.0.0.1:1",
                "history-test-token-0123456789abcdef",
                "http://127.0.0.1:1",
            )
            .unwrap(),
            directory.path().join("session-history.json"),
        ));
        let playback = PlaybackCoordinator::new(MockMedia::default(), MockRuntime::default())
            .with_telemetry(recorder.clone())
            .with_session_history(history.clone());
        let guild_id = GuildKey::new(209);
        let session_id = playback.get_or_create_session(guild_id).id;
        let request = track_request("telemetry-race");
        let playback_id = PlaybackId::new(1);

        playback.begin_telemetry_start(guild_id, session_id, playback_id);
        playback.finish_telemetry(guild_id, playback_id, "skipped");
        playback.finish_telemetry(guild_id, playback_id, "stopped");
        assert!(matches!(
            playback
                .inner
                .telemetry_playback
                .lock()
                .get(&(guild_id, playback_id)),
            Some(TelemetryPlaybackState::Pending {
                session_id: pending_session_id,
                end_reason: Some("skipped"),
            }) if *pending_session_id == session_id
        ));
        playback.start_telemetry(guild_id, session_id, playback_id, &request, None);
        assert!(playback.inner.telemetry_playback.lock().is_empty());
        let summary = history.active_panel_summary(guild_id.get()).unwrap();
        assert_eq!(summary.play_count, 1);
        assert!(!summary.session_ended);

        let never_started = PlaybackId::new(2);
        playback.begin_telemetry_start(guild_id, session_id, never_started);
        playback.cancel_telemetry_start(guild_id, never_started);
        assert!(playback.inner.telemetry_playback.lock().is_empty());

        let disconnected = PlaybackId::new(3);
        playback.begin_telemetry_start(guild_id, session_id, disconnected);
        playback.clear_guild_telemetry(guild_id, session_id, "disconnected");
        assert!(playback.inner.telemetry_playback.lock().is_empty());
        playback.start_telemetry(guild_id, session_id, disconnected, &request, None);
        assert!(history.active_panel_summary(guild_id.get()).is_none());

        history.flush().await.unwrap();
        recorder.interrupt_all();
    }

    #[tokio::test]
    async fn session_history_works_with_telemetry_off_and_collapses_loop_replays() {
        let directory = tempfile::tempdir().unwrap();
        let history = Arc::new(SessionHistory::open(
            SessionHistoryConfig::new(
                "http://127.0.0.1:1",
                "history-test-token-0123456789abcdef",
                "http://127.0.0.1:1",
            )
            .unwrap(),
            directory.path().join("session-history.json"),
        ));
        let playback = PlaybackCoordinator::new(MockMedia::default(), MockRuntime::default())
            .with_session_history(history.clone());
        let guild_id = GuildKey::new(213);
        let session_id = playback.get_or_create_session(guild_id).id;
        let request = track_request("history-loop");

        let first = PlaybackId::new(20);
        playback.begin_telemetry_start(guild_id, session_id, first);
        playback.start_telemetry(guild_id, session_id, first, &request, None);
        playback.finish_telemetry(guild_id, first, "skipped");

        let repeated = PlaybackId::new(21);
        playback.begin_telemetry_start(guild_id, session_id, repeated);
        playback.start_telemetry(guild_id, session_id, repeated, &request, Some("loop"));
        playback.finish_telemetry(guild_id, repeated, "completed");
        let history_session_id = history
            .active_panel_summary(guild_id.get())
            .unwrap()
            .session_id;
        history.end_session(guild_id.get(), session_id);

        let summary = history
            .panel_summary_for_session(&history_session_id)
            .unwrap();
        assert_eq!(summary.play_count, 2);
        assert!(summary.public_url.is_none());
        assert!(playback.inner.telemetry_playback.lock().is_empty());
        history.flush().await.unwrap();
    }

    #[tokio::test]
    async fn coordinator_uploads_idle_revision_after_queue_end_and_skip_last_track() {
        async fn wait_for_started_track(
            history: &SessionHistory,
            guild_id: u64,
        ) -> wotoha_telemetry::HistoryPanelSummary {
            timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(summary) = history.active_panel_summary(guild_id)
                        && summary.play_count > 0
                    {
                        return summary;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("track should be recorded as started")
        }

        async fn wait_for_ended_track(
            history: &SessionHistory,
            guild_id: u64,
        ) -> wotoha_telemetry::HistoryPanelSummary {
            timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(summary) = history.active_panel_summary(guild_id)
                        && summary.total_played_ms > 0
                    {
                        return summary;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("queue should become idle")
        }

        let directory = tempfile::tempdir().unwrap();
        let history = Arc::new(SessionHistory::open(
            SessionHistoryConfig::new(
                "http://127.0.0.1:1",
                "history-test-token-0123456789abcdef",
                "http://127.0.0.1:1",
            )
            .unwrap(),
            directory.path().join("session-history.json"),
        ));
        let media = MockMedia::default();
        let runtime = MockRuntime::default();
        let playback = PlaybackCoordinator::new(media.clone(), runtime.clone())
            .with_session_history(history.clone());

        let ended_guild = GuildKey::new(215);
        media.resolve_with("end-of-queue", Ok(track_request("end-of-queue")));
        playback
            .enqueue_impl(ended_guild, "end-of-queue")
            .await
            .unwrap();
        runtime.wait_for_play_count(1).await;
        wait_for_started_track(&history, ended_guild.get()).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let ended_play = runtime.played()[0].clone();
        playback
            .advance(
                ended_guild,
                ended_play.session_id,
                ended_play.playback_id,
                TrackEndReason::Completed,
            )
            .await;
        playback.finish_telemetry(ended_guild, ended_play.playback_id, "completed");
        let ended_session = wait_for_ended_track(&history, ended_guild.get()).await;
        assert!(!ended_session.session_ended);

        let skipped_guild = GuildKey::new(216);
        media.resolve_with("skip-last", Ok(track_request("skip-last")));
        playback
            .enqueue_impl(skipped_guild, "skip-last")
            .await
            .unwrap();
        runtime.wait_for_play_count(2).await;
        wait_for_started_track(&history, skipped_guild.get()).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(playback.skip(skipped_guild).await, Some(false));
        let skipped_session = wait_for_ended_track(&history, skipped_guild.get()).await;
        assert!(!skipped_session.session_ended);
        history.flush().await.unwrap();
    }

    #[tokio::test]
    async fn session_history_ignores_failed_pending_start_and_tracks_automix_overlap_with_telemetry()
     {
        let directory = tempfile::tempdir().unwrap();
        let history = Arc::new(SessionHistory::open(
            SessionHistoryConfig::new(
                "http://127.0.0.1:1",
                "history-test-token-0123456789abcdef",
                "http://127.0.0.1:1",
            )
            .unwrap(),
            directory.path().join("session-history.json"),
        ));
        let recorder = TelemetryRecorder::open(directory.path().join("telemetry.sqlite3")).unwrap();
        let playback = PlaybackCoordinator::new(MockMedia::default(), MockRuntime::default())
            .with_telemetry(recorder.clone())
            .with_session_history(history.clone());
        let guild_id = GuildKey::new(214);
        let session_id = playback.get_or_create_session(guild_id).id;
        let first_request = track_request("history-automix-a");
        let second_request = track_request("history-automix-b");

        let failed = PlaybackId::new(22);
        playback.begin_telemetry_start(guild_id, session_id, failed);
        playback.cancel_telemetry_start(guild_id, failed);
        assert!(history.active_panel_summary(guild_id.get()).is_none());
        assert!(playback.inner.telemetry_playback.lock().is_empty());

        let outgoing = PlaybackId::new(23);
        let incoming = PlaybackId::new(24);
        playback.begin_telemetry_start(guild_id, session_id, outgoing);
        playback.start_telemetry(guild_id, session_id, outgoing, &first_request, None);
        playback.begin_telemetry_start(guild_id, session_id, incoming);
        playback.start_telemetry(guild_id, session_id, incoming, &second_request, None);
        playback.finish_telemetry(guild_id, outgoing, "replaced");
        playback.finish_telemetry(guild_id, incoming, "completed");
        let history_session_id = history
            .active_panel_summary(guild_id.get())
            .unwrap()
            .session_id;
        history.end_session(guild_id.get(), session_id);

        assert_eq!(
            history
                .panel_summary_for_session(&history_session_id)
                .unwrap()
                .play_count,
            2
        );
        assert!(playback.inner.telemetry_playback.lock().is_empty());
        history.flush().await.unwrap();
        recorder.interrupt_all();
    }

    #[tokio::test]
    async fn start_telemetry_does_not_hold_a_session_map_read_guard() {
        static NEXT_PATH: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wotoha-telemetry-session-guard-{}-{}.sqlite3",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ));
        let recorder = TelemetryRecorder::open(&path).unwrap();
        let playback = PlaybackCoordinator::new(MockMedia::default(), MockRuntime::default())
            .with_telemetry(recorder.clone());
        let guild_id = GuildKey::new(211);
        let session = playback.get_or_create_session(guild_id);
        let session_id = session.id;
        let request = track_request("telemetry-session-guard");
        playback.begin_telemetry_start(guild_id, session_id, PlaybackId::new(12));

        // Hold the request-context shard so start_telemetry is paused after it
        // acquires the session entry. A queued writer then reproduces the old
        // nested DashMap read deadlock when listener ids are collected.
        let context_guard = playback
            .inner
            .request_contexts
            .entry((guild_id, request.request_id))
            .or_insert(super::RequestContext { requested_by: None });
        let starter_playback = playback.clone();
        let (starter_ready, starter_ready_rx) = std::sync::mpsc::channel();
        let (starter_done, starter_done_rx) = std::sync::mpsc::channel();
        let starter = std::thread::spawn(move || {
            starter_ready.send(()).unwrap();
            starter_playback.start_telemetry(
                guild_id,
                session_id,
                PlaybackId::new(12),
                &request,
                None,
            );
            starter_done.send(()).unwrap();
        });
        starter_ready_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("start_telemetry thread did not start");
        std::thread::sleep(Duration::from_millis(25));

        let writer_playback = playback.clone();
        let writer_session = session.clone();
        let (writer_ready, writer_ready_rx) = std::sync::mpsc::channel();
        let (writer_done, writer_done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            writer_ready.send(()).unwrap();
            let entry = writer_playback
                .inner
                .sessions
                .entry(guild_id)
                .or_insert(writer_session);
            drop(entry);
            writer_done.send(()).unwrap();
        });
        writer_ready_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("session writer did not start");
        std::thread::sleep(Duration::from_millis(25));
        drop(context_guard);

        starter_done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("start_telemetry deadlocked behind a waiting session writer");
        writer_done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("session writer did not complete");
        starter.join().unwrap();
        writer.join().unwrap();
        recorder.interrupt_all();
    }

    #[tokio::test]
    async fn clearing_telemetry_for_old_session_keeps_new_history_session() {
        static NEXT_PATH: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wotoha-telemetry-session-clear-{}-{}.sqlite3",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ));
        let recorder = TelemetryRecorder::open(&path).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let history = Arc::new(SessionHistory::open(
            SessionHistoryConfig::new(
                "http://127.0.0.1:1",
                "history-test-token-0123456789abcdef",
                "http://127.0.0.1:1",
            )
            .unwrap(),
            directory.path().join("session-history.json"),
        ));
        let playback = PlaybackCoordinator::new(MockMedia::default(), MockRuntime::default())
            .with_telemetry(recorder.clone())
            .with_session_history(history.clone());
        let guild_id = GuildKey::new(212);
        let old_session_id = playback.get_or_create_session(guild_id).id;
        let request = track_request("telemetry-old-session");
        let old_playback_id = PlaybackId::new(13);
        playback.begin_telemetry_start(guild_id, old_session_id, old_playback_id);
        playback.start_telemetry(guild_id, old_session_id, old_playback_id, &request, None);
        let old_history_session_id = history
            .active_panel_summary(guild_id.get())
            .unwrap()
            .session_id;

        playback.inner.sessions.remove(&guild_id);
        let new_session_id = playback.get_or_create_session(guild_id).id;
        assert_ne!(old_session_id, new_session_id);
        let new_playback_id = PlaybackId::new(14);
        playback.begin_telemetry_start(guild_id, new_session_id, new_playback_id);
        playback.start_telemetry(guild_id, new_session_id, new_playback_id, &request, None);

        playback.clear_guild_telemetry(guild_id, old_session_id, "disconnected");

        {
            let states = playback.inner.telemetry_playback.lock();
            assert!(!states.contains_key(&(guild_id, old_playback_id)));
            assert!(matches!(
                states.get(&(guild_id, new_playback_id)),
                Some(TelemetryPlaybackState::Started {
                    session_id,
                    ..
                }) if *session_id == new_session_id
            ));
        }
        let summary = history.active_panel_summary(guild_id.get()).unwrap();
        assert_eq!(summary.play_count, 1);
        assert!(!summary.session_ended);
        assert_ne!(summary.session_id, old_history_session_id);
        history.flush().await.unwrap();
        recorder.interrupt_all();
    }

    #[tokio::test]
    async fn disconnect_does_not_wait_for_session_operation_lock() {
        let guild_id = GuildKey::new(213);
        let playback = PlaybackCoordinator::new(MockMedia::default(), MockRuntime::default());
        let session = playback.get_or_create_session(guild_id);
        let operation = session.operation.lock().await;

        timeout(
            Duration::from_millis(100),
            playback.disconnect_guild(guild_id),
        )
        .await
        .expect("disconnect must not wait for an in-flight session operation");
        drop(operation);
    }

    #[tokio::test]
    async fn shuffle_state_is_per_guild_and_disconnect_clears_only_that_guild() {
        let guild_a = GuildKey::new(201);
        let guild_b = GuildKey::new(202);
        let media = MockMedia::default();
        media.resolve_with("guild-a", Ok(track_request("guild-a")));
        media.resolve_with("guild-b", Ok(track_request("guild-b")));
        let playback = PlaybackCoordinator::new(media, MockRuntime::default());

        playback.enqueue_impl(guild_a, "guild-a").await.unwrap();
        playback.enqueue_impl(guild_b, "guild-b").await.unwrap();
        assert_eq!(playback.toggle_shuffle(guild_a).await, Some(true));

        assert!(playback.shuffle_enabled(guild_a));
        assert!(!playback.shuffle_enabled(guild_b));

        playback.disconnect_guild(guild_a).await;

        assert!(!playback.shuffle_enabled(guild_a));
        assert!(!playback.shuffle_enabled(guild_b));
        assert!(playback.has_current_track(guild_b));
    }

    #[tokio::test]
    async fn restart_snapshot_preserves_shuffle_mode() {
        let guild_id = GuildKey::new(203);
        let media = MockMedia::default();
        media.resolve_with("current", Ok(track_request("current")));
        let playback = PlaybackCoordinator::new(media, MockRuntime::default());
        playback.enqueue_impl(guild_id, "current").await.unwrap();
        assert_eq!(playback.toggle_shuffle(guild_id).await, Some(true));

        let snapshot = playback.restart_snapshot(guild_id).await.unwrap();

        assert!(snapshot.shuffle_enabled);
    }

    #[tokio::test]
    async fn loop_and_shuffle_mode_toggles_are_mutually_exclusive() {
        let guild_id = GuildKey::new(204);
        let media = MockMedia::default();
        media.resolve_with("current", Ok(track_request("current")));
        let playback = PlaybackCoordinator::new(media, MockRuntime::default());
        playback.enqueue_impl(guild_id, "current").await.unwrap();

        assert_eq!(playback.toggle_shuffle(guild_id).await, Some(true));
        assert!(playback.shuffle_enabled(guild_id));
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        assert!(!playback.shuffle_enabled(guild_id));

        assert_eq!(playback.toggle_shuffle(guild_id).await, Some(true));
        assert!(playback.shuffle_enabled(guild_id));
        assert_eq!(playback.toggle_loop(guild_id).await, Some(true));
        assert!(!playback.shuffle_enabled(guild_id));
    }
}
