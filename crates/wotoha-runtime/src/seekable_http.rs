//! A bounded HTTP range source that also supports seeking.
//!
//! The other HTTP inputs stream forward only. Uploaded files need more: an MP4
//! often stores its index after the media data, and the demuxer can reach it
//! only by seeking.
//!
//! Songbird's `AsyncAdapterStream` is not used here. In version 0.6 it stops
//! delivering data when a source seeks back after reaching its end, which is
//! exactly what such files need.

use std::{
    collections::VecDeque,
    io::{Error as IoError, ErrorKind as IoErrorKind, Read, Result as IoResult, Seek, SeekFrom},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use reqwest::{
    Client, Response, StatusCode,
    header::{
        CONTENT_LENGTH, CONTENT_RANGE, ETAG, HeaderMap, HeaderValue, IF_RANGE, LAST_MODIFIED, RANGE,
    },
};
use songbird::input::{AudioStream, AudioStreamError, Compose, Input, core::io::MediaSource};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::stream_error::HttpStreamError;

/// Hides the short gap between two range requests, even for uncompressed audio.
/// One network read may exceed it, so it is a threshold and not a hard limit.
pub(crate) const BUFFER_BYTES: usize = 512 * 1024;
pub(crate) const STARTUP_BUFFER_BYTES: usize = 16 * 1024;
const MAX_CONSECUTIVE_FAILURES: u32 = 3;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(200);
/// Requests allowed beyond two sequential passes over the file. A damaged file
/// must not make the demuxer seek, and therefore send requests, forever.
const EXTRA_REQUESTS: u64 = 256;

#[derive(Clone, Debug)]
pub(crate) struct SeekableHttpRequest {
    client: Client,
    url: String,
    headers: HeaderMap,
    range_chunk_size: u64,
    cancellation: Option<CancellationToken>,
    query_param_total_length: Option<u64>,
    startup_buffer_limit: Option<Arc<AtomicUsize>>,
}

struct OpenRange {
    response: Response,
    /// Exclusive end of the range this response covers.
    end: u64,
    total_length: u64,
    validator: Option<HeaderValue>,
}

#[derive(Debug)]
enum RangeError {
    Status(StatusCode),
    /// The server ignored the range, or the file is no longer the same one.
    Mismatch(&'static str),
    Transport(reqwest::Error),
}

impl RangeError {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Status(status) => {
                status.is_server_error()
                    || matches!(
                        *status,
                        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                    )
            }
            Self::Mismatch(_) => false,
            Self::Transport(_) => true,
        }
    }

    fn into_io_error(self) -> IoError {
        match self {
            Self::Status(status) => IoError::other(HttpStreamError::new(status.as_u16())),
            Self::Mismatch(reason) => IoError::new(IoErrorKind::InvalidData, reason),
            Self::Transport(error) => IoError::other(error),
        }
    }

    fn into_stream_error(self) -> AudioStreamError {
        match self {
            // Kept as a typed status: retry classification depends on it.
            Self::Status(status) => {
                AudioStreamError::Fail(Box::new(HttpStreamError::new(status.as_u16())))
            }
            other => AudioStreamError::Fail(Box::new(other.into_io_error())),
        }
    }
}

impl SeekableHttpRequest {
    pub(crate) fn new(
        client: Client,
        url: String,
        headers: HeaderMap,
        range_chunk_size: u64,
        cancellation: Option<CancellationToken>,
    ) -> Self {
        Self {
            client,
            url,
            headers,
            range_chunk_size: range_chunk_size.max(1),
            cancellation,
            query_param_total_length: None,
            startup_buffer_limit: None,
        }
    }

    pub(crate) fn new_query_param(
        client: Client,
        url: String,
        headers: HeaderMap,
        total_length: u64,
        range_chunk_size: u64,
        cancellation: Option<CancellationToken>,
    ) -> Self {
        Self {
            client,
            url,
            headers,
            range_chunk_size: range_chunk_size.max(1),
            cancellation,
            query_param_total_length: Some(total_length),
            startup_buffer_limit: None,
        }
    }

    pub(crate) fn with_startup_buffer_limit(mut self, limit: Arc<AtomicUsize>) -> Self {
        self.startup_buffer_limit = Some(limit);
        self
    }

    async fn open_range(
        &self,
        offset: u64,
        expected: Option<(u64, Option<&HeaderValue>)>,
    ) -> Result<OpenRange, RangeError> {
        if self.query_param_total_length == Some(0) {
            return Err(RangeError::Mismatch("query range has an empty file"));
        }
        let query_param_total_length = self.query_param_total_length;
        let last = offset
            .saturating_add(self.range_chunk_size - 1)
            .min(query_param_total_length.map_or(u64::MAX, |length| length.saturating_sub(1)));
        if offset > last {
            return Err(RangeError::Mismatch(
                "range starts outside the known file length",
            ));
        }
        let query_url = query_param_total_length
            .map(|_| query_range_url(&self.url, offset, last))
            .transpose()?;
        let mut request = self
            .client
            .get(query_url.as_deref().unwrap_or(&self.url))
            .headers(self.headers.clone());
        if query_param_total_length.is_none() {
            request = request.header(RANGE, format!("bytes={offset}-{last}"));
            if let Some((_, Some(validator))) = expected {
                request = request.header(IF_RANGE, validator);
            }
        }
        // `reqwest::Error` prints the URL, which can contain a signature.
        let response = request
            .send()
            .await
            .map_err(|error| RangeError::Transport(error.without_url()))?;
        if let Some(total_length) = query_param_total_length {
            if response.status() != StatusCode::OK {
                return Err(if response.status().is_success() {
                    RangeError::Mismatch("query range returned an unexpected status")
                } else {
                    RangeError::Status(response.status())
                });
            }
            if expected.is_some_and(|(expected_length, _)| expected_length != total_length) {
                return Err(RangeError::Mismatch("file length changed during playback"));
            }
            if response.headers().contains_key(CONTENT_RANGE) {
                return Err(RangeError::Mismatch(
                    "query range unexpectedly included Content-Range",
                ));
            }
            let requested_length = last - offset + 1;
            if response
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                != Some(requested_length)
            {
                return Err(RangeError::Mismatch(
                    "query range returned a different body length",
                ));
            }
            return Ok(OpenRange {
                response,
                end: last + 1,
                total_length,
                validator: None,
            });
        }
        if response.status() == StatusCode::OK {
            return Err(RangeError::Mismatch(
                "server ignored the range request or the file changed",
            ));
        }
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(RangeError::Status(response.status()));
        }
        let (start, end, total_length) = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range)
            .ok_or(RangeError::Mismatch("invalid Content-Range"))?;
        if start != offset || end - 1 > last {
            return Err(RangeError::Mismatch("server returned a different range"));
        }
        if expected.is_some_and(|(length, _)| length != total_length) {
            return Err(RangeError::Mismatch("file length changed during playback"));
        }
        Ok(OpenRange {
            end,
            total_length,
            validator: validator(response.headers()),
            response,
        })
    }

    async fn open(&self) -> Result<RangeReader, AudioStreamError> {
        let opening = self.open_range(0, None);
        let first = match &self.cancellation {
            Some(cancellation) => tokio::select! {
                () = cancellation.cancelled() => {
                    return Err(AudioStreamError::Fail(Box::new(cancelled_error())));
                }
                first = opening => first,
            },
            None => opening.await,
        }
        .map_err(RangeError::into_stream_error)?;
        Ok(RangeReader {
            total_length: first.total_length,
            validator: first.validator,
            position: 0,
            failures: 0,
            remaining_requests: (first.total_length / self.range_chunk_size)
                .saturating_mul(2)
                .saturating_add(EXTRA_REQUESTS),
            body: Some((first.response, first.end)),
            request: self.clone(),
        })
    }
}

fn query_range_url(url: &str, offset: u64, last: u64) -> Result<String, RangeError> {
    let mut url = url::Url::parse(url).map_err(|_| RangeError::Mismatch("invalid request URL"))?;
    url.query_pairs_mut()
        .append_pair("range", &format!("{offset}-{last}"));
    Ok(url.to_string())
}

/// Returns the start, exclusive end, and total length of a satisfied range.
fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, last) = range.split_once('-')?;
    let start = start.parse::<u64>().ok()?;
    let end = last.parse::<u64>().ok()?.checked_add(1)?;
    let total = total.parse::<u64>().ok()?;
    (start < end && end <= total).then_some((start, end, total))
}

/// `If-Range` accepts only a strong entity tag or a modification date.
fn validator(headers: &HeaderMap) -> Option<HeaderValue> {
    headers
        .get(ETAG)
        .filter(|value| !value.as_bytes().starts_with(b"W/"))
        .or_else(|| headers.get(LAST_MODIFIED))
        .cloned()
}

fn cancelled_error() -> IoError {
    // Not `Interrupted`: blocking readers repeat such a read forever.
    IoError::new(IoErrorKind::ConnectionAborted, "stream cancelled")
}

/// Reads the file as consecutive ranges and retries interrupted ones.
struct RangeReader {
    request: SeekableHttpRequest,
    total_length: u64,
    validator: Option<HeaderValue>,
    position: u64,
    failures: u32,
    remaining_requests: u64,
    /// The active response and the exclusive end of its range.
    body: Option<(Response, u64)>,
}

impl RangeReader {
    fn seek_to(&mut self, position: u64) {
        if position != self.position {
            self.position = position;
            self.body = None;
        }
    }

    /// Returns the next bytes, or `None` at the end of the file.
    ///
    /// Dropping the returned future loses no data: the position moves only when
    /// bytes are handed out.
    async fn next_chunk(&mut self) -> IoResult<Option<Vec<u8>>> {
        while self.position < self.total_length {
            let Some((response, end)) = &mut self.body else {
                self.open_at_position().await?;
                continue;
            };
            let left = *end - self.position;
            if left == 0 {
                self.body = None;
                continue;
            }
            match response.chunk().await {
                Ok(Some(chunk)) if chunk.is_empty() => {}
                Ok(Some(chunk)) => {
                    // Never hand out more than the range, even if the body is longer.
                    let length = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                    self.position += length as u64;
                    self.failures = 0;
                    return Ok(Some(chunk[..length].to_vec()));
                }
                Ok(None) => self.record_failure(
                    true,
                    IoError::new(IoErrorKind::UnexpectedEof, "range body ended early"),
                )?,
                Err(error) => self.record_failure(true, IoError::other(error.without_url()))?,
            }
        }
        Ok(None)
    }

    async fn open_at_position(&mut self) -> IoResult<()> {
        if self.failures > 0 {
            tokio::time::sleep(RETRY_BASE_DELAY * (1 << (self.failures - 1))).await;
        }
        self.remaining_requests = self
            .remaining_requests
            .checked_sub(1)
            .ok_or_else(|| IoError::other("too many range requests for one file"))?;
        let expected = Some((self.total_length, self.validator.as_ref()));
        match self.request.open_range(self.position, expected).await {
            Ok(range) => {
                self.body = Some((range.response, range.end));
                Ok(())
            }
            Err(error) => self.record_failure(error.is_retryable(), error.into_io_error()),
        }
    }

    /// Leaves the position ready for another attempt, or fails for good.
    fn record_failure(&mut self, retryable: bool, error: IoError) -> IoResult<()> {
        self.body = None;
        self.failures += 1;
        if retryable && self.failures <= MAX_CONSECUTIVE_FAILURES {
            Ok(())
        } else {
            Err(error)
        }
    }
}

#[derive(Default)]
struct Buffer {
    data: VecDeque<u8>,
    /// Counts seeks. Data read for an earlier value is discarded.
    generation: u64,
    seek_position: u64,
    end_reached: bool,
    error: Option<IoError>,
    source_dropped: bool,
    reader_stopped: bool,
}

#[derive(Default)]
struct Shared {
    buffer: Mutex<Buffer>,
    buffer_limit: Arc<AtomicUsize>,
    /// Wakes the decoder thread.
    readable: Condvar,
    /// Wakes the network task when the buffer has room.
    space: Notify,
    /// Interrupts the network task for a seek or when the source is dropped.
    control: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Buffer> {
        self.buffer.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Unblocks the decoder however the network task ends, including a shutdown
/// of the async runtime.
struct StopGuard(Arc<Shared>);

impl Drop for StopGuard {
    fn drop(&mut self) {
        self.0.lock().reader_stopped = true;
        self.0.readable.notify_all();
    }
}

async fn fill_buffer(shared: Arc<Shared>, mut reader: RangeReader) {
    let _guard = StopGuard(shared.clone());
    let cancellation = reader.request.cancellation.clone().unwrap_or_default();
    let mut generation = 0;
    loop {
        let has_room = {
            let mut buffer = shared.lock();
            if buffer.source_dropped {
                return;
            }
            if cancellation.is_cancelled() {
                buffer.data.clear();
                buffer.error = Some(cancelled_error());
                return;
            }
            if buffer.generation != generation {
                generation = buffer.generation;
                reader.seek_to(buffer.seek_position);
            }
            !buffer.end_reached
                && buffer.error.is_none()
                && buffer.data.len() < shared.buffer_limit.load(Ordering::Acquire)
        };
        if !has_room {
            tokio::select! {
                () = shared.space.notified() => {}
                () = shared.control.notified() => {}
                () = cancellation.cancelled() => {}
            }
            continue;
        }
        let result = tokio::select! {
            result = reader.next_chunk() => result,
            () = shared.control.notified() => continue,
            () = cancellation.cancelled() => continue,
        };
        let mut buffer = shared.lock();
        if buffer.generation != generation {
            continue;
        }
        match result {
            Ok(Some(chunk)) => buffer.data.extend(chunk),
            Ok(None) => buffer.end_reached = true,
            Err(error) => buffer.error = Some(error),
        }
        shared.readable.notify_all();
    }
}

/// The blocking side used by the decoder.
struct SeekableHttpSource {
    shared: Arc<Shared>,
    position: u64,
    total_length: u64,
}

impl SeekableHttpSource {
    fn spawn(reader: RangeReader, buffer_limit: Option<Arc<AtomicUsize>>) -> Self {
        let shared = Arc::new(Shared {
            buffer_limit: buffer_limit.unwrap_or_else(|| Arc::new(AtomicUsize::new(BUFFER_BYTES))),
            ..Shared::default()
        });
        let total_length = reader.total_length;
        tokio::spawn(fill_buffer(shared.clone(), reader));
        Self {
            shared,
            position: 0,
            total_length,
        }
    }
}

impl Read for SeekableHttpSource {
    fn read(&mut self, output: &mut [u8]) -> IoResult<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let mut buffer = self.shared.lock();
        loop {
            if !buffer.data.is_empty() {
                let read = buffer.data.read(output)?;
                drop(buffer);
                self.position += read as u64;
                self.shared.space.notify_one();
                return Ok(read);
            }
            if let Some(error) = &buffer.error {
                // Kept in place: every later read must fail as well.
                // Keep a typed status: retry classification depends on it.
                if let Some(status) = error
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<HttpStreamError>())
                {
                    return Err(IoError::new(
                        error.kind(),
                        HttpStreamError::new(status.status()),
                    ));
                }
                return Err(IoError::new(error.kind(), error.to_string()));
            }
            if buffer.end_reached {
                return Ok(0);
            }
            if buffer.reader_stopped {
                return Err(IoError::new(
                    IoErrorKind::BrokenPipe,
                    "network reader stopped",
                ));
            }
            buffer = self
                .shared
                .readable
                .wait(buffer)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Seek for SeekableHttpSource {
    fn seek(&mut self, position: SeekFrom) -> IoResult<u64> {
        let target = match position {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.total_length.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        }
        .ok_or_else(|| IoError::new(IoErrorKind::InvalidInput, "seek outside of the file"))?;
        let mut buffer = self.shared.lock();
        let buffered = target
            .checked_sub(self.position)
            .and_then(|skip| usize::try_from(skip).ok())
            .filter(|skip| *skip <= buffer.data.len());
        if let Some(skip) = buffered {
            buffer.data.drain(..skip);
            drop(buffer);
            self.shared.space.notify_one();
        } else {
            buffer.generation += 1;
            buffer.seek_position = target;
            buffer.data.clear();
            buffer.end_reached = false;
            drop(buffer);
            self.shared.control.notify_one();
        }
        self.position = target;
        Ok(target)
    }
}

impl MediaSource for SeekableHttpSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.total_length)
    }
}

impl Drop for SeekableHttpSource {
    fn drop(&mut self) {
        self.shared.lock().source_dropped = true;
        self.shared.control.notify_one();
    }
}

#[async_trait]
impl Compose for SeekableHttpRequest {
    fn create(&mut self) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        Err(AudioStreamError::Unsupported)
    }

    async fn create_async(
        &mut self,
    ) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        let reader = self.open().await?;
        Ok(AudioStream {
            input: Box::new(SeekableHttpSource::spawn(
                reader,
                self.startup_buffer_limit.clone(),
            )) as Box<dyn MediaSource>,
        })
    }

    fn should_create_async(&self) -> bool {
        true
    }
}

impl From<SeekableHttpRequest> for Input {
    fn from(value: SeekableHttpRequest) -> Self {
        Input::Lazy(Box::new(value))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{ErrorKind, Read, Seek, SeekFrom, Write},
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use reqwest::{Client, header::HeaderMap};
    use songbird::{
        Songbird,
        input::{
            AudioStreamError, Input, LiveInput,
            codecs::{get_codec_registry, get_probe},
        },
    };
    use symphonia::core::{
        audio::SampleBuffer,
        errors::Error as DecodeError,
        formats::{SeekMode, SeekTo},
        units::Time,
    };
    use tokio_util::sync::CancellationToken;
    use wotoha_contracts::{TrackStartOptions, VoiceRuntime};

    use super::{
        MAX_CONSECUTIVE_FAILURES, STARTUP_BUFFER_BYTES, SeekableHttpRequest, SeekableHttpSource,
        parse_content_range,
    };
    use crate::stream_error::HttpStreamError;
    use crate::tempo_stretch::build_seeked_input_with_equalizer;
    use crate::{
        songbird::{SongbirdRuntime, prepare_track_input},
        transition_dsp::EqualizerControl,
    };

    #[derive(Default)]
    struct ServerOptions {
        /// Closes this many responses halfway through the body.
        broken_responses: AtomicUsize,
        ignore_ranges: bool,
        status: Option<u16>,
        /// Reports a different entity tag, as if the file had been replaced.
        replaced: AtomicBool,
        query_ranges: bool,
        query_length_mismatch: bool,
        query_received_header_range: AtomicBool,
        query_saw_saved_offset: AtomicBool,
        fail_nonzero_ranges: AtomicBool,
        delay_nonzero_range: Duration,
        range_starts: Mutex<Vec<usize>>,
    }

    struct Server {
        url: String,
        requests: Arc<AtomicUsize>,
        options: Arc<ServerOptions>,
    }

    fn serve(body: &'static [u8], options: ServerOptions) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file?hm=secret", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let options = Arc::new(options);
        let (counter, settings) = (requests.clone(), options.clone());
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                let mut connection = connection.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") {
                    if connection.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    head.push(byte[0]);
                }
                if head.is_empty() {
                    // A seek can abandon a connection before its request is sent.
                    continue;
                }
                let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
                let header = |name: &str| {
                    head.lines()
                        .find_map(|line| line.strip_prefix(name))
                        .map(|value| value.trim().to_owned())
                };
                let tag = if settings.replaced.load(Ordering::SeqCst) {
                    "\"new\""
                } else {
                    "\"old\""
                };
                let current = header("if-range:").is_none_or(|expected| expected == tag);
                let response = if let Some(status) = settings.status {
                    format!(
                        "HTTP/1.1 {status} Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    )
                    .into_bytes()
                } else if settings.query_ranges {
                    let target = head
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap();
                    let query_range = target
                        .split_once('?')
                        .map(|(_, query)| query)
                        .and_then(|query| {
                            query
                                .split('&')
                                .find_map(|pair| pair.strip_prefix("range="))
                        })
                        .unwrap();
                    settings
                        .query_received_header_range
                        .store(header("range: bytes=").is_some(), Ordering::SeqCst);
                    let (start, last) = query_range.split_once('-').unwrap();
                    let start = start.parse::<usize>().unwrap();
                    settings.range_starts.lock().unwrap().push(start);
                    if start > 0 && settings.fail_nonzero_ranges.load(Ordering::SeqCst) {
                        b"HTTP/1.1 416 Range Not Satisfiable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_vec()
                    } else {
                        if start > 0 && !settings.delay_nonzero_range.is_zero() {
                            std::thread::sleep(settings.delay_nonzero_range);
                        }
                        let end = (last.parse::<usize>().unwrap() + 1).min(body.len());
                        if start == 900_000 {
                            settings
                                .query_saw_saved_offset
                                .store(true, Ordering::SeqCst);
                        }
                        let selected = &body[start..end];
                        let content_length = if settings.query_length_mismatch {
                            selected.len().saturating_add(1)
                        } else {
                            selected.len()
                        };
                        let mut response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {content_length}\r\nconnection: close\r\n\r\n"
                    )
                    .into_bytes();
                        response.extend_from_slice(selected);
                        response
                    }
                } else if settings.ignore_ranges || !current {
                    let mut response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(body);
                    response
                } else {
                    let range = header("range: bytes=").unwrap();
                    let (start, last) = range.split_once('-').unwrap();
                    let start = start.parse::<usize>().unwrap();
                    settings.range_starts.lock().unwrap().push(start);
                    if start > 0 && settings.fail_nonzero_ranges.load(Ordering::SeqCst) {
                        b"HTTP/1.1 416 Range Not Satisfiable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_vec()
                    } else {
                        if start > 0 && !settings.delay_nonzero_range.is_zero() {
                            std::thread::sleep(settings.delay_nonzero_range);
                        }
                        let end = (last.parse::<usize>().unwrap() + 1).min(body.len());
                        let mut response = format!(
                        "HTTP/1.1 206 Partial Content\r\ncontent-length: {}\r\ncontent-range: bytes {start}-{}/{}\r\netag: {tag}\r\nconnection: close\r\n\r\n",
                        end - start,
                        end - 1,
                        body.len()
                    )
                    .into_bytes();
                        let broken = settings
                            .broken_responses
                            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                                left.checked_sub(1)
                            })
                            .is_ok();
                        let sent = if broken {
                            (end - start) / 2
                        } else {
                            end - start
                        };
                        response.extend_from_slice(&body[start..start + sent]);
                        response
                    }
                };
                let _ = connection.write_all(&response);
            }
        });
        Server {
            url,
            requests,
            options,
        }
    }

    fn request(server: &Server, chunk: u64) -> SeekableHttpRequest {
        SeekableHttpRequest::new(
            Client::new(),
            server.url.clone(),
            HeaderMap::new(),
            chunk,
            None,
        )
    }

    fn query_request(server: &Server, total_length: u64, chunk: u64) -> SeekableHttpRequest {
        SeekableHttpRequest::new_query_param(
            Client::new(),
            server.url.clone(),
            HeaderMap::new(),
            total_length,
            chunk,
            None,
        )
    }

    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";

    #[test]
    fn content_ranges_must_be_complete_and_consistent() {
        assert_eq!(parse_content_range("bytes 0-4/10"), Some((0, 5, 10)));
        for invalid in ["bytes 5-4/10", "bytes 0-10/10", "bytes 0-4/*", "0-4/10", ""] {
            assert_eq!(parse_content_range(invalid), None, "{invalid}");
        }
    }

    async fn open(server: &Server, chunk: u64) -> SeekableHttpSource {
        SeekableHttpSource::spawn(request(server, chunk).open().await.unwrap(), None)
    }

    /// Decoders read from blocking threads, so the tests do the same.
    async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        tokio::time::timeout(Duration::from_secs(20), tokio::task::spawn_blocking(work))
            .await
            .expect("the source must not block forever")
            .unwrap()
    }

    async fn parsed_restored_input(
        server: &Server,
        total_length: usize,
        query_ranges: bool,
        cancellation: CancellationToken,
        buffer_limit: Arc<AtomicUsize>,
    ) -> Input {
        let request = if query_ranges {
            SeekableHttpRequest::new_query_param(
                Client::new(),
                server.url.clone(),
                HeaderMap::new(),
                total_length as u64,
                16 * 1024,
                Some(cancellation),
            )
        } else {
            SeekableHttpRequest::new(
                Client::new(),
                server.url.clone(),
                HeaderMap::new(),
                16 * 1024,
                Some(cancellation),
            )
        }
        .with_startup_buffer_limit(buffer_limit);
        Input::from(request)
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .expect("fixture input should parse before the restored seek")
    }

    async fn decode_samples(input: Input) -> (Vec<f32>, usize, u32) {
        let Input::Live(LiveInput::Parsed(parsed), _) = input
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .expect("fixture input should decode")
        else {
            panic!("decoded fixture should be parsed");
        };
        blocking(move || {
            let mut samples = Vec::new();
            let mut channels = 0;
            let mut sample_rate = 0;
            let mut parsed = parsed;
            loop {
                let packet = match parsed.format.next_packet() {
                    Ok(packet) => packet,
                    Err(DecodeError::IoError(error))
                        if error.kind() == ErrorKind::UnexpectedEof =>
                    {
                        break;
                    }
                    Err(error) => panic!("fixture decode failed: {error}"),
                };
                if packet.track_id() != parsed.track_id {
                    continue;
                }
                let decoded = match parsed.decoder.decode(&packet) {
                    Ok(decoded) => decoded,
                    Err(DecodeError::DecodeError(_)) => continue,
                    Err(error) => panic!("fixture packet decode failed: {error}"),
                };
                channels = decoded.spec().channels.count();
                sample_rate = decoded.spec().rate;
                let mut buffer =
                    SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
                buffer.copy_interleaved_ref(decoded);
                samples.extend_from_slice(buffer.samples());
            }
            (samples, channels, sample_rate)
        })
        .await
    }

    async fn assert_restored_seek_uses_late_ranges(
        name: &str,
        body: &'static [u8],
        duration: Duration,
        start: Duration,
        query_ranges: bool,
    ) {
        let server = serve(
            body,
            ServerOptions {
                query_ranges,
                ..ServerOptions::default()
            },
        );
        let cancellation = CancellationToken::new();
        let buffer_limit = Arc::new(AtomicUsize::new(STARTUP_BUFFER_BYTES));
        let input = parsed_restored_input(
            &server,
            body.len(),
            query_ranges,
            cancellation.clone(),
            buffer_limit.clone(),
        )
        .await;
        // Opening the file also reads its index and its last 64 KB.
        let requests_while_opening = server.options.range_starts.lock().unwrap().len();
        let restored = build_seeked_input_with_equalizer(
            input,
            start,
            None,
            cancellation,
            buffer_limit,
            Duration::from_secs(3),
        )
        .await
        .unwrap_or_else(|error| panic!("{name}: {}", error.message));
        let (actual, channels, sample_rate) = decode_samples(restored).await;
        let (reference, reference_channels, reference_rate) =
            decode_samples(Input::from(body.to_vec())).await;
        assert_eq!(sample_rate, reference_rate, "{name}");
        // The restored path may turn mono into stereo, so compare one channel.
        let actual = actual.into_iter().step_by(channels).collect::<Vec<_>>();
        let reference = reference
            .into_iter()
            .step_by(reference_channels)
            .collect::<Vec<_>>();
        let channels = 1;
        let first_frame = (start.as_secs_f64() * f64::from(sample_rate)).round() as usize;
        let sample_start = first_frame * channels;
        let compare_samples = (channels * 256).min(actual.len());
        let reference = &reference[sample_start..sample_start + compare_samples];
        let max_difference = actual[..compare_samples]
            .iter()
            .zip(reference)
            .map(|(actual, expected)| (actual - expected).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_difference < 0.12,
            "{name}: max sample difference {max_difference}, actual={:?}, reference={:?}",
            &actual[..compare_samples.min(12)],
            &reference[..compare_samples.min(12)]
        );

        let estimated_target_offset =
            (body.len() as f64 * start.as_secs_f64() / duration.as_secs_f64()) as usize;
        let header_region_end = 32 * 1024;
        let target_region_start = estimated_target_offset.saturating_sub(32 * 1024);
        let target_region_end = estimated_target_offset
            .saturating_add(32 * 1024)
            .min(body.len());
        let range_starts = server.options.range_starts.lock().unwrap();
        assert!(
            range_starts[requests_while_opening..]
                .iter()
                .all(|offset| { *offset <= header_region_end || *offset >= target_region_start }),
            "{name}: a range started between the header and target regions: {range_starts:?}"
        );
        assert!(
            range_starts[requests_while_opening..]
                .iter()
                .any(|offset| { *offset >= target_region_start && *offset <= target_region_end }),
            "{name}: no range started near the saved position: {range_starts:?}"
        );
        assert!(
            server.requests.load(Ordering::SeqCst) <= 16,
            "{name}: too many requests were needed to seek: {}",
            server.requests.load(Ordering::SeqCst)
        );
    }

    async fn assert_memory_restored_samples(name: &str, body: &'static [u8], start: Duration) {
        let cancellation = CancellationToken::new();
        let buffer_limit = Arc::new(AtomicUsize::new(STARTUP_BUFFER_BYTES));
        let parsed = Input::from(body.to_vec())
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let restored = build_seeked_input_with_equalizer(
            parsed,
            start,
            None,
            cancellation,
            buffer_limit,
            Duration::from_secs(3),
        )
        .await
        .unwrap_or_else(|error| panic!("{name}: {}", error.message));
        let (actual, channels, sample_rate) = decode_samples(restored).await;
        let (reference, reference_channels, reference_rate) =
            decode_samples(Input::from(body.to_vec())).await;
        assert_eq!(sample_rate, reference_rate, "{name}");
        let sample_start = (start.as_secs_f64() * f64::from(sample_rate)).round() as isize;
        let compare_frames = (actual.len() / channels).min(256);
        let mut best_offset = 0_isize;
        let mut best_rms = f64::INFINITY;
        for offset in -2_000_isize..=2_000 {
            let shifted_start = sample_start + offset;
            if shifted_start < 0
                || (shifted_start as usize + compare_frames) * reference_channels > reference.len()
            {
                continue;
            }
            let mut square_error = 0.0;
            for frame in 0..compare_frames {
                for channel in 0..channels {
                    let actual = actual[frame * channels + channel];
                    let expected_channel = channel.min(reference_channels - 1);
                    let expected = reference
                        [(shifted_start as usize + frame) * reference_channels + expected_channel];
                    square_error += f64::from((actual - expected).powi(2));
                }
            }
            let rms = square_error / (compare_frames * channels) as f64;
            if rms < best_rms {
                best_rms = rms;
                best_offset = offset;
            }
        }
        let aligned_start = (sample_start + best_offset) as usize * reference_channels;
        let mut max_difference = 0.0_f32;
        for frame in 0..compare_frames {
            for channel in 0..channels {
                let expected_channel = channel.min(reference_channels - 1);
                let difference = (actual[frame * channels + channel]
                    - reference
                        [(sample_start as usize + frame) * reference_channels + expected_channel])
                    .abs();
                max_difference = max_difference.max(difference);
            }
        }
        assert!(
            max_difference < 0.12,
            "{name}: max sample difference={max_difference}, best offset={best_offset} frames rms={best_rms}, actual={:?}, reference={:?}, aligned reference={:?}",
            &actual[..(compare_frames * channels).min(12)],
            &reference[sample_start as usize * reference_channels
                ..sample_start as usize * reference_channels
                    + (compare_frames * reference_channels).min(12)],
            &reference
                [aligned_start..aligned_start + (compare_frames * reference_channels).min(12)]
        );
    }

    #[tokio::test]
    async fn reads_across_ranges_and_seeks_after_the_end() {
        let server = serve(LETTERS, ServerOptions::default());
        let mut source = open(&server, 5).await;
        let source = blocking(move || {
            let mut all = Vec::new();
            source.read_to_end(&mut all).unwrap();
            assert_eq!(all, LETTERS);
            source
        })
        .await;
        assert_eq!(server.requests.load(Ordering::SeqCst), 6);

        let mut source = source;
        blocking(move || {
            let mut tail = String::new();
            assert_eq!(source.seek(SeekFrom::End(-3)).unwrap(), 23);
            source.read_to_string(&mut tail).unwrap();
            assert_eq!(tail, "xyz");

            let mut four = [0; 4];
            assert_eq!(source.seek(SeekFrom::Start(3)).unwrap(), 3);
            source.read_exact(&mut four).unwrap();
            assert_eq!(&four, b"defg");
            assert_eq!(source.seek(SeekFrom::Current(-4)).unwrap(), 3);
            source.read_exact(&mut four).unwrap();
            assert_eq!(&four, b"defg");
            assert_eq!(source.seek(SeekFrom::Current(2)).unwrap(), 9);
            source.read_exact(&mut four).unwrap();
            assert_eq!(&four, b"jklm");

            assert!(source.seek(SeekFrom::Current(-100)).is_err());
            source.seek(SeekFrom::Start(1_000)).unwrap();
            assert_eq!(source.read(&mut four).unwrap(), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn query_param_source_reads_from_a_saved_offset_without_a_range_header() {
        let body = (0..1_000_000)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        let body: &'static [u8] = Box::leak(body.into_boxed_slice());
        let server = serve(
            body,
            ServerOptions {
                query_ranges: true,
                ..ServerOptions::default()
            },
        );
        let reader = query_request(&server, body.len() as u64, 4_096)
            .open()
            .await
            .unwrap();
        let mut source = SeekableHttpSource::spawn(reader, None);
        blocking(move || {
            let start = 900_000_u64;
            assert_eq!(source.seek(SeekFrom::Start(start)).unwrap(), start);
            let mut first_audio_bytes = [0; 4];
            source.read_exact(&mut first_audio_bytes).unwrap();
            assert_eq!(
                first_audio_bytes,
                [
                    (start % 251) as u8,
                    ((start + 1) % 251) as u8,
                    ((start + 2) % 251) as u8,
                    ((start + 3) % 251) as u8,
                ]
            );
        })
        .await;
        assert!(
            !server
                .options
                .query_received_header_range
                .load(Ordering::SeqCst)
        );
        assert!(server.options.query_saw_saved_offset.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn query_param_source_rejects_a_response_with_the_wrong_chunk_length() {
        let server = serve(
            LETTERS,
            ServerOptions {
                query_ranges: true,
                query_length_mismatch: true,
                ..ServerOptions::default()
            },
        );
        assert!(
            query_request(&server, LETTERS.len() as u64, 5)
                .open()
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn restored_container_seek_reads_from_late_webm_m4a_and_mp3_offsets() {
        assert_restored_seek_uses_late_ranges(
            "WebM/Opus",
            include_bytes!("../fixtures/attachments/restore-seek.webm"),
            Duration::from_secs(30),
            Duration::from_secs(27),
            true,
        )
        .await;
        assert_restored_seek_uses_late_ranges(
            "M4A/AAC",
            include_bytes!("../fixtures/attachments/restore-seek.m4a"),
            Duration::from_secs(30),
            Duration::from_secs(27),
            true,
        )
        .await;
        assert_restored_seek_uses_late_ranges(
            "MP3 upload",
            include_bytes!("../fixtures/attachments/restore-upload.mp3"),
            Duration::from_millis(8_040),
            Duration::from_millis(7_200),
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn restored_container_seek_first_samples_match_the_reference() {
        assert_memory_restored_samples(
            "WebM/Opus",
            include_bytes!("../fixtures/attachments/restore-seek.webm"),
            Duration::from_secs(27),
        )
        .await;
        assert_memory_restored_samples(
            "M4A/AAC",
            include_bytes!("../fixtures/attachments/restore-seek.m4a"),
            Duration::from_secs(27),
        )
        .await;
        assert_memory_restored_samples(
            "MP3 upload",
            include_bytes!("../fixtures/attachments/restore-upload.mp3"),
            Duration::from_millis(7_200),
        )
        .await;
    }

    #[tokio::test]
    async fn restored_container_seek_timeout_cancels_the_source() {
        let body = include_bytes!("../fixtures/attachments/restore-seek.m4a");
        let server = serve(
            body,
            ServerOptions {
                query_ranges: true,
                delay_nonzero_range: Duration::from_millis(250),
                ..ServerOptions::default()
            },
        );
        let cancellation = CancellationToken::new();
        let buffer_limit = Arc::new(AtomicUsize::new(STARTUP_BUFFER_BYTES));
        let input = parsed_restored_input(
            &server,
            body.len(),
            true,
            cancellation.clone(),
            buffer_limit.clone(),
        )
        .await;

        let error = match build_seeked_input_with_equalizer(
            input,
            Duration::from_secs(27),
            None,
            cancellation.clone(),
            buffer_limit,
            Duration::from_millis(50),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("a delayed late range must time out before startup"),
        };

        assert!(error.message.contains("exceeded its deadline"));
        assert!(cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn restored_source_open_length_mismatch_is_a_redacted_restore_error() {
        let body = include_bytes!("../fixtures/attachments/restore-seek.m4a");
        let server = serve(
            body,
            ServerOptions {
                query_ranges: true,
                query_length_mismatch: true,
                ..ServerOptions::default()
            },
        );
        let cancellation = CancellationToken::new();
        let buffer_limit = Arc::new(AtomicUsize::new(STARTUP_BUFFER_BYTES));
        let request = SeekableHttpRequest::new_query_param(
            Client::new(),
            server.url.clone(),
            HeaderMap::new(),
            body.len() as u64,
            16 * 1024,
            Some(cancellation.clone()),
        )
        .with_startup_buffer_limit(buffer_limit.clone());

        let result = prepare_track_input(
            Input::Lazy(Box::new(request)),
            TrackStartOptions {
                source_start: Duration::from_secs(27),
                seek_container_before_playback: true,
                ..TrackStartOptions::default()
            },
            Some(cancellation),
            Some(buffer_limit),
            EqualizerControl::new(false, None),
        )
        .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("a mismatched query-range length must fail while opening"),
        };
        let runtime = SongbirdRuntime::new(Songbird::serenity()).unwrap();

        assert!(runtime.is_restored_source_start_error(&error));
        assert!(!error.to_string().contains(&server.url));
        assert!(!error.to_string().contains("hm=secret"));
    }

    #[tokio::test]
    async fn restored_container_seek_error_returns_before_audio_start() {
        let body = include_bytes!("../fixtures/attachments/restore-seek.m4a");
        let server = serve(
            body,
            ServerOptions {
                query_ranges: true,
                fail_nonzero_ranges: AtomicBool::new(false),
                ..ServerOptions::default()
            },
        );
        let cancellation = CancellationToken::new();
        let buffer_limit = Arc::new(AtomicUsize::new(STARTUP_BUFFER_BYTES));
        let input = parsed_restored_input(
            &server,
            body.len(),
            true,
            cancellation.clone(),
            buffer_limit.clone(),
        )
        .await;
        server
            .options
            .fail_nonzero_ranges
            .store(true, Ordering::SeqCst);

        let error = match build_seeked_input_with_equalizer(
            input,
            Duration::from_secs(27),
            None,
            cancellation.clone(),
            buffer_limit,
            Duration::from_secs(2),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("a rejected late range must fail before startup"),
        };

        assert_eq!(error.http_status, Some(416));
        assert!(cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn resumes_after_interrupted_bodies_and_then_gives_up() {
        let server = serve(
            LETTERS,
            ServerOptions {
                broken_responses: AtomicUsize::new(2),
                ..ServerOptions::default()
            },
        );
        let mut source = open(&server, 100).await;
        let all = blocking(move || {
            let mut all = Vec::new();
            source.read_to_end(&mut all).unwrap();
            all
        })
        .await;
        assert_eq!(all, LETTERS, "no byte may be lost or repeated");

        // Half of a one-byte range is no data at all, so nothing ever arrives.
        let server = serve(
            b"x",
            ServerOptions {
                broken_responses: AtomicUsize::new(usize::MAX),
                ..ServerOptions::default()
            },
        );
        let mut source = open(&server, 1).await;
        blocking(move || {
            for _ in 0..2 {
                assert!(source.read(&mut [0; 4]).is_err());
            }
        })
        .await;
        assert_eq!(
            server.requests.load(Ordering::SeqCst),
            1 + MAX_CONSECUTIVE_FAILURES as usize
        );
    }

    #[tokio::test]
    async fn rejects_replaced_files_and_servers_without_ranges() {
        let server = serve(LETTERS, ServerOptions::default());
        let mut reader = request(&server, 5).open().await.unwrap();
        assert_eq!(reader.next_chunk().await.unwrap().unwrap(), b"abcde");
        server.options.replaced.store(true, Ordering::SeqCst);
        let error = reader.next_chunk().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);

        let server = serve(
            LETTERS,
            ServerOptions {
                ignore_ranges: true,
                ..ServerOptions::default()
            },
        );
        assert!(request(&server, 5).open().await.is_err());
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_number_of_requests_is_limited() {
        let server = serve(LETTERS, ServerOptions::default());
        let mut reader = request(&server, 5).open().await.unwrap();
        reader.remaining_requests = 1;
        reader.seek_to(10);
        assert_eq!(reader.next_chunk().await.unwrap().unwrap(), b"klmno");
        assert!(reader.next_chunk().await.is_err());
        assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn errors_keep_the_status_but_not_the_signed_url() {
        let server = serve(
            LETTERS,
            ServerOptions {
                status: Some(403),
                ..ServerOptions::default()
            },
        );
        let Err(AudioStreamError::Fail(error)) = request(&server, 5).open().await else {
            panic!("a rejected request must fail");
        };
        assert_eq!(
            error.downcast_ref::<HttpStreamError>().unwrap().status(),
            403
        );

        let refused = SeekableHttpRequest::new(
            Client::new(),
            "http://127.0.0.1:1/file?hm=secret".to_owned(),
            HeaderMap::new(),
            5,
            None,
        );
        let Err(AudioStreamError::Fail(error)) = refused.open().await else {
            panic!("a refused connection must fail");
        };
        assert!(!format!("{error} {error:?}").contains("secret"));
    }

    #[tokio::test]
    async fn cancellation_unblocks_the_decoder_and_new_requests() {
        let server = serve(LETTERS, ServerOptions::default());
        let cancellation = CancellationToken::new();
        let mut request = request(&server, 5);
        request.cancellation = Some(cancellation.clone());
        let mut source = SeekableHttpSource::spawn(request.open().await.unwrap(), None);
        cancellation.cancel();
        blocking(move || {
            for _ in 0..2 {
                assert!(source.read_to_end(&mut Vec::new()).is_err());
            }
        })
        .await;
        assert!(request.open().await.is_err());
    }

    #[tokio::test]
    async fn dropping_the_source_stops_the_network_task() {
        let server = serve(LETTERS, ServerOptions::default());
        let source = open(&server, 5).await;
        let shared = Arc::downgrade(&source.shared);
        drop(source);
        tokio::time::timeout(Duration::from_secs(5), async {
            while shared.upgrade().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the task must release the shared buffer");
    }

    async fn decoded_seconds(name: &str, body: &'static [u8], seek_to: Option<u64>) -> f64 {
        let server = serve(body, ServerOptions::default());
        let input: Input = request(&server, 4 * 1024).into();
        let playable = tokio::time::timeout(
            Duration::from_secs(20),
            input.make_playable_async(get_codec_registry(), get_probe()),
        )
        .await
        .unwrap()
        .unwrap_or_else(|error| panic!("{name} must be playable: {error}"));
        let Input::Live(LiveInput::Parsed(mut parsed), _) = playable else {
            panic!("{name} must be parsed");
        };
        assert!(parsed.supports_backseek, "{name}");
        let name = name.to_owned();
        blocking(move || {
            let mut frames = 0;
            let mut rate = 1;
            let mut peak = 0.0_f32;
            let mut decode_all = |parsed: &mut songbird::input::Parsed| {
                frames = 0;
                loop {
                    let packet = match parsed.format.next_packet() {
                        Ok(packet) => packet,
                        Err(DecodeError::IoError(_)) => break,
                        Err(error) => panic!("{name}: {error}"),
                    };
                    if packet.track_id() != parsed.track_id {
                        continue;
                    }
                    let Ok(decoded) = parsed.decoder.decode(&packet) else {
                        continue;
                    };
                    rate = decoded.spec().rate;
                    frames += decoded.frames();
                    let mut samples =
                        SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
                    samples.copy_interleaved_ref(decoded);
                    peak = samples
                        .samples()
                        .iter()
                        .fold(peak, |peak, sample| peak.max(sample.abs()));
                }
            };
            decode_all(&mut parsed);
            if let Some(seconds) = seek_to {
                parsed
                    .format
                    .seek(
                        SeekMode::Accurate,
                        SeekTo::Time {
                            time: Time::from(seconds),
                            track_id: Some(parsed.track_id),
                        },
                    )
                    .unwrap_or_else(|error| panic!("{name}: {error}"));
                parsed.decoder.reset();
                decode_all(&mut parsed);
            }
            assert!(peak > 0.05, "{name} must contain the tone, peak={peak}");
            frames as f64 / f64::from(rate)
        })
        .await
    }

    macro_rules! fixture {
        ($name:literal) => {
            (
                $name,
                include_bytes!(concat!("../fixtures/attachments/", $name)).as_slice(),
            )
        };
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn common_upload_formats_decode_completely() {
        for (name, body) in [
            fixture!("tone.mp3"),
            fixture!("tone.m4a"),
            fixture!("tone.aac"),
            fixture!("tone.ogg"),
            fixture!("vorbis.ogg"),
            fixture!("tone.flac"),
            fixture!("tone.wav"),
            fixture!("video.webm"),
            fixture!("video.mov"),
            fixture!("video-index-at-end.mp4"),
        ] {
            let seconds = decoded_seconds(name, body, None).await;
            assert!((seconds - 2.0).abs() < 0.15, "{name}: {seconds}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn decoding_can_continue_from_a_restored_position() {
        for (name, body) in [
            fixture!("tone.mp3"),
            fixture!("tone.m4a"),
            fixture!("tone.ogg"),
            fixture!("tone.flac"),
            fixture!("tone.wav"),
            fixture!("video.webm"),
            fixture!("video-index-at-end.mp4"),
        ] {
            let seconds = decoded_seconds(name, body, Some(1)).await;
            assert!((seconds - 1.0).abs() < 0.3, "{name}: {seconds}");
        }
    }
}
