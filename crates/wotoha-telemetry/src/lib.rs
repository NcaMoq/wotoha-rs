//! Local playback telemetry, listener aggregation, and a durable SQLite outbox.
//!
//! The recorder is deliberately best-effort from the caller's perspective: all
//! writes are sent to a bounded worker queue with `try_send`, so a full or
//! unhealthy telemetry store cannot stall playback.

pub mod legacy;
mod recap;
mod session_history;
mod store;
mod url;

pub use recap::{generate_guild_recap, generate_user_recap};
pub use session_history::{
    HistoryPanelSummary, SessionHistory, SessionHistoryConfig, is_valid_public_history_origin,
    is_valid_public_history_url,
};
pub use url::{normalize_known_page_url, normalize_page_url};

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::Path,
    sync::{Arc, Weak, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tracing::{error, warn};
use uuid::Uuid;
use wotoha_core::TrackRequest;

pub use legacy::deterministic_source_id;
pub use store::{
    PendingSyncEvent, StoreError, acknowledge_outbox_event, defer_outbox_event, defer_target_event,
    delete_guild_data, delete_user_data, export_jsonl, import_events, mark_target_delivered,
    outbox_batch, outbox_batch_for_target, outbox_count, target_delivery_counts,
};

pub const SCHEMA_VERSION: u32 = 1;
const DEFAULT_QUEUE_CAPACITY: usize = 2048;
const MAX_OVERFLOW_COMMANDS: usize = 4096;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybackRecord {
    pub playback_id: String,
    pub guild_id: String,
    pub source: String,
    pub source_id: Option<String>,
    pub request_source: Option<String>,
    pub request_source_id: Option<String>,
    /// Normalized permanent URL supplied by the requester, when available.
    #[serde(default)]
    pub request_url: Option<String>,
    /// Normalized permanent page URL for the actual media provider.
    #[serde(default)]
    pub source_url: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    /// Externally hosted artwork reference; image bytes are never persisted.
    #[serde(default)]
    pub artwork_url: Option<String>,
    pub duration_ms: Option<i64>,
    pub isrc: Option<String>,
    pub requested_by: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub played_ms: i64,
    pub end_reason: String,
    pub enqueue_type: String,
    /// `runtime_active_monotonic` for live recordings; `legacy_estimate` for logs.
    pub played_ms_quality: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListenerRecord {
    pub user_id: String,
    pub listened_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybackEvent {
    pub schema_version: u32,
    pub event_type: String,
    pub playback: PlaybackRecord,
    pub listeners: Vec<ListenerRecord>,
}

impl PlaybackEvent {
    pub fn new(playback: PlaybackRecord, listeners: Vec<ListenerRecord>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            event_type: "playback.ended".to_owned(),
            playback,
            listeners,
        }
    }
}

/// Metadata passed when a logical playback becomes audible.
#[derive(Clone, Debug)]
pub struct PlaybackStart {
    pub guild_id: String,
    pub source: String,
    pub source_id: Option<String>,
    pub request_source: Option<String>,
    pub request_source_id: Option<String>,
    pub request_url: Option<String>,
    pub source_url: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub artwork_url: Option<String>,
    pub duration_ms: Option<i64>,
    pub isrc: Option<String>,
    pub requested_by: Option<String>,
    pub enqueue_type: String,
}

impl PlaybackStart {
    /// Extract stable identifiers without retaining request or signed stream URLs.
    pub fn from_request(
        guild_id: impl Into<String>,
        request: &TrackRequest,
        requested_by: Option<String>,
        enqueue_type: impl Into<String>,
    ) -> Self {
        let source = request.provider_id.to_ascii_lowercase();
        let source_id = canonical_source_id(&source, &request.canonical_key);
        let (request_source, request_source_id) = source_identity(&request.requested_url);
        let request_url = requested_by
            .as_ref()
            .and_then(|_| normalize_page_url(request.requested_url.as_ref()));
        let source_url = normalize_page_url(request.canonical_url.as_ref());
        Self {
            guild_id: guild_id.into(),
            source,
            source_id,
            request_source,
            request_source_id,
            request_url,
            source_url,
            title: (!request.metadata.title.is_empty()).then(|| request.metadata.title.to_string()),
            artist: (!request.metadata.author.is_empty())
                .then(|| request.metadata.author.to_string()),
            artwork_url: request
                .metadata
                .thumbnail_url
                .as_deref()
                .and_then(safe_artwork_url),
            duration_ms: request
                .metadata
                .duration
                .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64),
            isrc: None,
            requested_by,
            enqueue_type: enqueue_type.into(),
        }
    }
}

pub fn safe_artwork_url(value: &str) -> Option<String> {
    if value.len() > 2048 {
        return None;
    }
    let parsed = ::url::Url::parse(value).ok()?;
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let secretish_query = [
        "token",
        "access_token",
        "refresh_token",
        "oauth_token",
        "client_secret",
        "sig",
        "signature",
        "auth",
        "auth_key",
        "key",
        "secret",
        "credential",
        "policy",
        "jwt",
        "hdnea",
        "expires",
        "exp",
        "download_token",
        "secret_token",
    ];
    if parsed.query_pairs().any(|(key, _)| {
        let key = key.to_ascii_lowercase();
        secretish_query.contains(&key.as_str())
            || key.starts_with("x-amz-")
            || key.starts_with("x-goog-")
            || key.starts_with("x-ms-")
    }) {
        return None;
    }
    Some(parsed.to_string())
}

fn canonical_source_id(source: &str, key: &str) -> Option<String> {
    let prefixes: &[&str] = match source {
        "youtube" => &["youtube:video:"],
        "soundcloud" => &["soundcloud:tracks:"],
        "bandcamp" => &["bandcamp:track:"],
        "twitch" => &["twitch:channel:"],
        "vimeo" => &["vimeo:video:"],
        "niconico" => &["niconico:video:"],
        // Older reconnect snapshots and telemetry rows used x:tweet:.
        "x" => &["x:status:", "x:tweet:"],
        _ => return None,
    };
    prefixes
        .iter()
        .find_map(|prefix| key.strip_prefix(prefix))
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn source_identity(raw_url: &str) -> (Option<String>, Option<String>) {
    let Ok(url) = ::url::Url::parse(raw_url) else {
        return (None, None);
    };
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.");
    let source = match host {
        "youtube.com" | "m.youtube.com" | "youtu.be" | "music.youtube.com" => "youtube",
        "soundcloud.com" | "m.soundcloud.com" => "soundcloud",
        "open.spotify.com" => "spotify",
        "bandcamp.com" => "bandcamp",
        "twitch.tv" | "m.twitch.tv" => "twitch",
        "vimeo.com" | "player.vimeo.com" => "vimeo",
        "nicovideo.jp" => "niconico",
        "x.com" | "twitter.com" => "x",
        "" => return (None, None),
        other => other,
    }
    .to_owned();
    let path = url
        .path_segments()
        .map(|segments| segments.collect::<Vec<_>>())
        .unwrap_or_default();
    let request_id = match source.as_str() {
        "youtube" => url
            .query_pairs()
            .find(|(key, _)| key == "v")
            .map(|(_, value)| value.into_owned())
            .or_else(|| {
                (host == "youtu.be").then(|| path.first().copied().unwrap_or_default().to_owned())
            }),
        "spotify" if path.len() >= 2 && path[0] == "track" => Some(path[1].to_owned()),
        "bandcamp" if path.len() >= 2 && path[0] == "track" => Some(path[1].to_owned()),
        "vimeo" => path
            .iter()
            .find(|segment| !segment.is_empty())
            .map(|id| (*id).to_owned()),
        "niconico" => path
            .iter()
            .find(|segment| segment.starts_with("sm"))
            .map(|id| (*id).to_owned()),
        "x" => path
            .iter()
            .position(|segment| *segment == "status")
            .and_then(|i| path.get(i + 1))
            .map(|id| (*id).to_owned()),
        _ => None,
    }
    .filter(|id| !id.is_empty());
    (Some(source), request_id)
}

#[derive(Clone)]
pub struct TelemetryRecorder {
    inner: Arc<RecorderInner>,
}

struct RecorderInner {
    worker: WorkerIngress,
    tracker: std::sync::Mutex<Tracker>,
}

struct WorkerIngress {
    tx: mpsc::SyncSender<store::WorkerCommand>,
    overflow: Arc<std::sync::Mutex<VecDeque<store::WorkerCommand>>>,
}

#[derive(Default)]
struct Tracker {
    active: HashMap<String, ActivePlayback>,
    listeners_by_guild: HashMap<String, HashSet<String>>,
}

struct ActivePlayback {
    playback: PlaybackRecord,
    last_checkpoint: Instant,
    played_nanos: u128,
    listened_nanos: HashMap<String, u128>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ActiveSnapshot {
    pub(crate) playback: PlaybackRecord,
    pub(crate) checkpoint_at_ms: i64,
    pub(crate) played_nanos: u128,
    pub(crate) listened_nanos: BTreeMap<String, u128>,
}

impl TelemetryRecorder {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_capacity(path, DEFAULT_QUEUE_CAPACITY)
    }

    pub fn open_with_capacity(path: impl AsRef<Path>, capacity: usize) -> Result<Self, StoreError> {
        let (tx, rx) = mpsc::sync_channel(capacity.max(1));
        let (ready_tx, ready_rx) = mpsc::channel();
        let overflow = Arc::new(std::sync::Mutex::new(VecDeque::new()));
        let path = path.as_ref().to_path_buf();
        thread::Builder::new()
            .name("wotoha-telemetry-sqlite".to_owned())
            .spawn({
                let overflow = overflow.clone();
                move || store::run_worker(path, rx, ready_tx, overflow)
            })
            .map_err(StoreError::Io)?;
        ready_rx.recv().map_err(|_| StoreError::WorkerStopped)??;

        let recorder = Self {
            inner: Arc::new(RecorderInner {
                worker: WorkerIngress { tx, overflow },
                tracker: std::sync::Mutex::new(Tracker::default()),
            }),
        };
        Self::start_checkpoint_thread(Arc::downgrade(&recorder.inner));
        Ok(recorder)
    }

    fn start_checkpoint_thread(inner: Weak<RecorderInner>) {
        let _ = thread::Builder::new()
            .name("wotoha-telemetry-checkpoint".to_owned())
            .spawn(move || {
                loop {
                    thread::sleep(CHECKPOINT_INTERVAL);
                    let Some(inner) = inner.upgrade() else {
                        break;
                    };
                    let snapshots = {
                        let Ok(mut tracker) = inner.tracker.lock() else {
                            error!("telemetry tracker mutex poisoned; stopping checkpoint thread");
                            break;
                        };
                        tracker.accrue(Instant::now());
                        tracker.snapshots()
                    };
                    send_best_effort(&inner.worker, store::WorkerCommand::Checkpoint(snapshots));
                }
            });
    }

    /// Start tracking only after the runtime accepted the track for playback.
    pub fn start(&self, start: PlaybackStart, initial_listeners: HashSet<String>) -> String {
        let now = Instant::now();
        let started_at_ms = unix_time_ms();
        let playback_id = format!("{}-{}", start.guild_id, Uuid::new_v4());
        let request_url = start
            .requested_by
            .as_ref()
            .and(start.request_url.as_deref())
            .and_then(normalize_page_url);
        let source_url = start.source_url.as_deref().and_then(normalize_page_url);
        let playback = PlaybackRecord {
            playback_id: playback_id.clone(),
            guild_id: start.guild_id,
            source: start.source,
            source_id: start.source_id,
            request_source: start.request_source,
            request_source_id: start.request_source_id,
            request_url,
            source_url,
            title: start.title,
            artist: start.artist,
            artwork_url: start.artwork_url,
            duration_ms: start.duration_ms,
            isrc: start.isrc,
            requested_by: start.requested_by,
            started_at_ms,
            ended_at_ms: started_at_ms,
            played_ms: 0,
            end_reason: "unknown".to_owned(),
            enqueue_type: start.enqueue_type,
            played_ms_quality: "runtime_active_monotonic".to_owned(),
        };
        let snapshot = {
            let Ok(mut tracker) = self.inner.tracker.lock() else {
                error!("telemetry tracker mutex poisoned; playback start was not recorded");
                return playback_id;
            };
            tracker.accrue(now);
            tracker
                .listeners_by_guild
                .entry(playback.guild_id.clone())
                .or_insert(initial_listeners);
            tracker.active.insert(
                playback_id.clone(),
                ActivePlayback {
                    playback,
                    last_checkpoint: now,
                    played_nanos: 0,
                    listened_nanos: HashMap::new(),
                },
            );
            tracker.snapshots()
        };
        send_best_effort(
            &self.inner.worker,
            store::WorkerCommand::Checkpoint(snapshot),
        );
        playback_id
    }

    /// Replace the listener set from the latest Discord voice-state snapshot.
    pub fn update_listeners(&self, guild_id: impl Into<String>, listeners: HashSet<String>) {
        let guild_id = guild_id.into();
        let snapshots = {
            let Ok(mut tracker) = self.inner.tracker.lock() else {
                error!("telemetry tracker mutex poisoned; listener update was not recorded");
                return;
            };
            tracker.accrue(Instant::now());
            tracker.listeners_by_guild.insert(guild_id, listeners);
            tracker.snapshots()
        };
        send_best_effort(
            &self.inner.worker,
            store::WorkerCommand::Checkpoint(snapshots),
        );
    }

    pub fn finish(&self, playback_id: &str, end_reason: &str) {
        let event = {
            let Ok(mut tracker) = self.inner.tracker.lock() else {
                error!("telemetry tracker mutex poisoned; playback end was not recorded");
                return;
            };
            tracker.accrue(Instant::now());
            tracker.finish(playback_id, end_reason)
        };
        if let Some(event) = event {
            send_best_effort(
                &self.inner.worker,
                store::WorkerCommand::Finalize(Box::new(event)),
            );
        }
    }

    /// Finalize active sessions at shutdown without counting process downtime.
    pub fn interrupt_all(&self) {
        let events = {
            let Ok(mut tracker) = self.inner.tracker.lock() else {
                error!("telemetry tracker mutex poisoned during shutdown");
                return;
            };
            tracker.accrue(Instant::now());
            let ids = tracker.active.keys().cloned().collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|id| tracker.finish(&id, "interrupted"))
                .collect::<Vec<_>>()
        };
        for event in events {
            send_best_effort(
                &self.inner.worker,
                store::WorkerCommand::Finalize(Box::new(event)),
            );
        }
        let (tx, rx) = mpsc::channel();
        if send_best_effort(&self.inner.worker, store::WorkerCommand::Flush(tx)) {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
    }
}

fn send_best_effort(worker: &WorkerIngress, command: store::WorkerCommand) -> bool {
    let Ok(mut overflow) = worker.overflow.lock() else {
        error!("telemetry overflow queue mutex poisoned; dropping an update");
        return false;
    };
    if !overflow.is_empty() {
        return queue_overflow(&mut overflow, command);
    }
    match worker.tx.try_send(command) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(command)) => queue_overflow(&mut overflow, command),
        Err(mpsc::TrySendError::Disconnected(_)) => {
            warn!("telemetry worker is unavailable; dropping a telemetry update");
            false
        }
    }
}

fn queue_overflow(
    overflow: &mut VecDeque<store::WorkerCommand>,
    command: store::WorkerCommand,
) -> bool {
    if overflow.len() < MAX_OVERFLOW_COMMANDS {
        overflow.push_back(command);
        return true;
    }
    if let store::WorkerCommand::Checkpoint(snapshots) = command
        && let Some(existing) = overflow
            .iter_mut()
            .rev()
            .find(|command| matches!(command, store::WorkerCommand::Checkpoint(_)))
    {
        *existing = store::WorkerCommand::Checkpoint(snapshots);
        warn!("telemetry overflow is full; coalesced an older checkpoint");
        return true;
    }
    error!("telemetry overflow is full; dropping a finalization command");
    false
}

impl Tracker {
    fn accrue(&mut self, now: Instant) {
        let mut elapsed_by_playback: HashMap<String, Duration> = HashMap::new();
        for active in self.active.values_mut() {
            let elapsed = now.saturating_duration_since(active.last_checkpoint);
            active.last_checkpoint = now;
            active.played_nanos = active.played_nanos.saturating_add(elapsed.as_nanos());
            elapsed_by_playback.insert(active.playback.playback_id.clone(), elapsed);
        }

        let guild_counts =
            self.active
                .values()
                .fold(HashMap::<String, usize>::new(), |mut counts, active| {
                    *counts.entry(active.playback.guild_id.clone()).or_default() += 1;
                    counts
                });
        for active in self.active.values_mut() {
            let Some(elapsed) = elapsed_by_playback.get(&active.playback.playback_id) else {
                continue;
            };
            let count = guild_counts
                .get(&active.playback.guild_id)
                .copied()
                .unwrap_or(1)
                .max(1) as u128;
            if let Some(listeners) = self.listeners_by_guild.get(&active.playback.guild_id) {
                for user_id in listeners {
                    let listened = active.listened_nanos.entry(user_id.clone()).or_default();
                    *listened = listened.saturating_add(elapsed.as_nanos() / count);
                }
            }
        }
    }

    fn snapshots(&self) -> Vec<ActiveSnapshot> {
        let checkpoint_at_ms = unix_time_ms();
        self.active
            .values()
            .map(|active| ActiveSnapshot {
                playback: active.playback.clone(),
                checkpoint_at_ms,
                played_nanos: active.played_nanos,
                listened_nanos: active
                    .listened_nanos
                    .iter()
                    .map(|(user_id, nanos)| (user_id.clone(), *nanos))
                    .collect(),
            })
            .collect()
    }

    fn finish(&mut self, playback_id: &str, end_reason: &str) -> Option<PlaybackEvent> {
        let mut active = self.active.remove(playback_id)?;
        let ended_at_ms = unix_time_ms().max(active.playback.started_at_ms);
        active.playback.ended_at_ms = ended_at_ms;
        active.playback.played_ms = nanos_to_ms(active.played_nanos);
        active.playback.end_reason = end_reason.to_owned();
        let listeners = active
            .listened_nanos
            .into_iter()
            .map(|(user_id, nanos)| ListenerRecord {
                user_id,
                listened_ms: nanos_to_ms(nanos),
            })
            .filter(|listener| listener.listened_ms > 0)
            .collect();
        Some(PlaybackEvent::new(active.playback, listeners))
    }
}

fn nanos_to_ms(nanos: u128) -> i64 {
    (nanos / 1_000_000).min(i64::MAX as u128) as i64
}

fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::{
        ActivePlayback, PlaybackRecord, PlaybackStart, TelemetryRecorder, Tracker, nanos_to_ms,
        safe_artwork_url,
    };
    use rusqlite::Connection;
    use std::{
        collections::{HashMap, HashSet},
        time::Instant,
    };
    use wotoha_core::{PreparedSource, TrackMetadata, TrackRequest};

    #[test]
    fn playback_start_keeps_normalized_request_and_page_urls_separate_from_stream_url() {
        let request_url = "https://open.spotify.com/track/track-id?si=share&utm_campaign=copy";
        let source_url = "https://m.youtube.com/watch?v=video-id&si=share";
        let signed_stream_url = "https://rr1.googlevideo.com/videoplayback?token=secret";
        let request = TrackRequest::new(
            "youtube",
            "youtube:video:video-id",
            request_url,
            source_url,
            signed_stream_url,
            PreparedSource::http(signed_stream_url, Vec::new(), None, None),
            TrackMetadata::new("title", "artist", source_url, None, None),
        );

        let manual = PlaybackStart::from_request("1", &request, Some("2".to_owned()), "manual");
        assert_eq!(
            manual.request_url.as_deref(),
            Some("https://open.spotify.com/track/track-id")
        );
        assert_eq!(
            manual.source_url.as_deref(),
            Some("https://www.youtube.com/watch?v=video-id")
        );
        assert!(
            !manual
                .source_url
                .as_deref()
                .unwrap()
                .contains("googlevideo")
        );

        let automix = PlaybackStart::from_request("1", &request, None, "automix");
        assert_eq!(automix.request_url, None);
        assert_eq!(automix.source_url, manual.source_url);
    }

    #[test]
    fn playback_record_deserializes_legacy_events_without_page_url_fields() {
        let value = serde_json::json!({
            "playback_id":"legacy",
            "guild_id":"1",
            "source":"youtube",
            "source_id":null,
            "request_source":null,
            "request_source_id":null,
            "title":null,
            "artist":null,
            "artwork_url":null,
            "duration_ms":null,
            "isrc":null,
            "requested_by":null,
            "started_at_ms":1,
            "ended_at_ms":1,
            "played_ms":0,
            "end_reason":"unknown",
            "enqueue_type":"manual",
            "played_ms_quality":"legacy_estimate"
        });
        let playback: PlaybackRecord = serde_json::from_value(value).unwrap();
        assert_eq!(playback.request_url, None);
        assert_eq!(playback.source_url, None);
    }

    fn active(id: &str) -> ActivePlayback {
        ActivePlayback {
            playback: PlaybackRecord {
                playback_id: id.to_owned(),
                guild_id: "1".to_owned(),
                source: "youtube".to_owned(),
                source_id: None,
                request_source: None,
                request_source_id: None,
                request_url: None,
                source_url: None,
                title: None,
                artist: None,
                artwork_url: None,
                duration_ms: None,
                isrc: None,
                requested_by: None,
                started_at_ms: 1,
                ended_at_ms: 1,
                played_ms: 0,
                end_reason: "unknown".to_owned(),
                enqueue_type: "manual".to_owned(),
                played_ms_quality: "runtime_active_monotonic".to_owned(),
            },
            last_checkpoint: Instant::now(),
            played_nanos: 0,
            listened_nanos: HashMap::new(),
        }
    }

    #[test]
    fn serialization_keeps_snowflakes_as_strings() {
        let mut tracker = Tracker::default();
        let mut item = active("p");
        item.playback.guild_id = "18446744073709551615".to_owned();
        item.playback.requested_by = Some("18446744073709551614".to_owned());
        tracker.active.insert("p".to_owned(), item);
        let event = tracker.finish("p", "completed").unwrap();
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"guild_id\":\"18446744073709551615\""));
        assert!(json.contains("\"requested_by\":\"18446744073709551614\""));
    }

    #[test]
    fn played_time_conversion_saturates() {
        assert_eq!(nanos_to_ms(1_999_999), 1);
        assert_eq!(nanos_to_ms(u128::MAX), i64::MAX);
    }

    #[test]
    fn overlapping_tracks_split_listener_time() {
        let mut tracker = Tracker::default();
        tracker
            .listeners_by_guild
            .insert("1".to_owned(), HashSet::from(["u".to_owned()]));
        tracker.active.insert("a".to_owned(), active("a"));
        tracker.active.insert("b".to_owned(), active("b"));
        let now = Instant::now() + std::time::Duration::from_secs(2);
        tracker.accrue(now);
        let total: u128 = tracker
            .active
            .values()
            .map(|entry| entry.listened_nanos["u"])
            .sum();
        assert!((1_900_000_000..=2_100_000_000).contains(&total));
    }

    #[test]
    fn live_recorder_persists_playback_and_listener_rows_off_thread() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("telemetry.sqlite3");
        let recorder = TelemetryRecorder::open(&database).unwrap();
        let user = "18446744073709551614".to_owned();
        recorder.update_listeners("18446744073709551615", HashSet::from([user.clone()]));
        let playback_id = recorder.start(
            PlaybackStart {
                guild_id: "18446744073709551615".to_owned(),
                source: "youtube".to_owned(),
                source_id: Some("video-id".to_owned()),
                request_source: None,
                request_source_id: None,
                request_url: Some("https://open.spotify.com/track/track-id?si=tracker".to_owned()),
                source_url: Some("https://www.youtube.com/watch?v=video-id".to_owned()),
                title: Some("Track".to_owned()),
                artist: Some("Artist".to_owned()),
                artwork_url: None,
                duration_ms: Some(100),
                isrc: None,
                requested_by: Some(user.clone()),
                enqueue_type: "manual".to_owned(),
            },
            HashSet::new(),
        );
        std::thread::sleep(std::time::Duration::from_millis(35));
        recorder.finish(&playback_id, "completed");
        recorder.interrupt_all();

        let connection = Connection::open(database).unwrap();
        let (guild_id, requested_by, played_ms, request_url, source_url): (
            String,
            Option<String>,
            i64,
            Option<String>,
            Option<String>,
        ) = connection
            .query_row(
                "SELECT guild_id, requested_by, played_ms, request_url, source_url FROM playback_history",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap();
        let (user_id, listened_ms): (String, i64) = connection
            .query_row(
                "SELECT user_id, listened_ms FROM listening_history",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(guild_id, "18446744073709551615");
        assert_eq!(requested_by.as_deref(), Some(user.as_str()));
        assert_eq!(
            request_url.as_deref(),
            Some("https://open.spotify.com/track/track-id")
        );
        assert_eq!(
            source_url.as_deref(),
            Some("https://www.youtube.com/watch?v=video-id")
        );
        assert_eq!(user_id, user);
        assert!(played_ms >= 20);
        assert!(listened_ms >= 20);
    }

    #[test]
    fn request_and_actual_sources_are_separate_and_signed_urls_are_omitted() {
        let request = TrackRequest::new(
            "youtube",
            "youtube:video:video-123",
            "https://open.spotify.com/track/spotify-456?token=private",
            "https://www.youtube.com/watch?v=video-123",
            "https://stream.example/audio?signature=private",
            PreparedSource::http(
                "https://stream.example/audio?signature=private",
                Vec::new(),
                None,
                None,
            ),
            TrackMetadata::new(
                "Track",
                "Artist",
                "https://www.youtube.com/watch?v=video-123",
                None,
                Some(std::time::Duration::from_secs(180)),
            ),
        );
        let start = PlaybackStart::from_request("123", &request, Some("456".to_owned()), "manual");
        assert_eq!(start.source, "youtube");
        assert_eq!(start.source_id.as_deref(), Some("video-123"));
        assert_eq!(start.request_source.as_deref(), Some("spotify"));
        assert_eq!(start.request_source_id.as_deref(), Some("spotify-456"));
        let serialized = serde_json::to_string(&(
            &start.source,
            &start.source_id,
            &start.request_source,
            &start.request_source_id,
            &start.title,
            &start.artist,
        ))
        .unwrap();
        assert!(!serialized.contains("private"));
        assert!(!serialized.contains("stream.example"));
    }

    #[test]
    fn legacy_x_tweet_keys_keep_their_telemetry_source_id() {
        let request = TrackRequest::new(
            "x",
            "x:tweet:123456",
            "https://twitter.com/artist/status/123456",
            "https://x.com/artist/status/123456",
            "https://x.com/artist/status/123456",
            PreparedSource::http("https://video.twimg.com/video.mp4", Vec::new(), None, None),
            TrackMetadata::new(
                "Title",
                "Artist",
                "https://x.com/artist/status/123456",
                None,
                None,
            ),
        );
        let start = PlaybackStart::from_request("guild", &request, None, "manual");
        assert_eq!(start.source_id.as_deref(), Some("123456"));
    }

    #[test]
    fn artwork_references_require_https_and_reject_secret_parameters() {
        assert_eq!(
            safe_artwork_url("https://cdn.example/cover.jpg"),
            Some("https://cdn.example/cover.jpg".to_owned())
        );
        assert!(safe_artwork_url("http://cdn.example/cover.jpg").is_none());
        assert!(safe_artwork_url("https://user:password@cdn.example/cover.jpg").is_none());
        assert!(
            safe_artwork_url("https://cdn.example/cover.jpg?X-Amz-Signature=private").is_none()
        );
    }
}
