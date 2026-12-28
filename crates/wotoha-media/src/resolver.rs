use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use dashmap::{DashMap, mapref::entry::Entry};
use reqwest::{
    Client,
    header::{HeaderName, HeaderValue, RANGE},
    redirect::Policy,
};
use thiserror::Error;
use tokio::sync::{Mutex, Semaphore};
use wotoha_contracts::{MediaBackend, PlaybackFailureKind};
use wotoha_core::{
    PreparedSource, TrackRequest,
    attachment::is_discord_attachment_url,
    url::{
        is_allowed_prepared_url, is_allowed_runtime_redirect_url, is_allowed_source_url,
        is_allowed_track_url, summarize_url_for_logs,
    },
};

use crate::{
    provider::MediaProvider,
    providers::{
        BandcampProvider, DiscordAttachmentProvider, NiconicoProvider, SoundCloudProvider,
        TwitchProvider, VimeoProvider, XProvider, YouTubeProvider,
    },
};

const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const METADATA_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const PREPARED_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const TRANSIENT_PREPARED_CACHE_TTL: Duration = Duration::from_secs(90);
const MAX_CONCURRENT_PROBES: usize = 8;
const PREPARED_REFRESH_SKEW: Duration = Duration::from_secs(60);
const CACHE_MAINTENANCE_INTERVAL: u64 = 128;
const MAX_METADATA_CACHE_ITEMS: usize = 4_096;
const MAX_PREPARED_CACHE_ITEMS: usize = 4_096;
const MAX_URL_ALIAS_ITEMS: usize = 12_288;

#[derive(Clone)]
pub struct MediaResolver {
    inner: Arc<MediaResolverInner>,
}

struct MediaResolverInner {
    providers: Vec<Arc<dyn MediaProvider>>,
    providers_by_id: HashMap<&'static str, Arc<dyn MediaProvider>>,
    probe_client: Client,
    metadata_cache_ttl: Duration,
    metadata_cache: DashMap<String, CachedMetadata>,
    prepared_cache: DashMap<String, CachedPrepared>,
    url_aliases: DashMap<String, CachedAlias>,
    inflight: DashMap<String, Arc<InflightGate>>,
    prepare_inflight: DashMap<String, Arc<InflightGate>>,
    maintenance_tick: AtomicU64,
    probe_slots: Semaphore,
}

#[derive(Clone)]
struct CachedMetadata {
    request: TrackRequest,
    cached_at: Instant,
}

#[derive(Clone)]
struct CachedPrepared {
    request: TrackRequest,
    cached_at: Instant,
}

#[derive(Clone)]
struct CachedAlias {
    canonical_key: Arc<str>,
    cached_at: Instant,
}

struct InflightGate {
    lock: Arc<Mutex<()>>,
    users: AtomicU64,
}

impl InflightGate {
    fn new() -> Self {
        Self {
            lock: Arc::new(Mutex::new(())),
            users: AtomicU64::new(0),
        }
    }
}

struct InflightLease<'a> {
    map: &'a DashMap<String, Arc<InflightGate>>,
    key: String,
    gate: Arc<InflightGate>,
}

impl Drop for InflightLease<'_> {
    fn drop(&mut self) {
        if self.gate.users.fetch_sub(1, Ordering::AcqRel) == 1 {
            let gate = self.gate.clone();
            self.map
                .remove_if(&self.key, |_, current| Arc::ptr_eq(current, &gate));
        }
    }
}

impl MediaResolver {
    pub fn new() -> Result<Self, ResolveError> {
        let providers: Vec<Arc<dyn MediaProvider>> = vec![
            Arc::new(YouTubeProvider),
            Arc::new(SoundCloudProvider),
            Arc::new(BandcampProvider),
            Arc::new(NiconicoProvider),
            Arc::new(VimeoProvider),
            Arc::new(TwitchProvider),
            Arc::new(XProvider),
            Arc::new(DiscordAttachmentProvider),
        ];
        let providers_by_id = providers
            .iter()
            .map(|provider| (provider.id(), provider.clone()))
            .collect();

        let probe_client = Client::builder()
            .user_agent("wotoha-rust/0.1.0")
            .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
            .connect_timeout(PROBE_CONNECT_TIMEOUT)
            .timeout(PROBE_REQUEST_TIMEOUT)
            .pool_idle_timeout(PROBE_POOL_IDLE_TIMEOUT)
            .pool_max_idle_per_host(8)
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.error("too many redirects")
                } else if attempt.previous().first().is_some_and(|initial| {
                    is_allowed_probe_redirect(initial.as_str(), attempt.url().as_str())
                }) {
                    attempt.follow()
                } else {
                    attempt.error("redirect target host is not allowed")
                }
            }))
            .build()
            .map_err(ResolveError::HttpClient)?;

        Ok(Self {
            inner: Arc::new(MediaResolverInner {
                providers,
                providers_by_id,
                probe_client,
                metadata_cache_ttl: METADATA_CACHE_TTL,
                metadata_cache: DashMap::new(),
                prepared_cache: DashMap::new(),
                url_aliases: DashMap::new(),
                inflight: DashMap::new(),
                prepare_inflight: DashMap::new(),
                maintenance_tick: AtomicU64::new(0),
                probe_slots: Semaphore::new(MAX_CONCURRENT_PROBES),
            }),
        })
    }

    pub async fn warmup_providers(&self) {
        for provider in &self.inner.providers {
            if let Err(error) = provider.warmup(&self.inner.probe_client).await {
                tracing::debug!(
                    provider_id = provider.id(),
                    error = %error,
                    "media provider warmup failed"
                );
            }
        }
    }

    pub async fn resolve(&self, source_url: &str) -> Result<TrackRequest, ResolveError> {
        if !is_allowed_source_url(source_url) {
            return Err(ResolveError::UnsupportedSource(source_url.to_owned()));
        }

        if let Some(request) = self.lookup_cached_request(source_url) {
            return Ok(request);
        }

        let lease = self.acquire_inflight(&self.inner.inflight, source_url.to_owned());
        let _guard = lease.gate.lock.clone().lock_owned().await;

        if let Some(request) = self.lookup_cached_request(source_url) {
            return Ok(request);
        }

        let _permit = self.acquire_probe_slot().await?;

        let resolved = self.probe_with_deadline(source_url).await;

        match resolved {
            Ok(request) => match validate_prepared_request(&request) {
                Ok(()) => {
                    self.store_request(source_url, &request);
                    self.store_prepared_request(&request);
                    Ok(request)
                }
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        }
    }

    /// Resolve the source again, bypassing metadata and prepared-playback caches.
    ///
    /// This is intentionally explicit: callers handling a provider response such as 403 or
    /// 410 must not retry the same signed URL through `resolve`, whose normal cache is designed
    /// for ordinary playback.  The new request is still stored so subsequent normal callers can
    /// use it.
    pub async fn resolve_fresh(&self, source_url: &str) -> Result<TrackRequest, ResolveError> {
        if !is_allowed_source_url(source_url) {
            return Err(ResolveError::UnsupportedSource(source_url.to_owned()));
        }

        let lease = self.acquire_inflight(&self.inner.inflight, source_url.to_owned());
        let _guard = lease.gate.lock.clone().lock_owned().await;
        let _permit = self.acquire_probe_slot().await?;

        match self.probe_with_deadline(source_url).await {
            Ok(request) => match validate_prepared_request(&request) {
                Ok(()) => {
                    self.store_request(source_url, &request);
                    self.store_prepared_request(&request);
                    Ok(request)
                }
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        }
    }

    pub async fn prepare_playback(
        &self,
        request: &TrackRequest,
    ) -> Result<TrackRequest, ResolveError> {
        if let Some(prepared) = self.lookup_prepared_request(request) {
            return Ok(prepared.with_request_id(request.request_id));
        }

        if !should_refresh_on_prepare(request) {
            self.store_prepared_request(request);
            Ok(request.clone())
        } else {
            let lease = self.acquire_inflight(
                &self.inner.prepare_inflight,
                request.canonical_key.to_string(),
            );
            let _guard = lease.gate.lock.clone().lock_owned().await;

            if let Some(prepared) = self.lookup_prepared_request(request) {
                return Ok(prepared.with_request_id(request.request_id));
            }

            let _permit = self.acquire_probe_slot().await?;

            match self.refresh_with_deadline(request).await {
                Ok(refreshed) => {
                    let refreshed = refreshed.with_request_id(request.request_id);
                    match validate_prepared_request(&refreshed) {
                        Ok(()) => {
                            self.store_request(request.requested_url.as_ref(), &refreshed);
                            self.store_prepared_request(&refreshed);
                            Ok(refreshed)
                        }
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            }
        }
    }

    /// Refresh playback even when the canonical key has a live prepared-cache entry.
    ///
    /// This is used only after an acquisition failure.  It deliberately calls the provider
    /// refresh/probe path instead of allowing `prepare_playback` to return the failed signed URL
    /// from cache.
    pub async fn prepare_playback_fresh(
        &self,
        request: &TrackRequest,
    ) -> Result<TrackRequest, ResolveError> {
        let lease = self.acquire_inflight(
            &self.inner.prepare_inflight,
            request.canonical_key.to_string(),
        );
        let _guard = lease.gate.lock.clone().lock_owned().await;
        self.invalidate_cached_playback(request);
        let _permit = self.acquire_probe_slot().await?;

        match self.refresh_with_deadline(request).await {
            Ok(refreshed) => {
                let refreshed = refreshed.with_request_id(request.request_id);
                match validate_prepared_request(&refreshed) {
                    Ok(()) => {
                        self.store_request(request.requested_url.as_ref(), &refreshed);
                        self.store_prepared_request(&refreshed);
                        Ok(refreshed)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Extract one YouTube canary through the selected yt-dlp backend and verify
    /// that its direct media URL returns bytes using the resolver's normal HTTP client.
    pub async fn check_ytdlp_candidate(
        &self,
        directory: &std::path::Path,
        backend: crate::providers::yt_dlp::YtDlpBackend,
        source_url: &str,
    ) -> Result<(), String> {
        let request =
            crate::providers::yt_dlp::probe_ytdlp_version_dir(source_url, backend, directory)
                .await
                .map_err(|source| {
                    if matches!(
                        source,
                        crate::providers::yt_dlp::YtDlpError::Timeout(_)
                            | crate::providers::yt_dlp::YtDlpError::Busy(_)
                    ) {
                        "timeout".to_owned()
                    } else {
                        "extraction".to_owned()
                    }
                })?;
        let available_at = request.prepared.available_at_unix();
        let wait = available_at_wait(available_at);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        let (stream_url, headers) = match &request.prepared {
            PreparedSource::Http {
                stream_url,
                headers,
                ..
            } => (stream_url.as_ref(), headers.as_ref()),
            PreparedSource::Hls { .. } => {
                return Err("extraction".to_owned());
            }
        };
        let mut outbound = self
            .inner
            .probe_client
            .get(stream_url)
            .header(RANGE, "bytes=0-1023");
        for header in headers {
            let name = HeaderName::from_bytes(header.name.as_bytes())
                .map_err(|_| "extraction".to_owned())?;
            let value = HeaderValue::from_str(header.value.as_ref())
                .map_err(|_| "extraction".to_owned())?;
            outbound = outbound.header(name, value);
        }
        let mut response = outbound.send().await.map_err(|error| {
            if error.is_timeout() {
                "timeout".to_owned()
            } else {
                "extraction".to_owned()
            }
        })?;
        if !response.status().is_success() {
            return Err(format!("media-status-{}", response.status().as_u16()));
        }
        let mut received = 0_usize;
        while received < 1024 {
            let chunk = response.chunk().await.map_err(|error| {
                if error.is_timeout() {
                    "timeout".to_owned()
                } else {
                    "extraction".to_owned()
                }
            })?;
            let Some(chunk) = chunk else { break };
            received = received.saturating_add(chunk.len().min(1024 - received));
            if chunk.is_empty() {
                break;
            }
        }
        if received != 1024 {
            return Err("extraction".to_owned());
        }
        Ok(())
    }

    fn invalidate_cached_playback(&self, request: &TrackRequest) {
        let canonical_key = request.canonical_key.as_ref();
        self.inner.metadata_cache.remove(canonical_key);
        self.inner.prepared_cache.remove(canonical_key);
        let aliases: Vec<String> = self
            .inner
            .url_aliases
            .iter()
            .filter(|entry| entry.value().canonical_key.as_ref() == canonical_key)
            .map(|entry| entry.key().clone())
            .collect();
        for alias in aliases {
            self.inner.url_aliases.remove(&alias);
        }
    }

    fn acquire_inflight<'a>(
        &self,
        map: &'a DashMap<String, Arc<InflightGate>>,
        key: String,
    ) -> InflightLease<'a> {
        let gate = match map.entry(key.clone()) {
            Entry::Occupied(entry) => {
                let gate = entry.get().clone();
                gate.users.fetch_add(1, Ordering::AcqRel);
                gate
            }
            Entry::Vacant(entry) => {
                let gate = Arc::new(InflightGate::new());
                gate.users.store(1, Ordering::Release);
                entry.insert(gate.clone());
                gate
            }
        };
        InflightLease { map, key, gate }
    }

    async fn acquire_probe_slot(&self) -> Result<tokio::sync::SemaphorePermit<'_>, ResolveError> {
        tokio::time::timeout(PROBE_QUEUE_TIMEOUT, self.inner.probe_slots.acquire())
            .await
            .map_err(|_| ResolveError::ProbeQueueTimeout(PROBE_QUEUE_TIMEOUT))?
            .map_err(|_| ResolveError::ProbeQueueClosed)
    }

    fn lookup_cached_request(&self, source_url: &str) -> Option<TrackRequest> {
        let canonical_key = {
            let alias = self.inner.url_aliases.get(source_url)?;
            if alias.cached_at.elapsed() > self.inner.metadata_cache_ttl {
                drop(alias);
                self.inner.url_aliases.remove(source_url);
                return None;
            }
            alias.canonical_key.clone()
        };

        let cached = self.inner.metadata_cache.get(canonical_key.as_ref())?;
        if cached.cached_at.elapsed() <= self.inner.metadata_cache_ttl {
            let request = cached.request.clone();
            drop(cached);
            if let Some(prepared) = self.lookup_prepared_request(&request) {
                return Some(prepared);
            }
            return Some(request);
        }

        drop(cached);
        self.inner.metadata_cache.remove(canonical_key.as_ref());
        None
    }

    fn store_request(&self, requested_url: &str, request: &TrackRequest) {
        let now = Instant::now();
        self.inner.metadata_cache.insert(
            request.canonical_key.to_string(),
            CachedMetadata {
                request: request.clone(),
                cached_at: now,
            },
        );

        for alias in [
            requested_url,
            request.requested_url.as_ref(),
            request.canonical_url.as_ref(),
        ] {
            self.inner.url_aliases.insert(
                alias.to_owned(),
                CachedAlias {
                    canonical_key: request.canonical_key.clone(),
                    cached_at: now,
                },
            );
        }
        self.maybe_prune_caches();
    }

    fn lookup_prepared_request(&self, request: &TrackRequest) -> Option<TrackRequest> {
        let cached = self
            .inner
            .prepared_cache
            .get(request.canonical_key.as_ref())?;
        if prepared_request_is_fresh(&cached) {
            return Some(cached.request.clone());
        }

        drop(cached);
        self.inner
            .prepared_cache
            .remove(request.canonical_key.as_ref());
        None
    }

    fn store_prepared_request(&self, request: &TrackRequest) {
        self.inner.prepared_cache.insert(
            request.canonical_key.to_string(),
            CachedPrepared {
                request: request.clone(),
                cached_at: Instant::now(),
            },
        );
        self.maybe_prune_caches();
    }

    fn maybe_prune_caches(&self) {
        let tick = self.inner.maintenance_tick.fetch_add(1, Ordering::Relaxed) + 1;
        let over_capacity = self.inner.metadata_cache.len() > MAX_METADATA_CACHE_ITEMS
            || self.inner.prepared_cache.len() > MAX_PREPARED_CACHE_ITEMS
            || self.inner.url_aliases.len() > MAX_URL_ALIAS_ITEMS;
        if !over_capacity && !tick.is_multiple_of(CACHE_MAINTENANCE_INTERVAL) {
            return;
        }

        prune_cached_tracks(
            &self.inner.metadata_cache,
            MAX_METADATA_CACHE_ITEMS,
            |cached| cached.cached_at.elapsed() > self.inner.metadata_cache_ttl,
            |cached| cached.cached_at,
        );
        prune_cached_tracks(
            &self.inner.prepared_cache,
            MAX_PREPARED_CACHE_ITEMS,
            |cached| !prepared_request_is_fresh(cached),
            |cached| cached.cached_at,
        );
        prune_cached_aliases(&self.inner.url_aliases, MAX_URL_ALIAS_ITEMS, |alias| {
            alias.cached_at.elapsed() > self.inner.metadata_cache_ttl
        });
    }

    async fn probe_with_deadline(&self, raw_url: &str) -> Result<TrackRequest, ResolveError> {
        tokio::time::timeout(PROBE_TOTAL_TIMEOUT, self.probe_with_fallback(raw_url))
            .await
            .map_err(|_| ResolveError::ProbeTotalTimeout(PROBE_TOTAL_TIMEOUT))?
    }

    async fn refresh_with_deadline(
        &self,
        request: &TrackRequest,
    ) -> Result<TrackRequest, ResolveError> {
        tokio::time::timeout(PROBE_TOTAL_TIMEOUT, self.refresh_request(request))
            .await
            .map_err(|_| ResolveError::ProbeTotalTimeout(PROBE_TOTAL_TIMEOUT))?
    }

    async fn probe_with_fallback(&self, raw_url: &str) -> Result<TrackRequest, ResolveError> {
        let mut last_error = None;

        for provider in self
            .inner
            .providers
            .iter()
            .filter(|provider| provider.supports(raw_url))
        {
            match provider.probe(raw_url, &self.inner.probe_client).await {
                Ok(request) => return Ok(request),
                Err(error) => last_error = Some(error),
            }
        }

        Err(last_error.unwrap_or_else(|| ResolveError::UnsupportedSource(raw_url.to_owned())))
    }

    async fn refresh_request(&self, request: &TrackRequest) -> Result<TrackRequest, ResolveError> {
        let provider = self.provider_for(request.provider_id.as_ref())?;
        if let Some(refreshed) = provider
            .refresh_playback(request, &self.inner.probe_client)
            .await?
        {
            return Ok(refreshed);
        }

        provider
            .probe(request.requested_url.as_ref(), &self.inner.probe_client)
            .await
    }

    fn provider_for(&self, provider_id: &str) -> Result<Arc<dyn MediaProvider>, ResolveError> {
        self.inner
            .providers_by_id
            .get(provider_id)
            .cloned()
            .ok_or_else(|| ResolveError::MissingProvider(provider_id.to_owned()))
    }
}

fn available_at_wait(available_at: Option<u64>) -> Duration {
    let Some(available_at) = available_at else {
        return Duration::ZERO;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    Duration::from_secs(available_at.saturating_sub(now).min(15))
}

fn is_allowed_probe_redirect(initial_url: &str, target_url: &str) -> bool {
    if is_discord_attachment_url(initial_url) {
        is_discord_attachment_url(target_url)
    } else {
        is_allowed_track_url(target_url) || is_allowed_runtime_redirect_url(target_url)
    }
}

fn prepared_source_is_stale(request: &TrackRequest) -> bool {
    let Some(expires_at_unix) = request.prepared.expires_at_unix() else {
        return false;
    };

    expires_at_unix <= unix_now_secs() + PREPARED_REFRESH_SKEW.as_secs()
}

fn should_refresh_on_prepare(request: &TrackRequest) -> bool {
    prepared_source_is_stale(request)
        || refresh_after_prepared_cache_expiry(request.provider_id.as_ref())
}

fn refresh_after_prepared_cache_expiry(provider_id: &str) -> bool {
    matches!(
        provider_id,
        "soundcloud" | "niconico" | "x" | "bandcamp" | "twitch"
    )
}

fn prepared_request_is_fresh(cached: &CachedPrepared) -> bool {
    cached.cached_at.elapsed() <= prepared_cache_ttl(&cached.request)
        && !prepared_source_is_stale(&cached.request)
}

fn prepared_cache_ttl(request: &TrackRequest) -> Duration {
    match request.provider_id.as_ref() {
        "soundcloud" | "niconico" | "x" | "bandcamp" | "twitch" => TRANSIENT_PREPARED_CACHE_TTL,
        _ => PREPARED_CACHE_TTL,
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Error)]
pub enum ResolveError {
    #[error("unsupported source: {0}")]
    UnsupportedSource(String),
    #[error("missing media provider: {0}")]
    MissingProvider(String),
    #[error("failed to initialize HTTP client: {0}")]
    HttpClient(reqwest::Error),
    #[error("failed to send HTTP request: {0}")]
    Request(reqwest::Error),
    #[error("provider response exceeded the {limit}-byte limit")]
    BodyTooLarge { limit: usize },
    #[error("provider response exceeded the body deadline of {0:?}")]
    BodyTimeout(Duration),
    #[error("media provider queue was busy for {0:?}")]
    ProbeQueueTimeout(Duration),
    #[error("media provider queue is unavailable")]
    ProbeQueueClosed,
    #[error("media provider resolution exceeded the total deadline of {0:?}")]
    ProbeTotalTimeout(Duration),
    #[error("failed to parse provider payload: {0}")]
    Parse(String),
    #[error("invalid HTTP header name: {0}")]
    InvalidHeaderName(String),
    #[error("invalid HTTP header value: {0}")]
    InvalidHeaderValue(String),
    #[error("unsafe playback target for provider {provider_id}: {url}")]
    UnsafePlaybackTarget { provider_id: String, url: String },
    #[error("Discord attachment link expired or the file was removed")]
    AttachmentUnavailable,
    #[error("Discord attachment is not a supported audio or video file")]
    UnsupportedAttachment,
    #[error("{provider} extraction failed: {source}")]
    YtDlp {
        provider: &'static str,
        #[source]
        source: crate::providers::yt_dlp::YtDlpError,
    },
}

#[async_trait]
impl MediaBackend for MediaResolver {
    type Error = ResolveError;

    async fn resolve(&self, source_url: &str) -> Result<TrackRequest, Self::Error> {
        Self::resolve(self, source_url).await
    }

    async fn prepare_playback(&self, request: &TrackRequest) -> Result<TrackRequest, Self::Error> {
        Self::prepare_playback(self, request).await
    }

    async fn prepare_playback_fresh(
        &self,
        request: &TrackRequest,
    ) -> Result<TrackRequest, Self::Error> {
        Self::prepare_playback_fresh(self, request).await
    }

    fn playback_failure_kind(&self, error: &Self::Error) -> Option<PlaybackFailureKind> {
        match error {
            ResolveError::YtDlp { provider, source } => {
                let provider_id = match *provider {
                    "NicoNico" => "niconico",
                    "Bandcamp" => "bandcamp",
                    "Twitch" => "twitch",
                    _ => "",
                };
                source.playback_failure_kind_for_provider(provider_id)
            }
            ResolveError::AttachmentUnavailable => Some(PlaybackFailureKind::AttachmentUnavailable),
            ResolveError::UnsupportedAttachment => Some(PlaybackFailureKind::UnsupportedAttachment),
            _ => None,
        }
    }
}

fn validate_prepared_request(request: &TrackRequest) -> Result<(), ResolveError> {
    let playback_url = match &request.prepared {
        PreparedSource::Http { stream_url, .. } => stream_url.as_ref(),
        PreparedSource::Hls { playlist_url, .. } => playlist_url.as_ref(),
    };

    if is_allowed_prepared_url(request.provider_id.as_ref(), playback_url) {
        Ok(())
    } else {
        Err(ResolveError::UnsafePlaybackTarget {
            provider_id: request.provider_id.to_string(),
            url: summarize_url_for_logs(playback_url),
        })
    }
}

fn prune_cached_tracks<T, F, G>(
    cache: &DashMap<String, T>,
    max_items: usize,
    should_remove: F,
    age_of: G,
) where
    F: Fn(&T) -> bool,
    G: Fn(&T) -> Instant,
{
    let expired: Vec<String> = cache
        .iter()
        .filter(|entry| should_remove(entry.value()))
        .map(|entry| entry.key().clone())
        .collect();
    for key in expired {
        cache.remove(&key);
    }

    trim_dashmap_by_age(cache, max_items, age_of);
}

fn prune_cached_aliases<F>(cache: &DashMap<String, CachedAlias>, max_items: usize, should_remove: F)
where
    F: Fn(&CachedAlias) -> bool,
{
    let expired: Vec<String> = cache
        .iter()
        .filter(|entry| should_remove(entry.value()))
        .map(|entry| entry.key().clone())
        .collect();
    for key in expired {
        cache.remove(&key);
    }

    trim_dashmap_by_age(cache, max_items, |cached| cached.cached_at);
}

fn trim_dashmap_by_age<T, F>(cache: &DashMap<String, T>, max_items: usize, age_of: F)
where
    F: Fn(&T) -> Instant,
{
    let len = cache.len();
    if len <= max_items {
        return;
    }

    let mut entries: Vec<(String, Instant)> = cache
        .iter()
        .map(|entry| (entry.key().clone(), age_of(entry.value())))
        .collect();
    entries.sort_by_key(|(_, cached_at)| *cached_at);

    let remove_count = len.saturating_sub(max_items);
    for (key, _) in entries.into_iter().take(remove_count) {
        cache.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wotoha_core::TrackMetadata;

    #[test]
    fn probe_redirects_keep_attachment_sources_on_the_discord_attachment_host() {
        let attachment = "https://cdn.discordapp.com/attachments/1/2/song.mp3?ex=ffffffff";
        assert!(is_allowed_probe_redirect(
            attachment,
            "https://cdn.discordapp.com/attachments/1/2/moved.mp3?ex=ffffffff"
        ));
        assert!(!is_allowed_probe_redirect(
            attachment,
            "https://youtu.be/dQw4w9WgXcQ"
        ));
        assert!(!is_allowed_probe_redirect(
            attachment,
            "https://cdn.discordapp.com/avatars/1/hash.png"
        ));
        assert!(!is_allowed_probe_redirect(
            "https://youtu.be/dQw4w9WgXcQ",
            attachment
        ));
    }

    fn sample_request(expires_at_unix: Option<u64>) -> TrackRequest {
        TrackRequest::new(
            "youtube",
            "youtube:video:dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://rr1---sn.example.googlevideo.com/videoplayback?id=123",
            PreparedSource::http(
                "https://rr1---sn.example.googlevideo.com/videoplayback?id=123",
                Vec::new(),
                Some(2_891_031),
                expires_at_unix,
            ),
            TrackMetadata::new(
                "Never Gonna Give You Up",
                "Rick Astley",
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                None,
                Some(Duration::from_secs(213)),
            ),
        )
    }

    #[test]
    fn metadata_cache_survives_stale_prepared_sources() {
        let resolver = MediaResolver::new().expect("resolver");
        let stale_request = sample_request(Some(unix_now_secs().saturating_sub(5)));
        resolver.store_request(stale_request.requested_url.as_ref(), &stale_request);

        let cached = resolver
            .lookup_cached_request(stale_request.requested_url.as_ref())
            .expect("cached metadata request");

        assert_eq!(cached.canonical_key, stale_request.canonical_key);
    }

    #[test]
    fn metadata_lookup_prefers_fresh_prepared_cache() {
        let resolver = MediaResolver::new().expect("resolver");
        let stale_request = sample_request(Some(unix_now_secs().saturating_sub(5)));
        let fresh_request = sample_request(Some(unix_now_secs().saturating_add(600)));

        resolver.store_request(stale_request.requested_url.as_ref(), &stale_request);
        resolver.store_prepared_request(&fresh_request);

        let cached = resolver
            .lookup_cached_request(stale_request.requested_url.as_ref())
            .expect("merged cached request");

        assert_eq!(
            cached.prepared.expires_at_unix(),
            fresh_request.prepared.expires_at_unix()
        );
    }

    #[test]
    fn failed_playback_source_is_removed_before_fresh_acquisition() {
        let resolver = MediaResolver::new().expect("resolver");
        let request = sample_request(Some(unix_now_secs().saturating_add(600)));
        resolver.store_request(request.requested_url.as_ref(), &request);
        resolver.store_prepared_request(&request);

        resolver.invalidate_cached_playback(&request);

        assert!(
            resolver
                .lookup_cached_request(request.requested_url.as_ref())
                .is_none()
        );
        assert!(resolver.lookup_prepared_request(&request).is_none());
    }

    #[test]
    fn transient_sources_refresh_when_prepared_cache_expired() {
        let mut request = sample_request(None);
        for provider_id in ["soundcloud", "x", "niconico", "bandcamp", "twitch"] {
            request.provider_id = provider_id.into();
            assert!(
                should_refresh_on_prepare(&request),
                "{provider_id} should refresh immediately before playback"
            );
            assert_eq!(prepared_cache_ttl(&request), TRANSIENT_PREPARED_CACHE_TTL);
        }

        request.provider_id = "youtube".into();
        assert!(!should_refresh_on_prepare(&request));
    }

    #[tokio::test]
    async fn inflight_leases_remove_only_after_the_last_waiter_drops() {
        let resolver = MediaResolver::new().expect("resolver");
        let first = resolver.acquire_inflight(&resolver.inner.inflight, "same-key".to_owned());
        let second = resolver.acquire_inflight(&resolver.inner.inflight, "same-key".to_owned());
        assert_eq!(resolver.inner.inflight.len(), 1);

        drop(first);
        assert_eq!(resolver.inner.inflight.len(), 1);

        drop(second);
        assert_eq!(resolver.inner.inflight.len(), 0);
    }

    #[tokio::test]
    async fn canceled_like_lease_cannot_remove_a_replacement_gate() {
        let resolver = MediaResolver::new().expect("resolver");
        let first = resolver.acquire_inflight(&resolver.inner.inflight, "same-key".to_owned());
        let second = resolver.acquire_inflight(&resolver.inner.inflight, "same-key".to_owned());
        drop(first);

        let third = resolver.acquire_inflight(&resolver.inner.inflight, "same-key".to_owned());
        assert_eq!(resolver.inner.inflight.len(), 1);

        drop(second);
        assert_eq!(resolver.inner.inflight.len(), 1);
        drop(third);
        assert_eq!(resolver.inner.inflight.len(), 0);
    }
}
