use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use reqwest::{Client, StatusCode, redirect::Policy};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc};
use tracing::warn;
use wotoha_core::TrackRequest;

use crate::{normalize_known_page_url, safe_artwork_url};

const MAX_ENTRIES: usize = 1_000;
const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;
const MAX_PERSISTED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_LOCAL_SESSIONS: usize = 256;
const MAX_COMPLETED_SUMMARIES: usize = 256;
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RETRY_AGE: Duration = Duration::from_secs(24 * 60 * 60);

fn new_session_id() -> String {
    let mut bytes = [0_u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

#[derive(Clone)]
pub struct SessionHistoryConfig {
    worker_origin: String,
    token: String,
    public_origin: String,
}

impl SessionHistoryConfig {
    pub fn new(worker_url: &str, token: &str, public_url: &str) -> Option<Self> {
        if token.len() < 32 {
            return None;
        }
        let worker_origin = validated_worker_origin(worker_url)?;
        let public_origin = if public_url.trim().is_empty() {
            worker_origin.clone()
        } else {
            validated_public_origin(public_url)?
        };
        Some(Self {
            worker_origin,
            token: token.to_owned(),
            public_origin,
        })
    }

    /// Returns `None` when history was not configured. Invalid or partial
    /// configuration disables history with one value-free warning.
    pub fn from_env() -> Option<Self> {
        let worker = env_value("WOTOHA_SESSION_HISTORY_URL");
        let token = env_value("WOTOHA_SESSION_HISTORY_TOKEN");
        let public = env_value("WOTOHA_SESSION_HISTORY_PUBLIC_URL");
        if worker.is_none() && token.is_none() && public.is_none() {
            return None;
        }
        let Some(worker) = worker else {
            warn!("session history settings are incomplete; session history is disabled");
            return None;
        };
        let Some(token) = token.filter(|value| value.len() >= 32) else {
            warn!(
                "session history settings are incomplete or invalid; session history is disabled"
            );
            return None;
        };
        let Some(config) = Self::new(&worker, &token, public.as_deref().unwrap_or(&worker)) else {
            warn!("session history settings are invalid; session history is disabled");
            return None;
        };
        Some(config)
    }
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn validated_worker_origin(value: &str) -> Option<String> {
    let parsed = url::Url::parse(value).ok()?;
    let local = is_loopback_host(parsed.host_str()?);
    if (parsed.scheme() != "https" && !(parsed.scheme() == "http" && local))
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return None;
    }
    Some(
        parsed
            .origin()
            .ascii_serialization()
            .trim_end_matches('/')
            .to_owned(),
    )
}

fn validated_public_origin(value: &str) -> Option<String> {
    let parsed = url::Url::parse(value).ok()?;
    let host = parsed.host_str()?;
    let http_allowed = is_loopback_host(host) || is_private_host(host);
    if (parsed.scheme() != "https" && !(parsed.scheme() == "http" && http_allowed))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return None;
    }
    Some(
        parsed
            .origin()
            .ascii_serialization()
            .trim_end_matches('/')
            .to_owned(),
    )
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || parse_host_ip(host).is_ok_and(|address| address.is_loopback())
}

fn is_private_host(host: &str) -> bool {
    match parse_host_ip(host) {
        Ok(IpAddr::V4(address)) => {
            address.is_private() || address.is_loopback() || address == Ipv4Addr::LOCALHOST
        }
        Ok(IpAddr::V6(address)) => {
            address == Ipv6Addr::LOCALHOST || (address.segments()[0] & 0xfe00) == 0xfc00
        }
        Err(_) => false,
    }
}

fn parse_host_ip(host: &str) -> Result<IpAddr, std::net::AddrParseError> {
    host.trim_start_matches('[').trim_end_matches(']').parse()
}

pub fn is_valid_public_history_origin(value: &str) -> bool {
    validated_public_origin(value).is_some()
}

pub fn is_valid_public_history_url(value: &str) -> bool {
    let Ok(parsed) = url::Url::parse(value) else {
        return false;
    };
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let Some(origin) = validated_public_origin(parsed.origin().ascii_serialization().as_str())
    else {
        return false;
    };
    let _ = origin;
    parsed.path().strip_prefix("/s/").is_some_and(|id| {
        id.len() == 22
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryPanelSummary {
    pub session_id: String,
    pub play_count: u64,
    pub total_played_ms: u64,
    pub public_url: Option<String>,
    pub session_ended: bool,
}

#[derive(Clone)]
pub struct SessionHistory {
    inner: Arc<HistoryInner>,
}

struct HistoryInner {
    state: Mutex<StoredHistory>,
    voice_sessions: Mutex<VoiceHistorySessions>,
    save_lock: tokio::sync::Mutex<()>,
    frozen: AtomicBool,
    path: PathBuf,
    config: SessionHistoryConfig,
    client: Client,
    updates: mpsc::UnboundedSender<()>,
    changes: broadcast::Sender<u64>,
}

#[derive(Default)]
struct VoiceHistorySessions {
    by_guild: HashMap<u64, u64>,
    history_by_voice: HashMap<(u64, u64), String>,
    ended: HashSet<(u64, u64)>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct StoredHistory {
    #[serde(default)]
    sessions: HashMap<String, StoredSession>,
    #[serde(default)]
    active_by_guild: HashMap<u64, String>,
    #[serde(default)]
    completed_by_session: HashMap<String, CompletedSummary>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct StoredSession {
    id: String,
    guild_id: u64,
    revision: u64,
    uploaded_revision: u64,
    created_at_ms: u64,
    updated_at_ms: u64,
    total_played_ms: u64,
    #[serde(default)]
    total_play_count: u64,
    #[serde(default)]
    upload_requested_revision: u64,
    dropped_count: u64,
    #[serde(default)]
    entries: Vec<StoredEntry>,
    #[serde(default)]
    open_tracks: Vec<OpenTrack>,
    ended: bool,
    #[serde(default)]
    stopped_revision: Option<u64>,
    #[serde(default)]
    idle: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct StoredEntry {
    key: String,
    title: String,
    artist: Option<String>,
    provider_id: String,
    page_url: Option<String>,
    artwork_url: Option<String>,
    duration_ms: Option<u64>,
    started_at_ms: u64,
    play_count: u64,
    played_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct OpenTrack {
    key: String,
    playback_id: u64,
    started_at_ms: u64,
    #[serde(default)]
    resuming: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct CompletedSummary {
    #[serde(default)]
    session_id: String,
    play_count: u64,
    total_played_ms: u64,
    public_url: String,
    updated_at_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
struct UploadPayload {
    schema_version: u32,
    revision: u64,
    created_at_ms: u64,
    updated_at_ms: u64,
    total_played_ms: u64,
    play_count: u64,
    dropped_count: u64,
    entries: Vec<UploadEntry>,
}

#[derive(Clone, Debug, Serialize)]
struct UploadEntry {
    title: String,
    artist: Option<String>,
    provider_id: String,
    page_url: Option<String>,
    artwork_url: Option<String>,
    duration_ms: Option<u64>,
    started_at_ms: u64,
    play_count: u64,
    played_ms: u64,
}

impl SessionHistory {
    pub fn open(config: SessionHistoryConfig, path: PathBuf) -> Self {
        let mut stored = load_history(&path);
        if stored.sessions.len() > MAX_LOCAL_SESSIONS {
            let mut sessions = stored
                .sessions
                .values()
                .map(|session| (session.id.clone(), session.ended, session.updated_at_ms))
                .collect::<Vec<_>>();
            sessions.sort_by_key(|(_, ended, updated_at_ms)| (!*ended, *updated_at_ms));
            let evicted = sessions.len().saturating_sub(MAX_LOCAL_SESSIONS);
            for (id, _, _) in sessions.into_iter().take(evicted) {
                stored.sessions.remove(&id);
            }
            if evicted > 0 {
                warn!(
                    "session history local file exceeded its session limit; old sessions were evicted"
                );
            }
        }
        if stored.completed_by_session.len() > MAX_COMPLETED_SUMMARIES {
            let mut completed = stored
                .completed_by_session
                .iter()
                .map(|(session_id, summary)| (session_id.clone(), summary.updated_at_ms))
                .collect::<Vec<_>>();
            completed.sort_by_key(|(_, updated_at_ms)| Reverse(*updated_at_ms));
            for (session_id, _) in completed.into_iter().skip(MAX_COMPLETED_SUMMARIES) {
                stored.completed_by_session.remove(&session_id);
            }
        }
        let now = unix_ms();
        for session in stored.sessions.values_mut() {
            for open in &mut session.open_tracks {
                open.resuming = true;
            }
            if session.ended && session.revision > session.uploaded_revision {
                session.upload_requested_revision = session.revision;
                session.stopped_revision = None;
            }
        }
        stored.sessions.retain(|_, session| {
            !(session.ended
                && session.revision > session.uploaded_revision
                && now.saturating_sub(session.updated_at_ms) > MAX_RETRY_AGE.as_millis() as u64)
        });
        stored.active_by_guild.retain(|guild_id, session_id| {
            stored
                .sessions
                .get(session_id)
                .is_some_and(|session| session.guild_id == *guild_id && !session.ended)
        });
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(UPLOAD_TIMEOUT)
            .build()
            .expect("static session history HTTP client settings are valid");
        let (updates, receiver) = mpsc::unbounded_channel();
        let (changes, _) = broadcast::channel(32);
        let inner = Arc::new(HistoryInner {
            state: Mutex::new(stored),
            voice_sessions: Mutex::new(VoiceHistorySessions::default()),
            save_lock: tokio::sync::Mutex::new(()),
            frozen: AtomicBool::new(false),
            path,
            config,
            client,
            updates,
            changes,
        });
        tokio::spawn(history_worker(Arc::clone(&inner), receiver));
        let _ = inner.updates.send(());
        Self { inner }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    pub async fn flush(&self) -> std::io::Result<()> {
        let _save_guard = self.inner.save_lock.lock().await;
        let path = self.inner.path.clone();
        let snapshot = {
            let now = unix_ms();
            let mut state = lock_state(&self.inner.state);
            self.inner.frozen.store(true, Ordering::Release);
            for session in state.sessions.values_mut() {
                let mut checkpointed = false;
                for open in &mut session.open_tracks {
                    if !open.resuming {
                        let played_ms = now.saturating_sub(open.started_at_ms);
                        if let Some(entry) = session
                            .entries
                            .iter_mut()
                            .rev()
                            .find(|entry| entry.key == open.key)
                        {
                            entry.played_ms = entry.played_ms.saturating_add(played_ms);
                        }
                        session.total_played_ms = session.total_played_ms.saturating_add(played_ms);
                        open.started_at_ms = now;
                        open.resuming = true;
                        checkpointed = true;
                    }
                }
                if checkpointed {
                    session.updated_at_ms = now;
                    session.revision = session.revision.saturating_add(1);
                }
            }
            state.clone()
        };
        let result = tokio::task::spawn_blocking(move || save_history(&path, &snapshot))
            .await
            .map_err(std::io::Error::other)?;
        let _ = self.inner.updates.send(());
        result
    }

    /// Associates a restored voice connection with its new in-memory playback
    /// coordinator identity while preserving its persisted history session.
    pub fn restore_voice_session(&self, guild_id: u64, voice_session_id: u64) {
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let mut voice_sessions = lock_state(&self.inner.voice_sessions);
        let state = lock_state(&self.inner.state);
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let active_history_id = state
            .active_by_guild
            .get(&guild_id)
            .filter(|id| {
                state
                    .sessions
                    .get(*id)
                    .is_some_and(|session| !session.ended)
            })
            .cloned();
        drop(state);
        if let Some(history_session_id) = active_history_id {
            voice_sessions
                .history_by_voice
                .insert((guild_id, voice_session_id), history_session_id);
            voice_sessions.by_guild.insert(guild_id, voice_session_id);
            voice_sessions.ended.remove(&(guild_id, voice_session_id));
        }
    }

    /// Called from the playback coordinator after a source has actually
    /// started. It only mutates bounded in-memory state and wakes the worker.
    pub fn track_started(
        &self,
        guild_id: u64,
        voice_session_id: u64,
        playback_id: u64,
        request: &TrackRequest,
    ) {
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let now = unix_ms();
        let provider_id = bounded_chars(&request.provider_id, 64);
        let title = bounded_chars(&request.metadata.title, 300);
        let artist = bounded_chars(&request.metadata.author, 200);
        let page_url =
            normalize_known_page_url(&request.canonical_url).filter(|url| url.len() <= 1024);
        let artwork_url = request
            .metadata
            .thumbnail_url
            .as_deref()
            .and_then(safe_artwork_url)
            .filter(|url| url.len() <= 1024)
            .filter(|url| !is_discord_cdn(url));
        let duration_ms = request
            .metadata
            .duration
            .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64);
        let key = page_url.clone().unwrap_or_else(|| {
            let mut digest = Sha256::new();
            digest.update(request.provider_id.as_bytes());
            digest.update([0]);
            digest.update(request.canonical_key.as_bytes());
            format!(
                "{provider_id}:{}",
                URL_SAFE_NO_PAD.encode(digest.finalize())
            )
        });
        let mut voice_sessions = lock_state(&self.inner.voice_sessions);
        if voice_sessions.ended.contains(&(guild_id, voice_session_id)) {
            return;
        }
        let mut state = lock_state(&self.inner.state);
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let mapped_session_id = voice_sessions
            .history_by_voice
            .get(&(guild_id, voice_session_id))
            .filter(|id| {
                state
                    .sessions
                    .get(*id)
                    .is_some_and(|session| !session.ended)
            })
            .cloned();
        let session_id = if let Some(session_id) = mapped_session_id {
            session_id
        } else {
            let previous_voice_session_id = voice_sessions.by_guild.get(&guild_id).copied();
            if let Some(previous_voice_session_id) = previous_voice_session_id {
                if let Some(previous_history_id) = voice_sessions
                    .history_by_voice
                    .remove(&(guild_id, previous_voice_session_id))
                {
                    finish_stored_session(
                        &mut state,
                        &previous_history_id,
                        &self.inner.config,
                        now,
                    );
                }
                voice_sessions
                    .ended
                    .insert((guild_id, previous_voice_session_id));
            } else if let Some(previous_history_id) = state.active_by_guild.get(&guild_id).cloned()
            {
                finish_stored_session(&mut state, &previous_history_id, &self.inner.config, now);
            }
            if state.sessions.len() >= MAX_LOCAL_SESSIONS
                && let Some(oldest_id) = state
                    .sessions
                    .values()
                    .min_by_key(|session| (!session.ended, session.updated_at_ms))
                    .map(|session| session.id.clone())
                && let Some(oldest) = state.sessions.remove(&oldest_id)
            {
                if state.active_by_guild.get(&oldest.guild_id) == Some(&oldest_id) {
                    state.active_by_guild.remove(&oldest.guild_id);
                }
                warn!("session history local session limit reached; an old session was evicted");
            }
            let id = new_session_id();
            let session = StoredSession {
                id: id.clone(),
                guild_id,
                revision: 0,
                uploaded_revision: 0,
                created_at_ms: now,
                updated_at_ms: now,
                total_played_ms: 0,
                total_play_count: 0,
                upload_requested_revision: 0,
                dropped_count: 0,
                entries: Vec::new(),
                open_tracks: Vec::new(),
                ended: false,
                stopped_revision: None,
                idle: false,
            };
            state.sessions.insert(id.clone(), session);
            state.active_by_guild.insert(guild_id, id.clone());
            voice_sessions.by_guild.insert(guild_id, voice_session_id);
            voice_sessions
                .history_by_voice
                .insert((guild_id, voice_session_id), id.clone());
            id
        };
        let Some(session) = state.sessions.get_mut(&session_id) else {
            return;
        };
        if session
            .open_tracks
            .iter()
            .any(|open| open.playback_id == playback_id)
        {
            return;
        }
        let resumed_open_track = session
            .open_tracks
            .iter_mut()
            .find(|open| open.resuming && open.key == key);
        if let Some(open) = resumed_open_track {
            open.playback_id = playback_id;
            open.started_at_ms = now;
            open.resuming = false;
            session.open_tracks.retain(|open| !open.resuming);
            session.updated_at_ms = now;
            session.revision = session.revision.saturating_add(1);
            session.idle = false;
            drop(state);
            drop(voice_sessions);
            self.notify(guild_id);
            return;
        }
        session.open_tracks.retain(|open| !open.resuming);
        if let Some((_, entry)) = session
            .entries
            .iter_mut()
            .enumerate()
            .next_back()
            .filter(|(_, entry)| entry.key == key)
        {
            entry.play_count = entry.play_count.saturating_add(1);
        } else {
            session.entries.push(StoredEntry {
                key: key.clone(),
                title,
                artist: (!artist.is_empty()).then_some(artist),
                provider_id,
                page_url,
                artwork_url,
                duration_ms,
                started_at_ms: now,
                play_count: 1,
                played_ms: 0,
            });
            if session.entries.len() > MAX_ENTRIES {
                session.entries.remove(0);
                session.dropped_count = session.dropped_count.saturating_add(1);
            }
        }
        session.total_play_count = session.total_play_count.saturating_add(1);
        session.open_tracks.push(OpenTrack {
            key,
            playback_id,
            started_at_ms: now,
            resuming: false,
        });
        session.updated_at_ms = now;
        session.revision = session.revision.saturating_add(1);
        session.stopped_revision = None;
        session.idle = false;
        drop(state);
        drop(voice_sessions);
        self.notify(guild_id);
    }

    pub fn track_ended(&self, guild_id: u64, voice_session_id: u64, playback_id: u64) {
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let now = unix_ms();
        let voice_sessions = lock_state(&self.inner.voice_sessions);
        let Some(session_id) = voice_sessions
            .history_by_voice
            .get(&(guild_id, voice_session_id))
        else {
            return;
        };
        if voice_sessions.ended.contains(&(guild_id, voice_session_id)) {
            return;
        }
        let session_id = session_id.clone();
        let mut state = lock_state(&self.inner.state);
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let Some(session) = state.sessions.get_mut(&session_id) else {
            return;
        };
        if session.ended {
            return;
        }
        let Some(open_index) = session
            .open_tracks
            .iter()
            .position(|open| open.playback_id == playback_id)
        else {
            return;
        };
        let open = session.open_tracks.remove(open_index);
        let played_ms = now.saturating_sub(open.started_at_ms);
        if let Some(entry) = session
            .entries
            .iter_mut()
            .rev()
            .find(|entry| entry.key == open.key)
        {
            entry.played_ms = entry.played_ms.saturating_add(played_ms);
        }
        session.total_played_ms = session.total_played_ms.saturating_add(played_ms);
        session.updated_at_ms = now;
        session.revision = session.revision.saturating_add(1);
        if session.idle {
            session.upload_requested_revision = session.revision;
            session.stopped_revision = None;
        }
        drop(state);
        drop(voice_sessions);
        self.notify(guild_id);
    }

    /// Rebinds one open play to a replacement runtime deck while preserving
    /// its original start time and its single play count.
    pub fn track_continued(
        &self,
        guild_id: u64,
        voice_session_id: u64,
        previous_playback_id: u64,
        resumed_playback_id: u64,
    ) {
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let voice_sessions = lock_state(&self.inner.voice_sessions);
        let Some(session_id) = voice_sessions
            .history_by_voice
            .get(&(guild_id, voice_session_id))
        else {
            return;
        };
        if voice_sessions.ended.contains(&(guild_id, voice_session_id)) {
            return;
        }
        let mut state = lock_state(&self.inner.state);
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let Some(session) = state.sessions.get_mut(session_id) else {
            return;
        };
        if session.ended {
            return;
        }
        if let Some(open) = session
            .open_tracks
            .iter_mut()
            .find(|open| open.playback_id == previous_playback_id)
        {
            open.playback_id = resumed_playback_id;
        }
    }

    /// Marks the current history session complete at queue idle or disconnect.
    pub fn end_session(&self, guild_id: u64, voice_session_id: u64) {
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let now = unix_ms();
        let mut voice_sessions = lock_state(&self.inner.voice_sessions);
        let matches_owner = voice_sessions.by_guild.get(&guild_id) == Some(&voice_session_id);
        let mut state = lock_state(&self.inner.state);
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        voice_sessions.ended.insert((guild_id, voice_session_id));
        let session_id = voice_sessions
            .history_by_voice
            .remove(&(guild_id, voice_session_id));
        if matches_owner {
            voice_sessions.by_guild.remove(&guild_id);
        }
        let Some(session_id) = session_id else {
            return;
        };
        finish_stored_session(&mut state, &session_id, &self.inner.config, now);
        drop(state);
        drop(voice_sessions);
        self.notify(guild_id);
    }

    /// Requests publication of the current snapshot after playback becomes
    /// idle while keeping the session open for later playback in this voice
    /// connection.
    pub fn queue_idle(&self, guild_id: u64, voice_session_id: u64) {
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let voice_sessions = lock_state(&self.inner.voice_sessions);
        let Some(session_id) = voice_sessions
            .history_by_voice
            .get(&(guild_id, voice_session_id))
        else {
            return;
        };
        if voice_sessions.ended.contains(&(guild_id, voice_session_id)) {
            return;
        }
        let session_id = session_id.clone();
        let mut state = lock_state(&self.inner.state);
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let Some(session) = state.sessions.get_mut(&session_id) else {
            return;
        };
        if session.ended {
            return;
        }
        let became_idle = !session.idle;
        session.idle = true;
        let request_upload = session.revision > session.uploaded_revision
            && session.stopped_revision != Some(session.revision);
        if request_upload {
            session.upload_requested_revision = session.revision;
            session.stopped_revision = None;
        }
        drop(state);
        drop(voice_sessions);
        if !became_idle && !request_upload {
            return;
        }
        self.notify(guild_id);
    }

    /// Ends persisted sessions for guilds that did not resume playback after
    /// restart. Time while the Bot was down is never added to played time.
    pub fn end_unrestored_sessions(&self, restored_guilds: &HashSet<u64>) {
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let now = unix_ms();
        let mut changed = Vec::new();
        {
            let mut state = lock_state(&self.inner.state);
            if self.inner.frozen.load(Ordering::Acquire) {
                return;
            }
            let guilds = state.active_by_guild.keys().copied().collect::<Vec<_>>();
            for guild_id in guilds {
                if restored_guilds.contains(&guild_id) {
                    continue;
                }
                let Some(session_id) = state.active_by_guild.remove(&guild_id) else {
                    continue;
                };
                let mut completed = None;
                if let Some(session) = state.sessions.get_mut(&session_id) {
                    session.open_tracks.clear();
                    session.ended = true;
                    session.updated_at_ms = now;
                    if session.revision > session.uploaded_revision {
                        session.upload_requested_revision = session.revision;
                        session.stopped_revision = None;
                    } else {
                        completed = Some(completed_summary(session, &self.inner.config));
                    }
                    changed.push(guild_id);
                }
                if let Some(completed) = completed {
                    state.sessions.remove(&session_id);
                    insert_completed_summary(&mut state, completed);
                }
            }
        }
        for guild_id in changed {
            self.notify(guild_id);
        }
    }

    pub fn active_panel_summary(&self, guild_id: u64) -> Option<HistoryPanelSummary> {
        let state = lock_state(&self.inner.state);
        if let Some(session_id) = state.active_by_guild.get(&guild_id)
            && let Some(session) = state.sessions.get(session_id)
        {
            return Some(summary_for_session(session, &self.inner.config));
        }
        None
    }

    pub fn panel_summary_for_session(&self, session_id: &str) -> Option<HistoryPanelSummary> {
        let state = lock_state(&self.inner.state);
        if let Some(session) = state.sessions.get(session_id) {
            return Some(summary_for_session(session, &self.inner.config));
        }
        state
            .completed_by_session
            .get(session_id)
            .map(|completed| HistoryPanelSummary {
                session_id: completed.session_id.clone(),
                play_count: completed.play_count,
                total_played_ms: completed.total_played_ms,
                public_url: Some(completed.public_url.clone()),
                session_ended: true,
            })
    }

    fn notify(&self, guild_id: u64) {
        if self.inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let _ = self.inner.updates.send(());
        let _ = self.inner.changes.send(guild_id);
    }
}

fn summary_for_session(
    session: &StoredSession,
    config: &SessionHistoryConfig,
) -> HistoryPanelSummary {
    let play_count = session.entries.iter().map(|entry| entry.play_count).sum();
    let public_url = (session.uploaded_revision >= session.revision && session.revision > 0)
        .then(|| format!("{}/s/{}", config.public_origin, session.id));
    HistoryPanelSummary {
        session_id: session.id.clone(),
        play_count: session.total_play_count.max(play_count),
        total_played_ms: session.total_played_ms,
        public_url,
        session_ended: session.ended,
    }
}

fn completed_summary(session: &StoredSession, config: &SessionHistoryConfig) -> CompletedSummary {
    CompletedSummary {
        session_id: session.id.clone(),
        play_count: session.total_play_count,
        total_played_ms: session.total_played_ms,
        public_url: format!("{}/s/{}", config.public_origin, session.id),
        updated_at_ms: session.updated_at_ms,
    }
}

fn insert_completed_summary(state: &mut StoredHistory, completed: CompletedSummary) {
    state
        .completed_by_session
        .insert(completed.session_id.clone(), completed);
    if state.completed_by_session.len() > MAX_COMPLETED_SUMMARIES
        && let Some(oldest_session) = state
            .completed_by_session
            .iter()
            .min_by_key(|(_, summary)| summary.updated_at_ms)
            .map(|(session_id, _)| session_id.clone())
    {
        state.completed_by_session.remove(&oldest_session);
    }
}

fn finish_stored_session(
    state: &mut StoredHistory,
    session_id: &str,
    config: &SessionHistoryConfig,
    now: u64,
) -> bool {
    let Some(session) = state.sessions.get_mut(session_id) else {
        return false;
    };
    if session.ended {
        return false;
    }
    let guild_id = session.guild_id;
    session.open_tracks.clear();
    session.ended = true;
    session.updated_at_ms = now;
    let completed = if session.revision > session.uploaded_revision {
        session.upload_requested_revision = session.revision;
        session.stopped_revision = None;
        None
    } else {
        Some(completed_summary(session, config))
    };
    if state
        .active_by_guild
        .get(&guild_id)
        .is_some_and(|active_id| active_id == session_id)
    {
        state.active_by_guild.remove(&guild_id);
    }
    if let Some(completed) = completed {
        state.sessions.remove(session_id);
        insert_completed_summary(state, completed);
    }
    true
}

fn upload_payload(session: &StoredSession) -> UploadPayload {
    let mut entries = session
        .entries
        .iter()
        .map(|entry| UploadEntry {
            title: entry.title.clone(),
            artist: entry.artist.clone(),
            provider_id: entry.provider_id.clone(),
            page_url: entry.page_url.clone(),
            artwork_url: entry.artwork_url.clone(),
            duration_ms: entry.duration_ms,
            started_at_ms: entry.started_at_ms,
            play_count: entry.play_count,
            played_ms: entry.played_ms,
        })
        .collect::<Vec<_>>();
    let mut dropped_count = session.dropped_count;
    let mut payload = UploadPayload {
        schema_version: 1,
        revision: session.revision,
        created_at_ms: session.created_at_ms,
        updated_at_ms: session.updated_at_ms.max(session.created_at_ms),
        total_played_ms: session.total_played_ms,
        play_count: session.total_play_count,
        dropped_count,
        entries: entries.clone(),
    };
    while serde_json::to_vec(&payload).is_ok_and(|body| body.len() > MAX_PAYLOAD_BYTES)
        && !entries.is_empty()
    {
        entries.remove(0);
        dropped_count = dropped_count.saturating_add(1);
        payload.dropped_count = dropped_count;
        payload.entries = entries.clone();
    }
    payload
}

async fn history_worker(inner: Arc<HistoryInner>, mut receiver: mpsc::UnboundedReceiver<()>) {
    let mut uploading: HashMap<String, (u64, tokio::task::AbortHandle)> = HashMap::new();
    while receiver.recv().await.is_some() {
        if inner.frozen.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        while receiver.try_recv().is_ok() {}
        let save_guard = inner.save_lock.lock().await;
        if inner.frozen.load(Ordering::Acquire) {
            break;
        }
        let snapshot = lock_state(&inner.state).clone();
        let candidates = snapshot
            .sessions
            .values()
            .filter(|session| {
                session.upload_requested_revision == session.revision
                    && session.upload_requested_revision > session.uploaded_revision
                    && session.stopped_revision != Some(session.upload_requested_revision)
            })
            .map(|session| (session.id.clone(), session.upload_requested_revision))
            .collect::<Vec<_>>();
        let path = inner.path.clone();
        let save_result = tokio::task::spawn_blocking(move || save_history(&path, &snapshot))
            .await
            .map_err(std::io::Error::other)
            .and_then(|result| result);
        drop(save_guard);
        if let Err(error) = save_result {
            warn!(error = %error, "failed to persist session history state");
        }
        for (id, revision) in candidates {
            if uploading
                .get(&id)
                .is_some_and(|(active_revision, _)| *active_revision == revision)
            {
                continue;
            }
            if let Some((_, task)) = uploading.remove(&id) {
                task.abort();
            }
            let worker_inner = Arc::clone(&inner);
            let task_id = id.clone();
            let task = tokio::spawn(async move {
                upload_session(worker_inner.clone(), task_id, revision).await;
                let _ = worker_inner.updates.send(());
            });
            uploading.insert(id, (revision, task.abort_handle()));
        }
        // An upload is guarded by the persisted revision marker; allowing a
        // second worker to see it would duplicate a request during its retry.
        // Clear finished IDs by checking their task marker set after each tick.
        let pending = lock_state(&inner.state)
            .sessions
            .values()
            .filter(|session| {
                session.upload_requested_revision == session.revision
                    && session.upload_requested_revision > session.uploaded_revision
                    && session.stopped_revision != Some(session.upload_requested_revision)
            })
            .map(|session| (session.id.clone(), session.upload_requested_revision))
            .collect::<HashMap<_, _>>();
        uploading.retain(|id, (revision, task)| {
            let keep = pending.get(id) == Some(revision);
            if !keep {
                task.abort();
            }
            keep
        });
    }
}

async fn upload_session(inner: Arc<HistoryInner>, id: String, revision: u64) {
    let started = Instant::now();
    let mut delay = Duration::from_secs(5);
    loop {
        if inner.frozen.load(Ordering::Acquire) {
            return;
        }
        let Some(session) = lock_state(&inner.state).sessions.get(&id).cloned() else {
            return;
        };
        if session.revision != revision
            || session.upload_requested_revision != revision
            || session.uploaded_revision >= revision
            || session.stopped_revision == Some(revision)
        {
            return;
        }
        if unix_ms().saturating_sub(session.updated_at_ms) > MAX_RETRY_AGE.as_millis() as u64
            || started.elapsed() > MAX_RETRY_AGE
        {
            if inner.frozen.load(Ordering::Acquire) {
                return;
            }
            let guild_id = session.guild_id;
            let mut state = lock_state(&inner.state);
            let expired = state.sessions.get(&id).is_some_and(|current| {
                current.ended
                    && current.revision == revision
                    && current.upload_requested_revision == revision
            });
            if expired {
                state.sessions.remove(&id);
                state.active_by_guild.remove(&guild_id);
            } else if let Some(current) = state.sessions.get_mut(&id)
                && current.revision == revision
                && current.upload_requested_revision == revision
            {
                current.stopped_revision = Some(revision);
            }
            drop(state);
            if expired {
                warn!(
                    "session history upload retry period expired; local ended session was removed"
                );
            }
            let _ = inner.updates.send(());
            let _ = inner.changes.send(guild_id);
            return;
        }
        let payload = upload_payload(&session);
        let url = format!(
            "{}/internal/session-history/{}",
            inner.config.worker_origin, id
        );
        let response = inner
            .client
            .put(url)
            .bearer_auth(&inner.config.token)
            .json(&payload)
            .send()
            .await;
        match response {
            Ok(response) if response.status().is_success() => {
                if inner.frozen.load(Ordering::Acquire) {
                    return;
                }
                let mut state = lock_state(&inner.state);
                let completed = {
                    let Some(current) = state.sessions.get_mut(&id) else {
                        return;
                    };
                    current.uploaded_revision = current.uploaded_revision.max(revision);
                    if current.stopped_revision == Some(revision) {
                        current.stopped_revision = None;
                    }
                    (current.ended && current.revision <= current.uploaded_revision)
                        .then(|| completed_summary(current, &inner.config))
                };
                if let Some(completed) = completed {
                    insert_completed_summary(&mut state, completed);
                    state.sessions.remove(&id);
                }
                drop(state);
                let _ = inner.changes.send(session.guild_id);
                return;
            }
            Ok(response) if !retryable_status(response.status()) => {
                warn!(
                    status = response.status().as_u16(),
                    "session history upload was rejected"
                );
                if inner.frozen.load(Ordering::Acquire) {
                    return;
                }
                let mut state = lock_state(&inner.state);
                if let Some(current) = state.sessions.get_mut(&id)
                    && current.revision == revision
                    && current.upload_requested_revision == revision
                {
                    current.stopped_revision = Some(revision);
                }
                return;
            }
            Ok(_) | Err(_) => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(10 * 60));
            }
        }
    }
}

fn retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn load_history(path: &Path) -> StoredHistory {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return StoredHistory::default();
        }
        Err(error) => {
            warn!(error = %error, "session history state is unreadable; treating it as empty");
            return StoredHistory::default();
        }
    };
    if metadata.len() > MAX_PERSISTED_BYTES {
        warn!("session history state is too large; treating it as empty");
        return StoredHistory::default();
    }
    match fs::read(path)
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(std::io::Error::other))
    {
        Ok(state) => state,
        Err(error) => {
            warn!(error = %error, "session history state is unreadable; treating it as empty");
            StoredHistory::default()
        }
    }
}

fn save_history(path: &Path, state: &StoredHistory) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_vec(state).map_err(std::io::Error::other)?;
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn lock_state<T>(state: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

fn bounded_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn is_discord_cdn(value: &str) -> bool {
    ::url::Url::parse(value)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| host == "cdn.discordapp.com" || host == "media.discordapp.net")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wotoha_core::{PreparedSource, TrackMetadata};

    fn request(key: &str, url: &str, art: Option<&str>) -> TrackRequest {
        TrackRequest::new(
            "youtube",
            key,
            url,
            url,
            "https://signed.example/media?token=private",
            PreparedSource::http(
                "https://signed.example/media?token=private",
                Vec::new(),
                None,
                None,
            ),
            TrackMetadata::new(
                "title",
                "artist",
                url,
                art.map(Arc::from),
                Some(Duration::from_secs(60)),
            ),
        )
    }

    fn config() -> SessionHistoryConfig {
        SessionHistoryConfig::new(
            "http://127.0.0.1:8787",
            &"x".repeat(32),
            "http://127.0.0.1:8787",
        )
        .unwrap()
    }

    #[test]
    fn identifiers_are_128_bit_base64url_without_padding() {
        let id = new_session_id();
        assert_eq!(id.len(), 22);
        assert_eq!(URL_SAFE_NO_PAD.decode(&id).unwrap().len(), 16);
        assert!(
            id.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        );
    }

    #[test]
    fn settings_require_all_origins_and_a_strong_token() {
        assert!(
            SessionHistoryConfig::new("https://worker.example", "short", "https://history.example")
                .is_none()
        );
        assert!(
            SessionHistoryConfig::new(
                "http://worker.example",
                &"x".repeat(32),
                "https://history.example"
            )
            .is_none()
        );
        assert!(
            SessionHistoryConfig::new(
                "https://worker.example/path",
                &"x".repeat(32),
                "https://history.example"
            )
            .is_none()
        );
        assert!(
            SessionHistoryConfig::new(
                "http://127.0.0.1:8787",
                &"x".repeat(32),
                "http://localhost:8787"
            )
            .is_some()
        );
        let public_defaults_to_worker =
            SessionHistoryConfig::new("https://worker.example", &"x".repeat(32), "").unwrap();
        assert_eq!(
            public_defaults_to_worker.public_origin,
            "https://worker.example"
        );
    }

    #[test]
    fn upload_retry_statuses_match_network_policy() {
        assert!(retryable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(retryable_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!retryable_status(StatusCode::BAD_REQUEST));
        assert!(!retryable_status(StatusCode::FOUND));
    }

    #[test]
    fn payload_drops_oldest_entries_until_below_limit() {
        let session = StoredSession {
            id: "unused".to_owned(),
            guild_id: 1,
            revision: 1,
            uploaded_revision: 0,
            upload_requested_revision: 0,
            created_at_ms: 1,
            updated_at_ms: 1,
            total_played_ms: 0,
            total_play_count: MAX_ENTRIES as u64,
            dropped_count: 0,
            entries: (0..MAX_ENTRIES)
                .map(|index| StoredEntry {
                    key: index.to_string(),
                    title: "曲".repeat(300),
                    artist: Some("歌手".repeat(200)),
                    provider_id: "youtube".to_owned(),
                    page_url: Some("https://www.youtube.com/watch?v=abcdefghijk".to_owned()),
                    artwork_url: None,
                    duration_ms: Some(1),
                    started_at_ms: 1,
                    play_count: 1,
                    played_ms: 0,
                })
                .collect(),
            open_tracks: Vec::new(),
            ended: true,
            stopped_revision: None,
            idle: false,
        };
        let payload = upload_payload(&session);
        assert!(serde_json::to_vec(&payload).unwrap().len() <= MAX_PAYLOAD_BYTES);
        assert!(payload.dropped_count > 0);
    }

    #[tokio::test]
    async fn recorder_caps_session_entries_and_counts_repeats() {
        let directory = tempfile::tempdir().unwrap();
        let history = SessionHistory::open(config(), directory.path().join("history.json"));
        for index in 0..=MAX_ENTRIES {
            let video_id = format!("{index:011}");
            let page = format!("https://www.youtube.com/watch?v={video_id}");
            let track = request(&video_id, &page, None);
            history.track_started(51, 1, index as u64, &track);
        }
        let state = lock_state(&history.inner.state);
        let id = state.active_by_guild.get(&51).unwrap();
        let session = state.sessions.get(id).unwrap();
        assert_eq!(session.entries.len(), MAX_ENTRIES);
        assert_eq!(session.dropped_count, 1);
        assert_eq!(session.total_play_count, (MAX_ENTRIES + 1) as u64);
    }

    #[tokio::test]
    async fn corrupt_persistence_is_treated_as_empty() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.json");
        fs::write(&path, b"not json").unwrap();
        let history = SessionHistory::open(config(), path);
        assert!(lock_state(&history.inner.state).sessions.is_empty());
    }

    #[tokio::test]
    async fn session_recording_resumes_open_track_and_filters_artwork() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session-history.json");
        let history = SessionHistory::open(config(), path.clone());
        let source = request(
            "youtube:video:abcdefghijk",
            "https://www.youtube.com/watch?v=abcdefghijk",
            Some("https://cdn.discordapp.com/attachments/1/2/image.png"),
        );
        history.track_started(44, 1, 1, &source);
        tokio::time::sleep(Duration::from_millis(5)).await;
        history.flush().await.unwrap();
        let checkpoint = lock_state(&history.inner.state);
        let active_id = checkpoint.active_by_guild.get(&44).unwrap();
        let checkpointed = checkpoint.sessions.get(active_id).unwrap();
        assert!(checkpointed.total_played_ms > 0);
        assert!(checkpointed.open_tracks[0].resuming);
        drop(checkpoint);
        let restored = SessionHistory::open(config(), path);
        restored.restore_voice_session(44, 2);
        restored.track_started(44, 2, 2, &source);
        let first = lock_state(&history.inner.state).clone();
        let id = first.active_by_guild.get(&44).unwrap().clone();
        let revision = first.sessions.get(&id).unwrap().revision;
        let resumed = lock_state(&restored.inner.state);
        let session = resumed.sessions.get(&id).unwrap();
        assert_eq!(session.entries.len(), 1);
        assert_eq!(session.entries[0].play_count, 1);
        assert!(session.entries[0].played_ms > 0);
        assert!(session.entries[0].artwork_url.is_none());
        assert!(session.revision > revision);
        drop(resumed);
        restored.track_ended(44, 2, 2);
        restored.end_session(44, 2);
        let ended = lock_state(&restored.inner.state);
        assert!(ended.sessions.get(&id).unwrap().ended);
    }

    #[tokio::test]
    async fn queue_idle_requests_upload_without_ending_the_voice_session() {
        let directory = tempfile::tempdir().unwrap();
        let history = SessionHistory::open(config(), directory.path().join("session-history.json"));
        let source = request("track", "https://youtu.be/abcdefghijk", None);
        history.track_started(45, 8, 1, &source);
        history.track_ended(45, 8, 1);
        history.queue_idle(45, 8);

        let state = lock_state(&history.inner.state);
        let session_id = state.active_by_guild.get(&45).unwrap();
        let active_session_id = session_id.to_owned();
        let session = state.sessions.get(session_id).unwrap();
        assert!(!session.ended);
        assert_eq!(session.upload_requested_revision, session.revision);
        drop(state);
        assert!(!history.active_panel_summary(45).unwrap().session_ended);

        history.track_started(45, 8, 2, &source);
        let continuing = lock_state(&history.inner.state);
        assert_eq!(
            continuing.active_by_guild.get(&45),
            Some(&active_session_id)
        );
        assert_eq!(
            continuing
                .sessions
                .get(&active_session_id)
                .unwrap()
                .total_play_count,
            2
        );
    }

    #[tokio::test]
    async fn track_end_after_queue_idle_requests_the_new_revision() {
        let directory = tempfile::tempdir().unwrap();
        let history = SessionHistory::open(config(), directory.path().join("history.json"));
        let source = request("late-track-end", "https://youtu.be/abcdefghijk", None);
        history.track_started(46, 9, 1, &source);
        history.queue_idle(46, 9);
        let history_id = history.active_panel_summary(46).unwrap().session_id;
        {
            let mut state = lock_state(&history.inner.state);
            let session = state.sessions.get_mut(&history_id).unwrap();
            session.uploaded_revision = session.revision;
        }

        history.track_ended(46, 9, 1);

        let state = lock_state(&history.inner.state);
        let session = state.sessions.get(&history_id).unwrap();
        assert!(session.idle);
        assert!(session.revision > session.uploaded_revision);
        assert_eq!(session.upload_requested_revision, session.revision);
    }

    #[test]
    fn public_page_urls_are_only_normalized_known_pages() {
        assert_eq!(
            crate::normalize_page_url("https://rr1.googlevideo.com/videoplayback?token=private"),
            None
        );
        assert_eq!(normalize_known_page_url("https://example.test/song"), None);
        assert!(normalize_known_page_url("https://youtu.be/abcdefghijk").is_some());
        assert_eq!(validated_worker_origin("http://example.test"), None);
        let normalized = normalize_known_page_url(
            "https://youtube.com/watch?v=abcdefghijk&key=secret&x-ms-token=secret&expires=123",
        )
        .unwrap();
        assert!(!normalized.contains("secret"));
    }

    #[test]
    fn public_history_http_origins_and_buttons_share_private_address_rules() {
        let token = "x".repeat(32);
        for origin in [
            "http://10.1.2.3:4321",
            "http://172.16.0.4:4321",
            "http://172.31.255.8",
            "http://192.168.1.2",
            "http://127.0.0.2:4321",
            "http://[::1]:4321",
            "http://[fc00::1]:4321",
            "http://localhost:4321",
        ] {
            assert!(
                SessionHistoryConfig::new("https://worker.example", &token, origin).is_some(),
                "{origin} should be an accepted development public origin"
            );
            assert!(is_valid_public_history_url(&format!(
                "{origin}/s/AAAAAAAAAAAAAAAAAAAAAA"
            )));
        }
        for url in [
            "http://public.example/s/AAAAAAAAAAAAAAAAAAAAAA",
            "http://192.0.2.1/s/AAAAAAAAAAAAAAAAAAAAAA",
            "http://user@10.0.0.2/s/AAAAAAAAAAAAAAAAAAAAAA",
            "http://10.0.0.2/s/AAAAAAAAAAAAAAAAAAAAAA?token=x",
            "https://history.example/path/s/AAAAAAAAAAAAAAAAAAAAAA",
        ] {
            assert!(!is_valid_public_history_url(url), "{url} must be rejected");
        }
    }

    #[tokio::test]
    async fn two_sessions_in_one_guild_keep_distinct_panel_summaries() {
        let directory = tempfile::tempdir().unwrap();
        let history = SessionHistory::open(config(), directory.path().join("history.json"));
        let first = request("first", "https://youtu.be/abcdefghijk", None);
        history.track_started(81, 11, 1, &first);
        history.track_ended(81, 11, 1);
        let first_id = history.active_panel_summary(81).unwrap().session_id;
        history.end_session(81, 11);

        let second = request("second", "https://youtu.be/lmnopqrstuv", None);
        history.track_started(81, 12, 2, &second);
        let second_summary = history.active_panel_summary(81).unwrap();

        assert_ne!(first_id, second_summary.session_id);
        assert_eq!(second_summary.play_count, 1);
        assert!(!second_summary.session_ended);
        assert_eq!(
            history
                .panel_summary_for_session(&first_id)
                .unwrap()
                .session_id,
            first_id
        );
        assert_eq!(
            history
                .panel_summary_for_session(&second_summary.session_id)
                .unwrap()
                .play_count,
            1
        );
    }

    #[tokio::test]
    async fn ending_an_uploaded_idle_session_does_not_create_a_new_revision() {
        let directory = tempfile::tempdir().unwrap();
        let history = SessionHistory::open(config(), directory.path().join("history.json"));
        let track = request("stable", "https://youtu.be/abcdefghijk", None);
        history.track_started(82, 21, 1, &track);
        history.track_ended(82, 21, 1);
        history.queue_idle(82, 21);
        let history_id = history.active_panel_summary(82).unwrap().session_id;
        {
            let mut state = lock_state(&history.inner.state);
            let session_id = state.active_by_guild.get(&82).unwrap().clone();
            let session = state.sessions.get_mut(&session_id).unwrap();
            session.uploaded_revision = session.revision;
        }

        history.end_session(82, 21);

        assert_eq!(
            history
                .panel_summary_for_session(&history_id)
                .unwrap()
                .public_url,
            Some(format!("http://127.0.0.1:8787/s/{history_id}"))
        );
        assert!(
            !lock_state(&history.inner.state)
                .sessions
                .contains_key(&history_id)
        );
    }

    #[tokio::test]
    async fn flush_freezes_recording_and_the_frozen_state_survives_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.json");
        let history = SessionHistory::open(config(), path.clone());
        let track = request("freeze", "https://youtu.be/abcdefghijk", None);
        history.track_started(83, 31, 1, &track);
        history.flush().await.unwrap();
        let before = lock_state(&history.inner.state).clone();

        history.track_ended(83, 31, 1);
        history.end_session(83, 31);
        history.track_started(83, 31, 2, &track);
        history.queue_idle(83, 31);
        assert_eq!(*lock_state(&history.inner.state), before);

        let restored = SessionHistory::open(config(), path);
        let summary = restored.active_panel_summary(83).unwrap();
        assert_eq!(summary.play_count, 1);
        assert!(!summary.session_ended);
    }

    #[tokio::test]
    async fn restored_idle_voice_session_continues_without_restored_playback() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.json");
        let history = SessionHistory::open(config(), path.clone());
        let track = request("idle-restore", "https://youtu.be/abcdefghijk", None);
        history.track_started(84, 41, 1, &track);
        history.track_ended(84, 41, 1);
        history.queue_idle(84, 41);
        let history_id = history.active_panel_summary(84).unwrap().session_id;
        history.flush().await.unwrap();

        let restored = SessionHistory::open(config(), path);
        restored.restore_voice_session(84, 42);
        restored.end_unrestored_sessions(&HashSet::from([84]));
        assert!(!restored.active_panel_summary(84).unwrap().session_ended);
        restored.track_started(84, 42, 2, &track);
        let resumed = restored.active_panel_summary(84).unwrap();
        assert_eq!(resumed.session_id, history_id);
        assert_eq!(resumed.play_count, 2);
    }

    #[tokio::test]
    async fn rejected_ended_upload_retries_once_after_restart_and_expires_after_24_hours() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.json");
        let session = StoredSession {
            id: "AAAAAAAAAAAAAAAAAAAAAA".to_owned(),
            guild_id: 85,
            revision: 2,
            uploaded_revision: 1,
            created_at_ms: unix_ms(),
            updated_at_ms: unix_ms(),
            total_played_ms: 10,
            total_play_count: 1,
            upload_requested_revision: 2,
            dropped_count: 0,
            entries: Vec::new(),
            open_tracks: Vec::new(),
            ended: true,
            stopped_revision: Some(2),
            idle: true,
        };
        let mut stored = StoredHistory::default();
        stored.sessions.insert(session.id.clone(), session.clone());
        save_history(&path, &stored).unwrap();
        let reopened = SessionHistory::open(config(), path);
        let current = lock_state(&reopened.inner.state)
            .sessions
            .get(&session.id)
            .cloned()
            .unwrap();
        assert_eq!(current.upload_requested_revision, 2);
        assert_eq!(current.stopped_revision, None);

        let expired_path = directory.path().join("expired.json");
        let mut expired = session;
        expired.updated_at_ms = unix_ms().saturating_sub(MAX_RETRY_AGE.as_millis() as u64 + 1);
        let mut expired_state = StoredHistory::default();
        expired_state
            .sessions
            .insert(expired.id.clone(), expired.clone());
        save_history(&expired_path, &expired_state).unwrap();
        let reopened_expired = SessionHistory::open(config(), expired_path);
        assert!(
            !lock_state(&reopened_expired.inner.state)
                .sessions
                .contains_key(&expired.id)
        );
    }

    #[tokio::test]
    async fn local_session_limit_evicts_ended_sessions_before_active_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.json");
        let mut stored = StoredHistory::default();
        let now = unix_ms();
        for index in 0..=MAX_LOCAL_SESSIONS {
            let id = format!("{index:022}");
            let ended = index < 2;
            let guild_id = index as u64 + 100;
            let session = StoredSession {
                id: id.clone(),
                guild_id,
                revision: 1,
                uploaded_revision: u64::from(ended),
                created_at_ms: now,
                updated_at_ms: now.saturating_sub(index as u64),
                total_played_ms: 0,
                total_play_count: 1,
                upload_requested_revision: 0,
                dropped_count: 0,
                entries: Vec::new(),
                open_tracks: Vec::new(),
                ended,
                stopped_revision: None,
                idle: false,
            };
            stored.sessions.insert(id.clone(), session);
            if !ended {
                stored.active_by_guild.insert(guild_id, id);
            }
        }
        save_history(&path, &stored).unwrap();
        let history = SessionHistory::open(config(), path);
        let state = lock_state(&history.inner.state);
        assert_eq!(state.sessions.len(), MAX_LOCAL_SESSIONS);
        assert_eq!(
            state
                .sessions
                .values()
                .filter(|session| session.ended)
                .count(),
            1
        );
        assert_eq!(state.active_by_guild.len(), MAX_LOCAL_SESSIONS - 1);
        assert_eq!(state.active_by_guild.len(), MAX_LOCAL_SESSIONS - 1);
        assert!(state.sessions.contains_key(&format!("{:022}", 0)));
        assert!(!state.sessions.contains_key(&format!("{:022}", 1)));
    }
}
