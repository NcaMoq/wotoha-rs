use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Deserializer};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, OnceCell, OwnedMutexGuard, Semaphore},
    time::timeout,
};
use wotoha_contracts::PlaybackFailureKind;
use wotoha_core::{
    PreparedHeader, PreparedRangeMode, PreparedSource, TrackMetadata, TrackRequest,
    operational_metrics::{
        MAX_YTDLP_HTTP_REQUEST_DETAILS, YtDlpHttpRequestDetail, YtDlpHttpRequestKind,
        YtDlpWorkerProfile,
    },
};

mod managed;

use managed::{BackendSelection, ToolchainSelection};
pub use managed::{
    BackendSelection as YtDlpBackendSelection, ToolchainSelection as YtDlpToolchain, YtDlpOrigin,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);
const QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_CONCURRENCY: usize = 2;
const MAX_STDOUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 8;
const MAX_HEADER_VALUE_BYTES: usize = 1024;
const TRANSIENT_EXTRACTION_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(200), Duration::from_millis(500)];
const YOUTUBE_RANGE_CHUNK_SIZE: u64 = 11_862_014;
const FAST_YOUTUBE_EXTRACTOR_ARGS: &str = "youtube:skip=hls,dash";
const DEFAULT_YOUTUBE_CLIENT: &str = "visionos";
const MAX_YOUTUBE_CLIENT_BYTES: usize = 32;
const PYTHON_WORKER_SCRIPT: &str = include_str!("yt_dlp_worker.py");
const MAX_WORKER_LINE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum YtDlpSite {
    YouTube,
    SoundCloud,
    X,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum YtDlpBackend {
    Cli,
    PythonWorker,
}

impl YtDlpSite {
    fn provider_id(self) -> &'static str {
        match self {
            Self::YouTube => "youtube",
            Self::SoundCloud => "soundcloud",
            Self::X => "x",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::YouTube => "YouTube",
            Self::SoundCloud => "SoundCloud",
            Self::X => "X",
        }
    }

    fn from_provider_id(provider_id: &str) -> Result<Self, YtDlpError> {
        match provider_id {
            "youtube" => Ok(Self::YouTube),
            "soundcloud" => Ok(Self::SoundCloud),
            "x" => Ok(Self::X),
            _ => Err(YtDlpError::UnsupportedProvider),
        }
    }
}

pub fn resolve_error(site: YtDlpSite, error: YtDlpError) -> crate::ResolveError {
    if site == YtDlpSite::X && is_x_missing_video_error(&error) {
        return crate::ResolveError::Parse("X tweet did not expose playable media".to_owned());
    }
    crate::ResolveError::YtDlp {
        provider: site.label(),
        source: error,
    }
}

fn is_x_missing_video_error(error: &YtDlpError) -> bool {
    let YtDlpError::Failed { message, .. } = error else {
        return matches!(error, YtDlpError::MissingUrl);
    };
    let message = message.to_ascii_lowercase();
    [
        "x tweet did not expose playable media",
        "no video could be found in this tweet",
        "no video found in this tweet",
        "tweet does not contain a video",
        "tweet doesn't contain a video",
        "no video formats found",
        "yt-dlp returned no playable video",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

static YTDLP_SLOTS: OnceLock<Semaphore> = OnceLock::new();
static PYTHON_WORKERS: OnceCell<Arc<PythonWorkerPool>> = OnceCell::const_new();
type LoggedBackendIdentity = (PathBuf, String, &'static str);
type ManagedWorkerFailureKey = (PathBuf, String);
static LOGGED_TOOLCHAINS: OnceLock<std::sync::Mutex<HashMap<&'static str, LoggedBackendIdentity>>> =
    OnceLock::new();
static MANAGED_WORKER_START_FAILURES: OnceLock<
    std::sync::Mutex<HashMap<ManagedWorkerFailureKey, Instant>>,
> = OnceLock::new();

const MANAGED_WORKER_FAILURE_BACKOFF: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, thiserror::Error)]
pub enum YtDlpError {
    #[error("yt-dlp executable is not configured")]
    NotConfigured,
    #[error("yt-dlp path must be absolute: {0}")]
    RelativePath(String),
    #[error("managed yt-dlp version at {path} failed SHA-256 verification")]
    UnverifiedManagedTool { path: String },
    #[error("yt-dlp is unavailable at {path}: {source}")]
    Unavailable {
        path: String,
        source: std::io::Error,
    },
    #[error("yt-dlp queue timed out after {0:?}")]
    Busy(Duration),
    #[error("yt-dlp timed out after {0:?}")]
    Timeout(Duration),
    #[error("yt-dlp failed with status {status}: {message}")]
    Failed { status: String, message: String },
    #[error("yt-dlp returned more than {limit} bytes on {stream}")]
    OutputTooLarge { stream: &'static str, limit: usize },
    #[error("yt-dlp returned invalid JSON: {0}")]
    InvalidJson(serde_json::Error),
    #[error("yt-dlp did not return a playable URL")]
    MissingUrl,
    #[error("yt-dlp did not return a media id")]
    MissingId,
    #[error("yt-dlp provider is unsupported")]
    UnsupportedProvider,
    #[error("yt-dlp returned an unsafe HTTP header")]
    UnsafeHeaders,
    #[error("invalid yt-dlp cookies file: {0}")]
    CookiesFile(String),
    #[error(
        "yt-dlp Python worker requires a configured Python executable and expected API version"
    )]
    PythonWorkerConfiguration,
    #[error("yt-dlp Python worker could not start or communicate safely")]
    PythonWorkerUnavailable,
    #[error("yt-dlp Python worker returned an invalid response")]
    PythonWorkerProtocol,
    #[error("WOTOHA_YTDLP_YOUTUBE_CLIENT must be empty or match [a-z0-9_]{{1,32}}")]
    YoutubeClientConfiguration,
}

impl YtDlpError {
    pub fn playback_failure_kind(&self) -> Option<PlaybackFailureKind> {
        let YtDlpError::Failed { message, .. } = self else {
            return None;
        };
        Some(classify_failure_message(message))
    }
}

#[derive(Debug, Deserialize)]
struct YtDlpInfo {
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    id: Option<String>,
    #[serde(default)]
    title: String,
    uploader: Option<String>,
    channel: Option<String>,
    webpage_url: Option<String>,
    thumbnail: Option<String>,
    duration: Option<f64>,
    #[serde(default)]
    is_live: bool,
    url: Option<String>,
    protocol: Option<String>,
    http_headers: Option<HashMap<String, String>>,
    filesize: Option<u64>,
    filesize_approx: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_available_at")]
    available_at: Option<u64>,
    #[serde(default)]
    entries: Option<Vec<serde_json::Value>>,
}

fn deserialize_optional_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        serde_json::Value::String(value) if !value.is_empty() => Some(value),
        serde_json::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }))
}

fn deserialize_available_at<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(serde_json::Value::Number(number)) = value else {
        return Ok(None);
    };
    if let Some(seconds) = number.as_u64() {
        return Ok(Some(seconds));
    }
    let Some(seconds) = number.as_f64() else {
        return Ok(None);
    };
    if !seconds.is_finite() || seconds < 0.0 {
        return Ok(None);
    }
    let rounded = seconds.ceil();
    if rounded >= u64::MAX as f64 {
        return Ok(None);
    }
    Ok(Some(rounded as u64))
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum YoutubeExtractionPass {
    ConfiguredClient(String),
    DefaultClients,
    FullFormat,
}

impl YoutubeExtractionPass {
    fn extractor_args(&self) -> Option<String> {
        match self {
            Self::ConfiguredClient(client) => {
                Some(format!("youtube:player_client={client};skip=hls,dash"))
            }
            Self::DefaultClients => Some(FAST_YOUTUBE_EXTRACTOR_ARGS.to_owned()),
            Self::FullFormat => None,
        }
    }

    fn full_format(&self) -> bool {
        matches!(self, Self::FullFormat)
    }
}

#[derive(Debug, Deserialize)]
struct PythonWorkerResponse {
    id: u64,
    ok: bool,
    info: Option<YtDlpInfo>,
    error: Option<String>,
    api_extract_ms: Option<f64>,
    startup_ms: Option<f64>,
    import_ms: Option<f64>,
    version: Option<String>,
    request_handler: Option<String>,
    profile: Option<PythonWorkerProfileResponse>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PythonWorkerProfileResponse {
    http_requests: u64,
    http_open_us: u64,
    http_body_read_us: u64,
    dns_calls: u64,
    dns_us: u64,
    tcp_connect_calls: u64,
    tcp_connect_us: u64,
    tls_handshakes: u64,
    tls_us: u64,
    js_solver_calls: u64,
    js_solver_us: u64,
    js_runtime_calls: u64,
    js_runtime_us: u64,
    cpu_user_us: u64,
    cpu_system_us: u64,
    child_cpu_user_us: u64,
    child_cpu_system_us: u64,
    rss_highwater_kb: u64,
    child_rss_highwater_kb: u64,
    youtube_requests: u64,
    media_cdn_requests: u64,
    other_requests: u64,
    http_request_details: Vec<PythonHttpRequestDetail>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PythonHttpRequestDetail {
    kind: String,
    status_code: u16,
    open_us: u64,
    body_read_us: u64,
}

struct PythonWorkerPool {
    workers: Vec<Arc<Mutex<Option<PythonWorker>>>>,
    next_worker: AtomicUsize,
}

struct PythonWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    request_id: u64,
    selection_path: PathBuf,
    selection_version: String,
}

struct PythonWorkerLease {
    guard: OwnedMutexGuard<Option<PythonWorker>>,
    reusable: bool,
}

impl Drop for PythonWorkerLease {
    fn drop(&mut self) {
        if !self.reusable {
            // Dropping PythonWorker also drops its child handle, which has
            // kill_on_drop enabled. This prevents a cancelled exchange from
            // leaving a stale response in the pooled worker's stdout stream.
            *self.guard = None;
        }
    }
}

pub async fn probe(raw_url: &str, site: YtDlpSite) -> Result<TrackRequest, YtDlpError> {
    let toolchain = managed::resolve_toolchain().await?;
    let info = match site {
        YtDlpSite::YouTube => extract_with_format_fallback(raw_url, &toolchain, None, true).await?,
        YtDlpSite::SoundCloud | YtDlpSite::X => {
            extract_site_with_transient_retry(raw_url, &toolchain, None, true).await?
        }
    };
    track_request_from_info(raw_url, info, site)
}

pub async fn refresh(request: &TrackRequest) -> Result<TrackRequest, YtDlpError> {
    let site = YtDlpSite::from_provider_id(request.provider_id.as_ref())?;
    let toolchain = managed::resolve_toolchain().await?;
    let mut refreshed = track_request_from_info(
        request.requested_url.as_ref(),
        match site {
            YtDlpSite::YouTube => {
                extract_with_format_fallback(request.canonical_url.as_ref(), &toolchain, None, true)
                    .await?
            }
            YtDlpSite::SoundCloud | YtDlpSite::X => {
                extract_site_with_transient_retry(
                    request.canonical_url.as_ref(),
                    &toolchain,
                    None,
                    true,
                )
                .await?
            }
        },
        site,
    )?;
    if site == YtDlpSite::YouTube {
        refreshed.metadata = request.metadata.clone();
    }
    Ok(refreshed)
}

async fn extract_site_with_transient_retry(
    raw_url: &str,
    toolchain: &ToolchainSelection,
    backend: Option<YtDlpBackend>,
    allow_fallback: bool,
) -> Result<YtDlpInfo, YtDlpError> {
    retry_transient_with_delays(|| {
        extract_with_toolchain(raw_url, None, false, toolchain, backend, allow_fallback)
    })
    .await
}

async fn retry_transient_with_delays<F, Fut>(mut attempt: F) -> Result<YtDlpInfo, YtDlpError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<YtDlpInfo, YtDlpError>>,
{
    for (retry_number, delay) in TRANSIENT_EXTRACTION_RETRY_DELAYS.into_iter().enumerate() {
        match attempt().await {
            Err(error) if is_transient_extraction_error(&error) => {
                tracing::debug!(
                    reason = "transient_provider_error",
                    retry = retry_number + 1,
                    "retrying yt-dlp extraction"
                );
                tokio::time::sleep(delay).await;
            }
            result => return result,
        }
    }
    attempt().await
}

fn is_transient_extraction_error(error: &YtDlpError) -> bool {
    let YtDlpError::Failed { message, .. } = error else {
        return false;
    };
    let message = message.to_ascii_lowercase();
    [
        "unable to extract client id",
        "remote end closed connection",
        "connection reset by peer",
        "connection aborted",
        "connection refused",
        "connection timed out",
        "temporary failure in name resolution",
        "name or service not known",
        "network is unreachable",
        "network unreachable",
        "transient connection error",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

async fn extract_with_format_fallback(
    raw_url: &str,
    toolchain: &ToolchainSelection,
    backend: Option<YtDlpBackend>,
    allow_fallback: bool,
) -> Result<YtDlpInfo, YtDlpError> {
    let client = configured_youtube_client()?;
    run_youtube_passes(client, |pass| async move {
        let extractor_args = pass.extractor_args();
        extract_with_toolchain(
            raw_url,
            extractor_args.as_deref(),
            pass.full_format(),
            toolchain,
            backend,
            allow_fallback,
        )
        .await
    })
    .await
}

fn configured_youtube_client() -> Result<Option<String>, YtDlpError> {
    let client = match env::var("WOTOHA_YTDLP_YOUTUBE_CLIENT") {
        Ok(client) => Some(client),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => return Err(YtDlpError::YoutubeClientConfiguration),
    };
    parse_youtube_client(client)
}

fn parse_youtube_client(configured: Option<String>) -> Result<Option<String>, YtDlpError> {
    let client = configured.unwrap_or_else(|| DEFAULT_YOUTUBE_CLIENT.to_owned());
    if client.is_empty() {
        return Ok(None);
    }
    if client.len() > MAX_YOUTUBE_CLIENT_BYTES
        || !client
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(YtDlpError::YoutubeClientConfiguration);
    }
    Ok(Some(client))
}

async fn run_youtube_passes<F, Fut>(
    configured_client: Option<String>,
    mut extract: F,
) -> Result<YtDlpInfo, YtDlpError>
where
    F: FnMut(YoutubeExtractionPass) -> Fut,
    Fut: std::future::Future<Output = Result<YtDlpInfo, YtDlpError>>,
{
    if let Some(client) = configured_client {
        match extract(YoutubeExtractionPass::ConfiguredClient(client)).await {
            Ok(info) if info.url.as_deref().is_some_and(|url| !url.is_empty()) => return Ok(info),
            Ok(_) => tracing::debug!(
                reason = "missing_playable_format",
                "configured YouTube client returned no playable format; trying default clients"
            ),
            Err(error) if should_stop_youtube_pass_fallback(&error) => return Err(error),
            Err(_) => tracing::debug!("configured YouTube client failed; trying default clients"),
        }
        wotoha_core::operational_metrics::operational_metrics().record_yt_dlp_format_fallback();
    }

    match extract(YoutubeExtractionPass::DefaultClients).await {
        Ok(info) if info.url.as_deref().is_some_and(|url| !url.is_empty()) => Ok(info),
        Ok(_) => {
            wotoha_core::operational_metrics::operational_metrics().record_yt_dlp_format_fallback();
            tracing::debug!(
                reason = "missing_playable_format",
                "YouTube fast extraction returned no playable format; retrying once with full format discovery"
            );
            extract(YoutubeExtractionPass::FullFormat).await
        }
        Err(error) if should_retry_with_full_format_discovery(&error) => {
            wotoha_core::operational_metrics::operational_metrics().record_yt_dlp_format_fallback();
            tracing::debug!(
                reason = "requested_format_unavailable",
                "YouTube fast extraction found no requested format; retrying once with full format discovery"
            );
            extract(YoutubeExtractionPass::FullFormat).await
        }
        Err(error) => Err(error),
    }
}

fn should_stop_youtube_pass_fallback(error: &YtDlpError) -> bool {
    if matches!(error, YtDlpError::Busy(_) | YtDlpError::Timeout(_))
        || is_transient_extraction_error(error)
    {
        return true;
    }
    let YtDlpError::Failed { message, .. } = error else {
        return false;
    };
    let message = message.to_ascii_lowercase();
    ["429", "too many requests", "rate limit", "rate-limit"]
        .iter()
        .any(|marker| message.contains(marker))
}

async fn extract_with_toolchain(
    raw_url: &str,
    extractor_args: Option<&str>,
    full_format: bool,
    toolchain: &ToolchainSelection,
    backend_override: Option<YtDlpBackend>,
    allow_fallback: bool,
) -> Result<YtDlpInfo, YtDlpError> {
    let slots = YTDLP_SLOTS.get_or_init(|| Semaphore::new(concurrency()));
    let _permit = timeout(QUEUE_TIMEOUT, slots.acquire())
        .await
        .map_err(|_| YtDlpError::Busy(QUEUE_TIMEOUT))?
        .expect("yt-dlp semaphore stays open");
    let backend = match backend_override {
        Some(backend) => backend,
        None if python_worker_requested()? => YtDlpBackend::PythonWorker,
        None => YtDlpBackend::Cli,
    };
    if backend == YtDlpBackend::PythonWorker {
        let managed_start_backoff = toolchain.python.origin == YtDlpOrigin::Managed
            && managed_worker_start_failure_is_recent(&toolchain.python);
        if managed_start_backoff && allow_fallback {
            log_backend_selection("python-worker", &toolchain.image_python);
        } else {
            log_backend_selection("python-worker", &toolchain.python);
        }
        let mut result = if managed_start_backoff && allow_fallback {
            Err(YtDlpError::PythonWorkerUnavailable)
        } else {
            extract_with_python_worker(raw_url, extractor_args, full_format, &toolchain.python)
                .await
        };
        if allow_fallback
            && toolchain.python.origin == YtDlpOrigin::Managed
            && result.as_ref().is_err_and(is_worker_start_failure)
        {
            log_backend_selection("python-worker", &toolchain.image_python);
            managed::warn_managed_once(
                format!("python-worker:{}", toolchain.python.version),
                &format!(
                    "managed yt-dlp Python worker {} did not start; using image version",
                    toolchain.python.version
                ),
            );
            result = extract_with_python_worker(
                raw_url,
                extractor_args,
                full_format,
                &toolchain.image_python,
            )
            .await;
        }
        return match result {
            Ok(info) => Ok(info),
            Err(error) if allow_fallback && should_fallback_to_cli(&error) => {
                log_backend_selection("cli", &toolchain.cli);
                tracing::warn!(
                    reason = "python_worker_unavailable",
                    "yt-dlp Python worker unavailable; retrying once through the CLI backend"
                );
                wotoha_core::operational_metrics::operational_metrics()
                    .record_yt_dlp_worker_cli_fallback();
                extract_with_cli(raw_url, extractor_args, &toolchain.cli).await
            }
            Err(error) => Err(error),
        };
    }
    log_backend_selection("cli", &toolchain.cli);
    extract_with_cli(raw_url, extractor_args, &toolchain.cli).await
}

async fn extract_with_cli(
    raw_url: &str,
    extractor_args: Option<&str>,
    selection: &BackendSelection,
) -> Result<YtDlpInfo, YtDlpError> {
    let stdout = run_command(
        &selection.path,
        arguments(raw_url, cookies_file()?, extractor_args),
        extraction_timeout(),
    )
    .await?;
    serde_json::from_slice(&stdout).map_err(YtDlpError::InvalidJson)
}

fn should_fallback_to_cli(error: &YtDlpError) -> bool {
    matches!(
        error,
        YtDlpError::PythonWorkerConfiguration
            | YtDlpError::PythonWorkerUnavailable
            | YtDlpError::PythonWorkerProtocol
    )
}

fn python_worker_requested() -> Result<bool, YtDlpError> {
    parse_python_worker_backend(env::var("WOTOHA_YTDLP_BACKEND").ok().as_deref())
}

fn parse_python_worker_backend(backend: Option<&str>) -> Result<bool, YtDlpError> {
    match backend {
        None | Some("cli") => Ok(false),
        Some("python-worker") => Ok(true),
        Some(_) => Err(YtDlpError::PythonWorkerConfiguration),
    }
}

fn is_worker_start_failure(error: &YtDlpError) -> bool {
    matches!(
        error,
        YtDlpError::PythonWorkerConfiguration
            | YtDlpError::PythonWorkerUnavailable
            | YtDlpError::PythonWorkerProtocol
    )
}

fn remember_managed_worker_start_failure(selection: &BackendSelection) {
    let failures = MANAGED_WORKER_START_FAILURES.get_or_init(Default::default);
    failures
        .lock()
        .expect("yt-dlp worker failure cache lock poisoned")
        .insert(
            (selection.path.clone(), selection.version.clone()),
            Instant::now(),
        );
}

fn managed_worker_start_failure_is_recent(selection: &BackendSelection) -> bool {
    let failures = MANAGED_WORKER_START_FAILURES.get_or_init(Default::default);
    let now = Instant::now();
    let mut failures = failures
        .lock()
        .expect("yt-dlp worker failure cache lock poisoned");
    failures.retain(|_, failed_at| worker_start_failure_is_recent(*failed_at, now));
    failures.contains_key(&(selection.path.clone(), selection.version.clone()))
}

fn worker_start_failure_is_recent(failed_at: Instant, now: Instant) -> bool {
    now.duration_since(failed_at) < MANAGED_WORKER_FAILURE_BACKOFF
}

fn log_backend_selection(backend: &'static str, selection: &BackendSelection) -> bool {
    let logged = LOGGED_TOOLCHAINS.get_or_init(Default::default);
    let identity = (
        selection.path.clone(),
        selection.version.clone(),
        selection.origin.as_str(),
    );
    let changed = {
        let mut logged = logged.lock().expect("yt-dlp selection log lock poisoned");
        if logged.get(backend) == Some(&identity) {
            false
        } else {
            logged.insert(backend, identity);
            true
        }
    };
    if changed {
        tracing::info!(
            backend,
            version = %selection.version,
            origin = selection.origin.as_str(),
            "selected yt-dlp version"
        );
    }
    changed
}

async fn extract_with_python_worker(
    raw_url: &str,
    extractor_args: Option<&str>,
    full_format: bool,
    selection: &BackendSelection,
) -> Result<YtDlpInfo, YtDlpError> {
    let pool = PYTHON_WORKERS
        .get_or_init(|| async { Arc::new(PythonWorkerPool::start(concurrency())) })
        .await;
    pool.extract(raw_url, extractor_args, full_format, selection)
        .await
}

impl PythonWorkerPool {
    fn start(worker_count: usize) -> Self {
        let workers = (0..worker_count)
            .map(|_| Arc::new(Mutex::new(None)))
            .collect();
        Self {
            workers,
            next_worker: AtomicUsize::new(0),
        }
    }

    async fn extract(
        &self,
        raw_url: &str,
        extractor_args: Option<&str>,
        full_format: bool,
        selection: &BackendSelection,
    ) -> Result<YtDlpInfo, YtDlpError> {
        let mut worker = PythonWorkerLease {
            guard: self.lock_available_worker().await,
            reusable: false,
        };
        let selection_changed = worker.guard.as_ref().is_none_or(|current| {
            managed::worker_selection_changed(
                &current.selection_path,
                &current.selection_version,
                selection,
            )
        });
        if selection_changed {
            let replacement = match PythonWorker::start(selection).await {
                Ok(replacement) => replacement,
                Err(error) => {
                    if selection.origin == YtDlpOrigin::Managed {
                        remember_managed_worker_start_failure(selection);
                    }
                    return Err(error);
                }
            };
            if let Some(mut old) = worker.guard.replace(replacement) {
                old.stop().await;
            }
        }
        let result = worker
            .guard
            .as_mut()
            .expect("worker was started")
            .extract(raw_url, extractor_args, full_format)
            .await;
        worker.reusable = !matches!(
            &result,
            Err(YtDlpError::PythonWorkerUnavailable)
                | Err(YtDlpError::PythonWorkerProtocol)
                | Err(YtDlpError::Timeout(_))
        );
        result
    }

    async fn lock_available_worker(&self) -> OwnedMutexGuard<Option<PythonWorker>> {
        loop {
            let start = self.next_worker.fetch_add(1, Ordering::Relaxed);
            for offset in 0..self.workers.len() {
                let index = (start + offset) % self.workers.len();
                if let Ok(guard) = Arc::clone(&self.workers[index]).try_lock_owned() {
                    return guard;
                }
            }
            tokio::task::yield_now().await;
        }
    }
}

impl PythonWorker {
    async fn start(selection: &BackendSelection) -> Result<Self, YtDlpError> {
        let python = python_path()?;
        let expected_version = &selection.version;
        let cookies = cookies_file()?;
        let deno = deno_path();
        let mut child = Command::new(python)
            .arg("-I")
            .arg("-B")
            .arg("-u")
            .arg("-c")
            .arg(PYTHON_WORKER_SCRIPT)
            .arg(
                selection
                    .python_zipapp
                    .as_ref()
                    .map_or_else(String::new, |path| path.display().to_string()),
            )
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| YtDlpError::PythonWorkerUnavailable)?;
        let stdin = child
            .stdin
            .take()
            .ok_or(YtDlpError::PythonWorkerUnavailable)?;
        let stdout = child
            .stdout
            .take()
            .ok_or(YtDlpError::PythonWorkerUnavailable)?;
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut discard = [0; 8192];
                while stderr.read(&mut discard).await.unwrap_or(0) > 0 {}
            });
        }
        let mut worker = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            request_id: 0,
            selection_path: selection.path.clone(),
            selection_version: selection.version.clone(),
        };
        let init = serde_json::json!({
            "op": "init",
            "id": 0,
            "cookies_file": cookies.map(|path| path.to_string_lossy().into_owned()),
            "deno_path": deno.map(|path| path.to_string_lossy().into_owned()),
        });
        let init_bytes = serde_json::to_vec(&init).map_err(|_| YtDlpError::PythonWorkerProtocol)?;
        let startup_started = Instant::now();
        let response = timeout(extraction_timeout(), async {
            worker.stdin.write_all(&init_bytes).await.map_err(|_| ())?;
            worker.stdin.write_all(b"\n").await.map_err(|_| ())?;
            worker.stdin.flush().await.map_err(|_| ())?;
            read_worker_response(&mut worker.stdout).await
        })
        .await
        .map_err(|_| YtDlpError::PythonWorkerUnavailable)?
        .map_err(|_| YtDlpError::PythonWorkerUnavailable)?;
        let response: PythonWorkerResponse =
            serde_json::from_slice(&response).map_err(|_| YtDlpError::PythonWorkerProtocol)?;
        if response.id != 0 || !response.ok || response.version.as_deref() != Some(expected_version)
        {
            let _ = worker.child.kill().await;
            let _ = worker.child.wait().await;
            return Err(YtDlpError::PythonWorkerConfiguration);
        }
        let startup_elapsed = startup_started.elapsed();
        let metrics = wotoha_core::operational_metrics::operational_metrics();
        metrics.observe_yt_dlp_worker_startup(startup_elapsed);
        if let Some(import_ms) = response
            .import_ms
            .filter(|value| value.is_finite() && *value >= 0.0)
        {
            metrics.observe_yt_dlp_worker_import(Duration::from_secs_f64(import_ms / 1000.0));
        }
        if let Some(handler) = response.request_handler.as_deref() {
            metrics.record_yt_dlp_worker_handler(handler);
            tracing::debug!(
                request_handler = handler,
                "yt-dlp worker selected HTTP request handler"
            );
        }
        if let Some(reported_ms) = response
            .startup_ms
            .filter(|value| value.is_finite() && *value >= 0.0)
        {
            tracing::debug!(yt_dlp_python_version = %expected_version, worker_import_ms = reported_ms, "resident yt-dlp API worker initialized");
        }
        Ok(worker)
    }

    async fn extract(
        &mut self,
        raw_url: &str,
        extractor_args: Option<&str>,
        full_format: bool,
    ) -> Result<YtDlpInfo, YtDlpError> {
        self.request_id = self.request_id.wrapping_add(1).max(1);
        let request_id = self.request_id;
        let request =
            python_worker_extract_request(raw_url, request_id, extractor_args, full_format);
        let request_bytes =
            serde_json::to_vec(&request).map_err(|_| YtDlpError::PythonWorkerProtocol)?;
        let started_at = Instant::now();
        let exchange = async {
            self.stdin.write_all(&request_bytes).await.map_err(|_| ())?;
            self.stdin.write_all(b"\n").await.map_err(|_| ())?;
            self.stdin.flush().await.map_err(|_| ())?;
            read_worker_response(&mut self.stdout).await
        };
        let response_bytes = match timeout(extraction_timeout(), exchange).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(_)) => {
                self.stop().await;
                return Err(YtDlpError::PythonWorkerUnavailable);
            }
            Err(_) => {
                self.stop().await;
                return Err(YtDlpError::Timeout(extraction_timeout()));
            }
        };
        let ipc_elapsed = started_at.elapsed();
        wotoha_core::operational_metrics::operational_metrics()
            .observe_yt_dlp_worker_ipc(ipc_elapsed);
        let response: PythonWorkerResponse = match serde_json::from_slice(&response_bytes) {
            Ok(response) => response,
            Err(_) => {
                self.stop().await;
                return Err(YtDlpError::PythonWorkerProtocol);
            }
        };
        if response.id != request_id {
            self.stop().await;
            return Err(YtDlpError::PythonWorkerProtocol);
        }
        if let Some(milliseconds) = response
            .api_extract_ms
            .filter(|value| value.is_finite() && (0.0..=120_000.0).contains(value))
        {
            wotoha_core::operational_metrics::operational_metrics()
                .observe_yt_dlp_worker_api(Duration::from_secs_f64(milliseconds / 1000.0));
        }
        if let Some(profile) = response.profile {
            let mut http_request_details =
                [YtDlpHttpRequestDetail::default(); MAX_YTDLP_HTTP_REQUEST_DETAILS];
            let http_request_detail_count = profile
                .http_request_details
                .len()
                .min(MAX_YTDLP_HTTP_REQUEST_DETAILS);
            for (target, source) in http_request_details
                .iter_mut()
                .zip(profile.http_request_details.iter())
                .take(http_request_detail_count)
            {
                *target = YtDlpHttpRequestDetail {
                    kind: parse_http_request_kind(&source.kind),
                    status_code: source.status_code,
                    open_micros: source.open_us,
                    body_read_micros: source.body_read_us,
                };
            }
            wotoha_core::operational_metrics::operational_metrics().record_yt_dlp_worker_profile(
                YtDlpWorkerProfile {
                    extraction_count: 1,
                    http_requests: profile.http_requests,
                    http_open_micros: profile.http_open_us,
                    http_body_read_micros: profile.http_body_read_us,
                    dns_calls: profile.dns_calls,
                    dns_micros: profile.dns_us,
                    tcp_connect_calls: profile.tcp_connect_calls,
                    tcp_connect_micros: profile.tcp_connect_us,
                    tls_handshakes: profile.tls_handshakes,
                    tls_micros: profile.tls_us,
                    js_solver_calls: profile.js_solver_calls,
                    js_solver_micros: profile.js_solver_us,
                    js_runtime_calls: profile.js_runtime_calls,
                    js_runtime_micros: profile.js_runtime_us,
                    cpu_user_micros: profile.cpu_user_us,
                    cpu_system_micros: profile.cpu_system_us,
                    child_cpu_user_micros: profile.child_cpu_user_us,
                    child_cpu_system_micros: profile.child_cpu_system_us,
                    rss_highwater_kb: profile.rss_highwater_kb,
                    child_rss_highwater_kb: profile.child_rss_highwater_kb,
                    youtube_requests: profile.youtube_requests,
                    media_cdn_requests: profile.media_cdn_requests,
                    other_requests: profile.other_requests,
                    http_request_detail_count: http_request_detail_count as u8,
                    http_request_details,
                    ..YtDlpWorkerProfile::default()
                },
            );
        }
        if response.ok {
            response.info.ok_or(YtDlpError::PythonWorkerProtocol)
        } else {
            Err(YtDlpError::Failed {
                status: "python-worker".to_owned(),
                message: sanitize_python_worker_error(response.error.as_deref()),
            })
        }
    }

    async fn stop(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

fn python_worker_extract_request(
    raw_url: &str,
    id: u64,
    extractor_args: Option<&str>,
    full_format: bool,
) -> serde_json::Value {
    serde_json::json!({
        "op": "extract",
        "id": id,
        "url": raw_url,
        "extractor_args": extractor_args,
        "full_format": full_format,
    })
}

fn sanitize_python_worker_error(error: Option<&str>) -> String {
    match error {
        Some(
            "Sign in to confirm your age"
            | "Sign in required"
            | "Video unavailable in this region"
            | "HTTP Error 429: Too Many Requests"
            | "Requested format is not available"
            | "Unable to extract client id"
            | "Transient connection error"
            | "X tweet did not expose playable media"
            | "yt-dlp returned no playable video",
        ) => error.expect("matched Some value").to_owned(),
        _ => "yt-dlp Python API extraction failed".to_owned(),
    }
}

fn parse_http_request_kind(kind: &str) -> YtDlpHttpRequestKind {
    match kind {
        "youtube_player_api" => YtDlpHttpRequestKind::YouTubePlayerApi,
        "youtube_client_config" => YtDlpHttpRequestKind::YouTubeClientConfig,
        "youtube_webpage" => YtDlpHttpRequestKind::YouTubeWebpage,
        "youtube_initial_data" => YtDlpHttpRequestKind::YouTubeInitialData,
        "youtube_player_script" => YtDlpHttpRequestKind::YouTubePlayerScript,
        "media_cdn" => YtDlpHttpRequestKind::MediaCdn,
        _ => YtDlpHttpRequestKind::Other,
    }
}

fn python_path() -> Result<PathBuf, YtDlpError> {
    if let Some(path) = env::var_os("WOTOHA_YTDLP_PYTHON_PATH").map(PathBuf::from) {
        if path.is_absolute() && path.is_file() {
            return Ok(path);
        }
        return Err(YtDlpError::PythonWorkerConfiguration);
    }
    [
        Path::new("/usr/bin/python3"),
        Path::new("/usr/local/bin/python3"),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .map(Path::to_path_buf)
    .ok_or(YtDlpError::PythonWorkerConfiguration)
}

async fn read_worker_response<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, ()> {
    let mut output = Vec::new();
    loop {
        let (count, newline) = {
            let available = reader.fill_buf().await.map_err(|_| ())?;
            if available.is_empty() {
                return Err(());
            }
            let count = available
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(available.len(), |index| index + 1);
            if output.len().saturating_add(count) > MAX_WORKER_LINE_BYTES {
                return Err(());
            }
            output.extend_from_slice(&available[..count]);
            (count, available[count - 1] == b'\n')
        };
        reader.consume(count);
        if newline {
            output.pop();
            return Ok(output);
        }
    }
}

async fn run_command(
    executable: &Path,
    arguments: Vec<String>,
    timeout_duration: Duration,
) -> Result<Vec<u8>, YtDlpError> {
    run_command_with_limits(
        executable,
        arguments,
        timeout_duration,
        MAX_STDOUT_BYTES,
        MAX_STDERR_BYTES,
    )
    .await
}

async fn run_command_with_limits(
    executable: &Path,
    arguments: Vec<String>,
    timeout_duration: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<Vec<u8>, YtDlpError> {
    let mut command = Command::new(executable);
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for argument in arguments {
        command.arg(argument);
    }
    let started_at = Instant::now();
    let mut child = command.spawn().map_err(|source| YtDlpError::Unavailable {
        path: executable.display().to_string(),
        source,
    })?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let work = async {
        let status = async { child.wait().await.map_err(CappedReadError::Io) };
        tokio::try_join!(
            status,
            read_capped(stdout, stdout_limit, "stdout"),
            read_capped(stderr, stderr_limit, "stderr")
        )
    };
    let (status, stdout, stderr) = match timeout(timeout_duration, work).await {
        Ok(Ok(output)) => output,
        Ok(Err(CappedReadError::Io(source))) => {
            kill_and_reap(&mut child).await;
            wotoha_core::operational_metrics::operational_metrics()
                .observe_yt_dlp_process(started_at.elapsed());
            return Err(YtDlpError::Unavailable {
                path: executable.display().to_string(),
                source,
            });
        }
        Ok(Err(CappedReadError::OutputTooLarge { stream, limit })) => {
            kill_and_reap(&mut child).await;
            wotoha_core::operational_metrics::operational_metrics()
                .observe_yt_dlp_process(started_at.elapsed());
            return Err(YtDlpError::OutputTooLarge { stream, limit });
        }
        Err(_) => {
            kill_and_reap(&mut child).await;
            wotoha_core::operational_metrics::operational_metrics()
                .observe_yt_dlp_process(started_at.elapsed());
            return Err(YtDlpError::Timeout(timeout_duration));
        }
    };
    wotoha_core::operational_metrics::operational_metrics()
        .observe_yt_dlp_process(started_at.elapsed());
    if !status.success() {
        return Err(YtDlpError::Failed {
            status: status
                .code()
                .map_or_else(|| "signal".to_owned(), |code| code.to_string()),
            message: concise_stderr(&stderr),
        });
    }
    Ok(stdout)
}

async fn kill_and_reap(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

enum CappedReadError {
    Io(std::io::Error),
    OutputTooLarge { stream: &'static str, limit: usize },
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    stream: &'static str,
) -> Result<Vec<u8>, CappedReadError> {
    let mut output = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let count = reader.read(&mut chunk).await.map_err(CappedReadError::Io)?;
        if count == 0 {
            return Ok(output);
        }
        if output.len().saturating_add(count) > limit {
            return Err(CappedReadError::OutputTooLarge { stream, limit });
        }
        output.extend_from_slice(&chunk[..count]);
    }
}

fn arguments(raw_url: &str, cookies: Option<PathBuf>, extractor_args: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "--ignore-config".into(),
        "--dump-single-json".into(),
        "--no-playlist".into(),
        "--playlist-items".into(),
        "1".into(),
        "--skip-download".into(),
        "--no-warnings".into(),
        "--no-progress".into(),
        "--socket-timeout".into(),
        "10".into(),
        "--retries".into(),
        "1".into(),
        "--extractor-retries".into(),
        "1".into(),
        "--format".into(),
        "bestaudio[protocol^=http]/bestaudio/best".into(),
    ];
    if let Some(extractor_args) = extractor_args.filter(|value| !value.is_empty()) {
        args.push("--extractor-args".into());
        args.push(extractor_args.to_owned());
    }
    if let Some(cookies) = cookies {
        args.push("--cookies".into());
        args.push(cookies.display().to_string());
    }
    if let Some(deno) = deno_path() {
        args.push("--js-runtimes".into());
        args.push(format!("deno:{}", deno.display()));
    }
    args.push("--".into());
    args.push(raw_url.to_owned());
    args
}

fn should_retry_with_full_format_discovery(error: &YtDlpError) -> bool {
    let YtDlpError::Failed { message, .. } = error else {
        return matches!(error, YtDlpError::MissingUrl);
    };
    if error.playback_failure_kind() != Some(PlaybackFailureKind::TemporarySource) {
        return false;
    }

    let message = message.to_ascii_lowercase();
    if [
        "http error ",
        "http status code",
        "too many requests",
        "rate limit",
        "rate-limit",
        "not a bot",
    ]
    .iter()
    .any(|marker| message.contains(marker))
    {
        return false;
    }

    message.contains("requested format is not available")
        || message.contains("no video formats found")
        || message.contains("no formats found")
}

fn track_request_from_info(
    requested_url: &str,
    info: YtDlpInfo,
    site: YtDlpSite,
) -> Result<TrackRequest, YtDlpError> {
    let info = select_primary_video(info)?;
    let available_at = info.available_at;
    let stream_url = info
        .url
        .filter(|url| !url.is_empty())
        .ok_or(YtDlpError::MissingUrl)?;
    let info_id = info.id.filter(|id| !id.is_empty());
    let id = if site == YtDlpSite::X {
        x_status_id(requested_url).or(info_id)
    } else {
        info_id
    }
    .ok_or(YtDlpError::MissingId)?;
    let canonical_url = info
        .webpage_url
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| match site {
            YtDlpSite::YouTube => format!("https://www.youtube.com/watch?v={id}"),
            YtDlpSite::SoundCloud | YtDlpSite::X => requested_url.to_owned(),
        });
    let headers = sanitize_headers(info.http_headers)?;
    let expires_at_unix = url_query_u64(&stream_url, "expire");
    let content_length = info
        .filesize
        .or_else(|| url_query_u64(&stream_url, "clen"))
        .or(info.filesize_approx);
    let is_hls = info.is_live
        || info.protocol.as_deref().is_some_and(|p| p.contains("m3u8"))
        || stream_url.contains(".m3u8");
    let is_googlevideo = is_googlevideo_url(&stream_url);
    let prepared = if is_hls {
        PreparedSource::hls(stream_url, headers, expires_at_unix)
    } else {
        PreparedSource::http_with_range_mode(
            stream_url,
            headers,
            content_length,
            is_googlevideo.then_some(YOUTUBE_RANGE_CHUNK_SIZE),
            if is_googlevideo {
                PreparedRangeMode::QueryParam
            } else {
                PreparedRangeMode::Header
            },
            expires_at_unix,
        )
    }
    .with_available_at_unix(available_at);
    let author = info
        .uploader
        .filter(|v| !v.is_empty())
        .or_else(|| info.channel.filter(|v| !v.is_empty()))
        .unwrap_or_else(|| site.label().to_owned());
    let title = if info.title.trim().is_empty() {
        canonical_url.clone()
    } else {
        match site {
            YtDlpSite::X => sanitize_x_title(&info.title)
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| canonical_url.clone()),
            YtDlpSite::YouTube | YtDlpSite::SoundCloud => info.title,
        }
    };
    let duration = if info.is_live {
        None
    } else {
        info.duration
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= 24.0 * 60.0 * 60.0)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
    };
    let canonical_key = match site {
        YtDlpSite::YouTube => format!("youtube:video:{id}"),
        YtDlpSite::SoundCloud => format!("soundcloud:tracks:{id}"),
        YtDlpSite::X => format!("x:status:{id}"),
    };
    let thumbnail = info.thumbnail.and_then(|thumbnail| match site {
        YtDlpSite::SoundCloud => soundcloud_thumbnail(&thumbnail),
        YtDlpSite::YouTube | YtDlpSite::X => Some(thumbnail),
    });
    Ok(TrackRequest::new(
        site.provider_id(),
        canonical_key,
        requested_url.to_owned(),
        canonical_url.clone(),
        canonical_url.clone(),
        prepared,
        TrackMetadata::new(
            title,
            author,
            canonical_url,
            thumbnail.map(Arc::<str>::from),
            duration,
        ),
    ))
}

fn select_primary_video(mut info: YtDlpInfo) -> Result<YtDlpInfo, YtDlpError> {
    if info.url.as_deref().is_some_and(|url| !url.is_empty()) {
        return Ok(info);
    }
    for entry in info.entries.take().unwrap_or_default() {
        let Ok(candidate) = serde_json::from_value::<YtDlpInfo>(entry) else {
            continue;
        };
        if candidate.url.as_deref().is_some_and(|url| !url.is_empty()) {
            return Ok(candidate);
        }
    }
    Err(YtDlpError::MissingUrl)
}

fn x_status_id(raw_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw_url).ok()?;
    let segments = url.path_segments()?.collect::<Vec<_>>();
    (segments.len() >= 3 && segments[1] == "status" && !segments[2].is_empty())
        .then(|| segments[2].to_owned())
}

fn sanitize_x_title(raw: &str) -> Option<String> {
    let mut clean = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let http = lower.find("http://");
        let https = lower.find("https://");
        let start = match (http, https) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (Some(index), None) | (None, Some(index)) => Some(index),
            (None, None) => None,
        };
        let Some(start) = start else {
            clean.push_str(rest);
            break;
        };
        clean.push_str(&rest[..start]);
        let after_url = &rest[start..];
        rest = after_url
            .find(char::is_whitespace)
            .map_or("", |end| &after_url[end..]);
    }
    let title = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!title.is_empty()).then_some(title)
}

fn soundcloud_thumbnail(raw_url: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if host != "sndcdn.com" && !host.ends_with(".sndcdn.com") {
        return None;
    }
    let path = url.path();
    if path.to_ascii_lowercase().contains("default_avatar") {
        return None;
    }
    let resized_path = path
        .replace("-original.", "-t500x500.")
        .replace("-large.", "-t500x500.");
    if resized_path != path {
        url.set_path(&resized_path);
    }
    Some(url.to_string())
}

fn sanitize_headers(
    headers: Option<HashMap<String, String>>,
) -> Result<Vec<PreparedHeader>, YtDlpError> {
    const ALLOWED: &[&str] = &[
        "user-agent",
        "referer",
        "origin",
        "accept",
        "accept-language",
    ];
    let mut result = Vec::new();
    for (name, value) in headers.unwrap_or_default() {
        let normalized_name = name.to_ascii_lowercase();
        let is_sensitive = matches!(
            normalized_name.as_str(),
            "cookie" | "authorization" | "proxy-authorization" | "proxy-connection"
        ) || normalized_name.starts_with("proxy-");
        if is_sensitive || !ALLOWED.iter().any(|allowed| normalized_name == *allowed) {
            continue;
        }
        if value.contains(['\r', '\n']) || value.len() > MAX_HEADER_VALUE_BYTES {
            return Err(YtDlpError::UnsafeHeaders);
        }
        if result.len() >= MAX_HEADERS {
            return Err(YtDlpError::UnsafeHeaders);
        }
        result.push(PreparedHeader::new(name, value));
    }
    Ok(result)
}

pub async fn resolve_ytdlp_toolchain() -> Result<ToolchainSelection, YtDlpError> {
    managed::resolve_toolchain().await
}

pub async fn resolve_ytdlp_path() -> Result<PathBuf, YtDlpError> {
    Ok(managed::resolve_toolchain().await?.cli.path)
}

pub async fn probe_ytdlp_version_dir(
    raw_url: &str,
    backend: YtDlpBackend,
    directory: &Path,
) -> Result<TrackRequest, YtDlpError> {
    let selection = managed::verified_directory(directory).await?;
    let toolchain = ToolchainSelection {
        cli: selection.clone(),
        python: selection.clone(),
        image_python: selection,
    };
    let info = extract_with_format_fallback(raw_url, &toolchain, Some(backend), false).await?;
    track_request_from_info(raw_url, info, YtDlpSite::YouTube)
}

fn cookies_file() -> Result<Option<PathBuf>, YtDlpError> {
    let Some(path) = env::var_os("WOTOHA_YTDLP_COOKIES_FILE").map(PathBuf::from) else {
        return Ok(None);
    };
    if !path.is_absolute() || !path.is_file() {
        return Err(YtDlpError::CookiesFile(path.display().to_string()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(&path)
            .map_err(|_| YtDlpError::CookiesFile(path.display().to_string()))?
            .mode();
        if mode & 0o077 != 0 {
            return Err(YtDlpError::CookiesFile(path.display().to_string()));
        }
    }
    Ok(Some(path))
}
fn deno_path() -> Option<PathBuf> {
    env::var_os("WOTOHA_DENO_PATH")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .or_else(|| {
            let path = PathBuf::from("/app/tools/deno");
            path.is_file().then_some(path)
        })
}
fn extraction_timeout() -> Duration {
    env::var("WOTOHA_YTDLP_TIMEOUT_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| (5..=120).contains(v))
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_TIMEOUT)
}
fn concurrency() -> usize {
    env::var("WOTOHA_YTDLP_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| (1..=8).contains(v))
        .unwrap_or(DEFAULT_CONCURRENCY)
}
fn concise_stderr(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let compact = redact_urls(&compact);
    if compact.chars().count() <= 500 {
        compact
    } else {
        format!("{}…", compact.chars().take(500).collect::<String>())
    }
}

fn redact_urls(text: &str) -> String {
    let lowercase = text.to_ascii_lowercase();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let http = lowercase[cursor..]
            .find("http://")
            .map(|index| cursor + index);
        let https = lowercase[cursor..]
            .find("https://")
            .map(|index| cursor + index);
        let start = match (http, https) {
            (Some(left), Some(right)) => left.min(right),
            (Some(index), None) | (None, Some(index)) => index,
            (None, None) => {
                output.push_str(&text[cursor..]);
                break;
            }
        };
        output.push_str(&text[cursor..start]);
        let end = text[start..]
            .find(char::is_whitespace)
            .map_or(text.len(), |offset| start + offset);
        output.push_str("<url>");
        cursor = end;
    }
    output
}

fn classify_failure_message(message: &str) -> PlaybackFailureKind {
    let normalized = message.to_ascii_lowercase();
    if normalized.contains("confirm your age")
        || normalized.contains("age-restricted")
        || normalized.contains("age restricted")
    {
        return PlaybackFailureKind::AgeVerificationRequired;
    }
    if normalized.contains("sign in")
        || normalized.contains("authentication required")
        || normalized.contains("login required")
        || normalized.contains("members-only")
        || normalized.contains("members only")
    {
        return PlaybackFailureKind::AuthenticationRequired;
    }
    if normalized.contains("private video")
        || normalized.contains("video is private")
        || normalized.contains("video unavailable")
        || normalized.contains("not available in your country")
        || normalized.contains("geo-restricted")
        || normalized.contains("geoblocked")
    {
        return PlaybackFailureKind::AccessRestricted;
    }
    PlaybackFailureKind::TemporarySource
}
fn url_query_u64(raw_url: &str, key: &str) -> Option<u64> {
    reqwest::Url::parse(raw_url)
        .ok()?
        .query_pairs()
        .find(|(candidate, _)| candidate == key)
        .and_then(|(_, value)| value.parse().ok())
}
fn is_googlevideo_url(raw_url: &str) -> bool {
    reqwest::Url::parse(raw_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(url: Option<&str>) -> YtDlpInfo {
        serde_json::from_value(serde_json::json!({
            "id": "video-id",
            "title": "track",
            "url": url,
            "protocol": "https"
        }))
        .unwrap()
    }

    fn failed(message: &str) -> YtDlpError {
        YtDlpError::Failed {
            status: "1".to_owned(),
            message: message.to_owned(),
        }
    }

    #[test]
    fn youtube_client_configuration_defaults_disables_and_validates() {
        let too_long = "x".repeat(33);
        assert_eq!(
            parse_youtube_client(None).unwrap().as_deref(),
            Some("visionos")
        );
        assert_eq!(parse_youtube_client(Some(String::new())).unwrap(), None);
        assert_eq!(
            parse_youtube_client(Some("tvhtml5".to_owned())).unwrap(),
            Some("tvhtml5".to_owned())
        );
        for invalid in ["VisionOS", "client-name", "a.b", too_long.as_str()] {
            assert!(matches!(
                parse_youtube_client(Some(invalid.to_owned())),
                Err(YtDlpError::YoutubeClientConfiguration)
            ));
        }
    }

    #[tokio::test]
    async fn youtube_configured_client_failure_uses_the_default_pass() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let result = run_youtube_passes(Some("visionos".to_owned()), {
            let calls = Arc::clone(&calls);
            move |args| {
                let call_number = {
                    let mut calls = calls.lock().unwrap();
                    calls.push(args.clone());
                    calls.len()
                };
                async move {
                    if call_number == 1 {
                        Err(failed("ordinary extraction failure"))
                    } else {
                        Ok(info(Some("https://media.example.invalid/video")))
                    }
                }
            }
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                YoutubeExtractionPass::ConfiguredClient("visionos".to_owned()),
                YoutubeExtractionPass::DefaultClients,
            ]
        );
    }

    #[tokio::test]
    async fn youtube_passes_stop_for_rate_limit_timeout_and_transient_errors() {
        for error in [
            failed("HTTP Error 429: Too Many Requests"),
            YtDlpError::Timeout(Duration::from_secs(25)),
            failed("connection reset by peer"),
        ] {
            assert!(should_stop_youtube_pass_fallback(&error));
            let calls = Arc::new(std::sync::Mutex::new(0));
            let result = run_youtube_passes(Some("visionos".to_owned()), {
                let calls = Arc::clone(&calls);
                move |_| {
                    *calls.lock().unwrap() += 1;
                    let error = match &error {
                        YtDlpError::Busy(delay) => YtDlpError::Busy(*delay),
                        YtDlpError::Timeout(delay) => YtDlpError::Timeout(*delay),
                        YtDlpError::Failed { status, message } => YtDlpError::Failed {
                            status: status.clone(),
                            message: message.clone(),
                        },
                        _ => unreachable!(),
                    };
                    async move { Err(error) }
                }
            })
            .await;
            assert!(result.is_err());
            assert_eq!(*calls.lock().unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn youtube_full_format_pass_runs_only_after_default_format_failure() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let result = run_youtube_passes(None, {
            let calls = Arc::clone(&calls);
            move |args| {
                calls.lock().unwrap().push(args.clone());
                async move {
                    if args == YoutubeExtractionPass::DefaultClients {
                        Err(failed("Requested format is not available"))
                    } else {
                        Ok(info(Some("https://media.example.invalid/full")))
                    }
                }
            }
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                YoutubeExtractionPass::DefaultClients,
                YoutubeExtractionPass::FullFormat,
            ]
        );
    }

    #[test]
    fn every_youtube_pass_has_valid_cli_and_python_worker_arguments() {
        let passes = [
            YoutubeExtractionPass::ConfiguredClient("visionos".to_owned()),
            YoutubeExtractionPass::DefaultClients,
            YoutubeExtractionPass::FullFormat,
        ];
        let expected_args = [
            Some("youtube:player_client=visionos;skip=hls,dash"),
            Some(FAST_YOUTUBE_EXTRACTOR_ARGS),
            None,
        ];
        for (pass, expected) in passes.iter().zip(expected_args) {
            let cli = arguments(
                "https://www.youtube.com/watch?v=x",
                None,
                pass.extractor_args().as_deref(),
            );
            if let Some(expected) = expected {
                assert!(
                    cli.windows(2)
                        .any(|pair| { pair == ["--extractor-args", expected] })
                );
            } else {
                assert!(!cli.iter().any(|argument| argument == "--extractor-args"));
            }
            let worker = python_worker_extract_request(
                "https://www.youtube.com/watch?v=x",
                1,
                pass.extractor_args().as_deref(),
                pass.full_format(),
            );
            assert_eq!(
                worker["extractor_args"],
                expected
                    .map(serde_json::Value::from)
                    .unwrap_or(serde_json::Value::Null)
            );
            assert_eq!(worker["full_format"], pass.full_format());
        }
    }

    #[test]
    fn managed_worker_start_failures_are_cached_per_selection_for_ten_minutes() {
        let first = BackendSelection {
            path: PathBuf::from("/tools/versions/2026.12.28/yt-dlp"),
            version: "2026.12.28".to_owned(),
            origin: YtDlpOrigin::Managed,
            python_zipapp: Some(PathBuf::from("/tools/versions/2026.12.28/yt-dlp")),
        };
        let changed = BackendSelection {
            path: PathBuf::from("/tools/versions/2026.12.29/yt-dlp"),
            version: "2026.12.29".to_owned(),
            origin: YtDlpOrigin::Managed,
            python_zipapp: Some(PathBuf::from("/tools/versions/2026.12.29/yt-dlp")),
        };
        remember_managed_worker_start_failure(&first);
        assert!(managed_worker_start_failure_is_recent(&first));
        assert!(!managed_worker_start_failure_is_recent(&changed));

        let now = Instant::now();
        assert!(worker_start_failure_is_recent(
            now - Duration::from_secs(599),
            now
        ));
        assert!(!worker_start_failure_is_recent(
            now - MANAGED_WORKER_FAILURE_BACKOFF,
            now
        ));
    }

    #[test]
    fn selected_backend_logging_suppresses_unchanged_versions() {
        let first = BackendSelection {
            path: PathBuf::from("/tools/versions/2026.12.28/yt-dlp_linux"),
            version: "2026.12.28".to_owned(),
            origin: YtDlpOrigin::Managed,
            python_zipapp: None,
        };
        let changed = BackendSelection {
            path: PathBuf::from("/app/tools/yt-dlp-fallback"),
            version: "2026.07.23".to_owned(),
            origin: YtDlpOrigin::Image,
            python_zipapp: None,
        };
        assert!(log_backend_selection("yt-dlp-selection-test", &first));
        assert!(!log_backend_selection("yt-dlp-selection-test", &first));
        assert!(log_backend_selection("yt-dlp-selection-test", &changed));
    }

    #[test]
    fn python_worker_is_opt_in_and_rejects_unknown_backends() {
        assert!(!parse_python_worker_backend(None).unwrap());
        assert!(!parse_python_worker_backend(Some("cli")).unwrap());
        assert!(parse_python_worker_backend(Some("python-worker")).unwrap());
        assert!(matches!(
            parse_python_worker_backend(Some("unknown")),
            Err(YtDlpError::PythonWorkerConfiguration)
        ));
    }

    #[test]
    fn internal_request_profile_labels_are_low_cardinality_and_safe() {
        assert_eq!(
            parse_http_request_kind("youtube_player_api"),
            YtDlpHttpRequestKind::YouTubePlayerApi
        );
        assert_eq!(
            parse_http_request_kind("media_cdn"),
            YtDlpHttpRequestKind::MediaCdn
        );
        assert_eq!(
            parse_http_request_kind("https://example.test/path?signature=secret"),
            YtDlpHttpRequestKind::Other
        );
    }

    #[test]
    fn python_worker_error_payloads_are_allowlisted_before_logging_or_ui_use() {
        assert_eq!(
            sanitize_python_worker_error(Some("Sign in to confirm your age")),
            "Sign in to confirm your age"
        );
        assert_eq!(
            sanitize_python_worker_error(Some("https://media.test/path?signature=secret")),
            "yt-dlp Python API extraction failed"
        );
    }

    #[tokio::test]
    async fn python_worker_protocol_reads_one_bounded_json_line() {
        let (mut writer, reader) = tokio::io::duplex(128);
        let write = tokio::spawn(async move {
            writer.write_all(b"{\"id\":1}\n{\"id\":2}\n").await.unwrap();
        });
        let mut reader = BufReader::new(reader);
        assert_eq!(
            read_worker_response(&mut reader).await.unwrap(),
            b"{\"id\":1}"
        );
        assert_eq!(
            read_worker_response(&mut reader).await.unwrap(),
            b"{\"id\":2}"
        );
        write.await.unwrap();
    }

    #[tokio::test]
    async fn python_worker_protocol_rejects_oversized_lines() {
        let (mut writer, reader) = tokio::io::duplex(MAX_WORKER_LINE_BYTES + 8);
        let write = tokio::spawn(async move {
            let oversized = vec![b'x'; MAX_WORKER_LINE_BYTES + 1];
            writer.write_all(&oversized).await.unwrap();
            writer.write_all(b"\n").await.unwrap();
        });
        let mut reader = BufReader::new(reader);
        assert!(read_worker_response(&mut reader).await.is_err());
        write.await.unwrap();
    }

    #[tokio::test]
    async fn python_worker_pool_leases_distinct_slots_for_parallel_requests() {
        let pool = Arc::new(PythonWorkerPool {
            workers: vec![Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None))],
            next_worker: AtomicUsize::new(0),
        });
        let first = pool.lock_available_worker().await;
        let second = pool.lock_available_worker().await;
        assert!(!std::ptr::eq(&*first, &*second));

        let (sender, receiver) = tokio::sync::oneshot::channel();
        let waiting_pool = Arc::clone(&pool);
        let waiting = tokio::spawn(async move {
            let guard = waiting_pool.lock_available_worker().await;
            let _ = sender.send(());
            drop(guard);
        });
        assert!(timeout(Duration::from_millis(10), receiver).await.is_err());
        drop(first);
        waiting.await.unwrap();
    }

    #[test]
    fn forces_safe_single_track_arguments() {
        let args = arguments("https://www.youtube.com/watch?v=x", None, None);
        assert!(
            args.windows(2)
                .any(|a| a == ["--ignore-config", "--dump-single-json"])
        );
        assert!(args.contains(&"--no-playlist".to_owned()));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--playlist-items", "1"])
        );
        assert_eq!(args[args.len() - 2], "--");
        assert_eq!(args.last().unwrap(), "https://www.youtube.com/watch?v=x");
    }

    #[test]
    fn python_worker_limits_playlist_extraction_to_the_first_item() {
        assert!(PYTHON_WORKER_SCRIPT.contains("\"playlist_items\": \"1\""));
        assert!(PYTHON_WORKER_SCRIPT.contains("request.get(\"extractor_args\")"));
        assert!(PYTHON_WORKER_SCRIPT.contains("request.get(\"full_format\") is True"));
        assert!(PYTHON_WORKER_SCRIPT.contains("sys.path.insert(0, sys.argv[1])"));
    }

    #[test]
    fn uses_supported_manifest_skip_for_the_fast_youtube_pass() {
        let args = arguments(
            "https://www.youtube.com/watch?v=x",
            None,
            Some(FAST_YOUTUBE_EXTRACTOR_ARGS),
        );
        assert!(
            args.windows(2)
                .any(|pair| { pair == ["--extractor-args", "youtube:skip=hls,dash"] })
        );
    }

    #[test]
    fn conservative_format_retry_is_limited_to_missing_format_errors() {
        assert!(should_retry_with_full_format_discovery(
            &YtDlpError::MissingUrl
        ));
        for message in [
            "ERROR: Requested format is not available",
            "ERROR: No video formats found",
            "ERROR: no formats found",
        ] {
            let error = YtDlpError::Failed {
                status: "1".into(),
                message: message.into(),
            };
            assert!(should_retry_with_full_format_discovery(&error), "{message}");
        }
    }

    #[test]
    fn conservative_format_retry_never_retries_access_or_rate_limits() {
        for message in [
            "HTTP Error 401: Unauthorized",
            "HTTP Error 403: Forbidden",
            "HTTP Error 404: Not Found",
            "HTTP Error 410: Gone",
            "HTTP Error 429: Too Many Requests",
            "HTTP Error 503: Service Unavailable",
            "rate limit reached; requested format is not available",
            "Sign in to confirm your age",
            "Sign in to confirm you are not a bot",
            "This video is private",
        ] {
            let error = YtDlpError::Failed {
                status: "1".into(),
                message: message.into(),
            };
            assert!(
                !should_retry_with_full_format_discovery(&error),
                "{message}"
            );
        }
        assert!(!should_retry_with_full_format_discovery(
            &YtDlpError::Timeout(Duration::from_secs(25))
        ));
    }

    #[test]
    fn python_worker_cli_fallback_is_limited_to_worker_startup_or_ipc_failures() {
        assert!(should_fallback_to_cli(&YtDlpError::PythonWorkerUnavailable));
        assert!(should_fallback_to_cli(&YtDlpError::PythonWorkerProtocol));
        assert!(should_fallback_to_cli(
            &YtDlpError::PythonWorkerConfiguration
        ));
        assert!(!should_fallback_to_cli(&YtDlpError::Timeout(
            Duration::from_secs(25)
        )));
        assert!(!should_fallback_to_cli(&YtDlpError::Failed {
            status: "python-worker".into(),
            message: "Sign in to confirm your age".into(),
        }));
    }

    #[test]
    fn classifies_yt_dlp_access_failures_without_exposing_stderr_to_ui() {
        let age = YtDlpError::Failed {
            status: "1".into(),
            message: "ERROR: Sign in to confirm your age".into(),
        };
        assert_eq!(
            age.playback_failure_kind(),
            Some(PlaybackFailureKind::AgeVerificationRequired)
        );

        let private = YtDlpError::Failed {
            status: "1".into(),
            message: "ERROR: This video is private".into(),
        };
        assert_eq!(
            private.playback_failure_kind(),
            Some(PlaybackFailureKind::AccessRestricted)
        );
        for message in [
            "Sign in required",
            "Video unavailable in this region",
            "HTTP Error 404: Not Found",
            "X tweet did not expose playable media",
        ] {
            assert!(!is_transient_extraction_error(&YtDlpError::Failed {
                status: "1".to_owned(),
                message: message.to_owned(),
            }));
        }
        assert!(is_transient_extraction_error(&YtDlpError::Failed {
            status: "1".to_owned(),
            message: "Transient connection error".to_owned(),
        }));
    }

    #[test]
    fn parses_soundcloud_info_and_uses_a_medium_artwork_variant() {
        let info = serde_json::from_value(serde_json::json!({
            "id": 293,
            "title": "Flickermood",
            "uploader": "Forss",
            "webpage_url": "https://soundcloud.com/forss/flickermood",
            "thumbnail": "https://i1.sndcdn.com/artworks-cover-original.jpg",
            "duration": 223.0,
            "url": "https://playback.media-streaming.soundcloud.cloud/playlist.m3u8?token=private",
            "protocol": "m3u8_native"
        }))
        .unwrap();
        let request = track_request_from_info(
            "https://soundcloud.com/forss/flickermood",
            info,
            YtDlpSite::SoundCloud,
        )
        .unwrap();

        assert_eq!(request.provider_id.as_ref(), "soundcloud");
        assert_eq!(request.canonical_key.as_ref(), "soundcloud:tracks:293");
        assert_eq!(
            request.canonical_url.as_ref(),
            "https://soundcloud.com/forss/flickermood"
        );
        assert_eq!(request.metadata.title.as_ref(), "Flickermood");
        assert_eq!(request.metadata.author.as_ref(), "Forss");
        assert_eq!(request.metadata.duration, Some(Duration::from_secs(223)));
        assert_eq!(
            request.metadata.thumbnail_url.as_deref(),
            Some("https://i1.sndcdn.com/artworks-cover-t500x500.jpg")
        );
        assert!(matches!(request.prepared, PreparedSource::Hls { .. }));
    }

    #[test]
    fn missing_soundcloud_fields_and_default_avatar_are_optional() {
        let missing = serde_json::from_value(serde_json::json!({
            "id": "sound-id",
            "url": "https://media-streaming.soundcloud.cloud/audio.mp3",
            "protocol": "https"
        }))
        .unwrap();
        let request = track_request_from_info(
            "https://soundcloud.com/artist/track",
            missing,
            YtDlpSite::SoundCloud,
        )
        .unwrap();
        assert_eq!(request.canonical_key.as_ref(), "soundcloud:tracks:sound-id");
        assert_eq!(
            request.metadata.title.as_ref(),
            request.canonical_url.as_ref()
        );
        assert_eq!(request.metadata.author.as_ref(), "SoundCloud");
        assert_eq!(request.metadata.duration, None);
        assert_eq!(request.metadata.thumbnail_url, None);

        let avatar = soundcloud_thumbnail("https://i1.sndcdn.com/avatars-default_avatar-large.jpg");
        assert_eq!(avatar, None);
        assert_eq!(
            soundcloud_thumbnail("http://i1.sndcdn.com/artworks-cover-large.jpg"),
            None
        );
        assert_eq!(
            soundcloud_thumbnail("https://artworks.sndcdn.com.evil.example/cover-large.jpg"),
            None
        );
        assert_eq!(
            soundcloud_thumbnail("https://i1.sndcdn.com/artworks-cover-large.jpg?token=secret"),
            None
        );
    }

    #[test]
    fn x_playlist_info_uses_the_primary_video_and_status_key() {
        let info = serde_json::from_value(serde_json::json!({
            "id": "playlist-id",
            "entries": [
                {
                    "id": "first-video",
                    "title": "A first line\nhttps://t.co/removed\nA second line",
                    "uploader": "A user",
                    "webpage_url": "https://x.com/user/status/12345",
                    "duration": 17.9,
                    "url": "https://video.twimg.com/first.m3u8?token=private",
                    "protocol": "m3u8_native"
                },
                {
                    "id": "second-video",
                    "title": "A different video",
                    "url": "https://video.twimg.com/second.m3u8"
                }
            ]
        }))
        .unwrap();
        let request =
            track_request_from_info("https://twitter.com/user/status/12345", info, YtDlpSite::X)
                .unwrap();

        assert_eq!(request.provider_id.as_ref(), "x");
        assert_eq!(request.canonical_key.as_ref(), "x:status:12345");
        assert_eq!(
            request.canonical_url.as_ref(),
            "https://x.com/user/status/12345"
        );
        assert_eq!(
            request.metadata.title.as_ref(),
            "A first line A second line"
        );
        assert_eq!(request.metadata.author.as_ref(), "A user");
        assert_eq!(
            request.metadata.duration,
            Some(Duration::from_secs_f64(17.9))
        );
        assert!(matches!(request.prepared, PreparedSource::Hls { .. }));
    }

    #[test]
    fn soundcloud_set_info_keeps_only_the_first_track() {
        let info = serde_json::from_value(serde_json::json!({
            "entries": [
                {
                    "id": "first-track",
                    "title": "First track",
                    "webpage_url": "https://soundcloud.com/artist/first-track",
                    "url": "https://media-streaming.soundcloud.cloud/first.m3u8",
                    "protocol": "m3u8_native"
                },
                {
                    "id": "second-track",
                    "title": "Second track",
                    "webpage_url": "https://soundcloud.com/artist/second-track",
                    "url": "https://media-streaming.soundcloud.cloud/second.m3u8",
                    "protocol": "m3u8_native"
                }
            ]
        }))
        .unwrap();
        let request = track_request_from_info(
            "https://soundcloud.com/artist/sets/example",
            info,
            YtDlpSite::SoundCloud,
        )
        .unwrap();
        assert_eq!(
            request.canonical_key.as_ref(),
            "soundcloud:tracks:first-track"
        );
        assert_eq!(request.metadata.title.as_ref(), "First track");
        assert_eq!(
            request.canonical_url.as_ref(),
            "https://soundcloud.com/artist/first-track"
        );
    }

    #[test]
    fn youtube_info_keeps_its_existing_canonical_identity() {
        let info = serde_json::from_value(serde_json::json!({
            "id": "video-id",
            "title": "Title",
            "uploader": "Channel",
            "webpage_url": "https://www.youtube.com/watch?v=video-id",
            "url": "https://rr1.googlevideo.com/videoplayback?expire=123",
            "protocol": "https"
        }))
        .unwrap();
        let request =
            track_request_from_info("https://youtu.be/video-id", info, YtDlpSite::YouTube).unwrap();
        assert_eq!(request.provider_id.as_ref(), "youtube");
        assert_eq!(request.canonical_key.as_ref(), "youtube:video:video-id");
        assert_eq!(
            request.canonical_url.as_ref(),
            "https://www.youtube.com/watch?v=video-id"
        );
    }

    #[test]
    fn youtube_available_at_is_carried_to_the_prepared_source() {
        let info = serde_json::from_value(serde_json::json!({
            "id": "video-id",
            "title": "Title",
            "webpage_url": "https://www.youtube.com/watch?v=video-id",
            "url": "https://rr1.googlevideo.com/videoplayback",
            "protocol": "https",
            "available_at": 1800000000
        }))
        .unwrap();
        let request =
            track_request_from_info("https://youtu.be/video-id", info, YtDlpSite::YouTube).unwrap();
        assert_eq!(request.prepared.available_at_unix(), Some(1_800_000_000));
    }

    #[test]
    fn available_at_rounds_finite_non_negative_numbers_and_ignores_other_values() {
        for (value, expected) in [
            (serde_json::json!(42.1), Some(43)),
            (serde_json::json!(42.0), Some(42)),
            (serde_json::json!(0.0), Some(0)),
            (serde_json::json!(-0.5), None),
            (serde_json::json!("later"), None),
            (serde_json::json!(true), None),
            (serde_json::json!({"seconds": 42}), None),
            (serde_json::Value::Null, None),
        ] {
            let parsed = serde_json::from_value::<YtDlpInfo>(serde_json::json!({
                "id": "video-id",
                "url": "https://media.example.invalid/audio",
                "available_at": value,
            }))
            .unwrap();
            assert_eq!(parsed.available_at, expected, "value={value}");
        }
        let missing = serde_json::from_value::<YtDlpInfo>(serde_json::json!({
            "id": "video-id",
            "url": "https://media.example.invalid/audio",
        }))
        .unwrap();
        assert_eq!(missing.available_at, None);
    }

    #[test]
    fn an_x_post_without_video_keeps_the_provider_error_text() {
        let info = serde_json::from_value(serde_json::json!({
            "id": "12345",
            "entries": []
        }))
        .unwrap();
        let error = track_request_from_info("https://x.com/user/status/12345", info, YtDlpSite::X)
            .unwrap_err();
        assert_eq!(
            resolve_error(YtDlpSite::X, error).to_string(),
            "failed to parse provider payload: X tweet did not expose playable media"
        );
    }

    #[test]
    fn python_worker_no_video_error_keeps_the_x_no_media_message() {
        let message = sanitize_python_worker_error(Some("yt-dlp returned no playable video"));
        let error = YtDlpError::Failed {
            status: "python-worker".to_owned(),
            message,
        };

        assert_eq!(
            resolve_error(YtDlpSite::X, error).to_string(),
            "failed to parse provider payload: X tweet did not expose playable media"
        );
        assert_eq!(
            resolve_error(
                YtDlpSite::YouTube,
                YtDlpError::Failed {
                    status: "python-worker".to_owned(),
                    message: "yt-dlp returned no playable video".to_owned(),
                },
            )
            .to_string(),
            "YouTube extraction failed: yt-dlp failed with status python-worker: yt-dlp returned no playable video"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retries_transient_provider_extraction_twice_and_no_other_errors() {
        let info: YtDlpInfo = serde_json::from_value(serde_json::json!({
            "id": "sound-id",
            "url": "https://media-streaming.soundcloud.cloud/audio.mp3"
        }))
        .unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempt_count = Arc::clone(&attempts);
        let mut results = std::collections::VecDeque::from([
            Err(YtDlpError::Failed {
                status: "1".to_owned(),
                message: "Connection aborted: Remote end closed connection without response"
                    .to_owned(),
            }),
            Err(YtDlpError::Failed {
                status: "1".to_owned(),
                message: "Unable to extract client id".to_owned(),
            }),
            Ok(info),
        ]);
        let retry = tokio::spawn(async move {
            retry_transient_with_delays(|| {
                attempt_count.fetch_add(1, Ordering::SeqCst);
                let result = results.pop_front().expect("one scripted extraction result");
                async move { result }
            })
            .await
        });
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(200)).await;
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_millis(500)).await;
        let result = retry.await.unwrap();
        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);

        let mut attempts = 0;
        let result = retry_transient_with_delays(|| {
            attempts += 1;
            async {
                Err(YtDlpError::Failed {
                    status: "1".to_owned(),
                    message: "Sign in required: This video is private and unavailable in this region (404)"
                        .to_owned(),
                })
            }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn signed_urls_are_removed_from_yt_dlp_errors() {
        assert_eq!(
            redact_urls("ERROR: failed https://media.test/a.m3u8?signature=secret"),
            "ERROR: failed <url>"
        );
    }
    #[test]
    fn drops_secret_headers_and_rejects_injected_retained_headers() {
        let mut headers = HashMap::new();
        headers.insert("Cookie".into(), "secret".into());
        headers.insert("Authorization".into(), "Bearer secret".into());
        headers.insert("Proxy-Authorization".into(), "Basic secret".into());
        assert!(sanitize_headers(Some(headers)).unwrap().is_empty());
        let mut headers = HashMap::new();
        headers.insert("User-Agent".into(), "a\nb".into());
        assert!(matches!(
            sanitize_headers(Some(headers)),
            Err(YtDlpError::UnsafeHeaders)
        ));
    }
    #[test]
    fn drops_realistic_unknown_headers_and_retains_playback_headers() {
        let mut headers = HashMap::new();
        headers.insert("User-Agent".into(), "Mozilla/5.0".into());
        headers.insert("Referer".into(), "https://www.youtube.com/".into());
        headers.insert("Sec-Fetch-Mode".into(), "navigate".into());
        headers.insert("Sec-Fetch-Site".into(), "same-origin".into());

        let retained = sanitize_headers(Some(headers)).unwrap();
        assert_eq!(retained.len(), 2);
        assert!(
            retained
                .iter()
                .any(|header| header.name.eq_ignore_ascii_case("user-agent"))
        );
        assert!(
            retained
                .iter()
                .any(|header| header.name.eq_ignore_ascii_case("referer"))
        );
        assert!(
            !retained
                .iter()
                .any(|header| header.name.as_ref().starts_with("Sec-Fetch-"))
        );
    }
    #[test]
    fn recognizes_googlevideo_hosts_only() {
        assert!(is_googlevideo_url(
            "https://rr1---sn.example.googlevideo.com/videoplayback"
        ));
        assert!(!is_googlevideo_url(
            "https://googlevideo.com.example.test/videoplayback"
        ));
    }

    #[cfg(unix)]
    fn shell_command(script: &str) -> (PathBuf, Vec<String>) {
        (PathBuf::from("/bin/sh"), vec!["-c".into(), script.into()])
    }

    #[cfg(windows)]
    fn shell_command(script: &str) -> (PathBuf, Vec<String>) {
        let executable = std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        (
            executable,
            vec!["/D".into(), "/S".into(), "/C".into(), script.into()],
        )
    }

    #[cfg(unix)]
    const OUTPUT_SCRIPT: &str = "printf 12345";
    #[cfg(windows)]
    const OUTPUT_SCRIPT: &str = "<nul set /p =12345";
    #[cfg(unix)]
    const FAILURE_SCRIPT: &str = "printf 'extraction failed\\n' >&2; exit 7";
    #[cfg(windows)]
    const FAILURE_SCRIPT: &str = "echo extraction failed 1>&2 & exit /b 7";
    #[cfg(unix)]
    const UNBOUNDED_OUTPUT_SCRIPT: &str = "while :; do printf 0123456789; done";
    #[cfg(windows)]
    const UNBOUNDED_OUTPUT_SCRIPT: &str = "for /L %i in (1,1,1000000) do <nul set /p =0123456789";
    #[cfg(unix)]
    fn timeout_command() -> (PathBuf, Vec<String>) {
        (PathBuf::from("/bin/sleep"), vec!["30".into()])
    }

    #[cfg(windows)]
    fn timeout_command() -> (PathBuf, Vec<String>) {
        (
            PathBuf::from(r"C:\Windows\System32\PING.EXE"),
            vec!["-n".into(), "30".into(), "127.0.0.1".into()],
        )
    }

    #[tokio::test]
    async fn rejects_capped_command_output() {
        let (executable, arguments) = shell_command(OUTPUT_SCRIPT);
        let result =
            run_command_with_limits(&executable, arguments, Duration::from_secs(2), 4, 1024).await;
        assert!(matches!(
            result,
            Err(YtDlpError::OutputTooLarge {
                stream: "stdout",
                limit: 4
            })
        ));
    }

    #[tokio::test]
    async fn kills_and_reaps_an_unbounded_output_producer_promptly() {
        let (executable, arguments) = shell_command(UNBOUNDED_OUTPUT_SCRIPT);
        let started = std::time::Instant::now();
        let result =
            run_command_with_limits(&executable, arguments, Duration::from_secs(5), 64, 1024).await;

        assert!(matches!(
            result,
            Err(YtDlpError::OutputTooLarge {
                stream: "stdout",
                limit: 64
            })
        ));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "output cap must terminate the child without waiting for the command timeout"
        );
    }

    #[tokio::test]
    async fn reports_nonzero_status_and_stderr() {
        let (executable, arguments) = shell_command(FAILURE_SCRIPT);
        let result = run_command(&executable, arguments, Duration::from_secs(2)).await;
        assert!(matches!(
            result,
            Err(YtDlpError::Failed { status, message })
                if status == "7" && message == "extraction failed"
        ));
    }

    #[tokio::test]
    async fn kills_and_reaps_a_timed_out_command() {
        let (executable, arguments) = timeout_command();
        let result = run_command(&executable, arguments, Duration::from_millis(20)).await;
        assert!(matches!(result, Err(YtDlpError::Timeout(_))));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn reads_json_from_a_fake_executable() {
        let path =
            std::env::temp_dir().join(format!("wotoha-fake-ytdlp-{}.cmd", std::process::id()));
        std::fs::write(
            &path,
            "@echo {\"id\":\"abc\",\"url\":\"https://example.test\"}\r\n",
        )
        .unwrap();
        let output = run_command(&path, Vec::new(), Duration::from_secs(2))
            .await
            .unwrap();
        let info: YtDlpInfo = serde_json::from_slice(&output).unwrap();
        assert_eq!(info.id.as_deref(), Some("abc"));
        let _ = std::fs::remove_file(path);
    }
}
