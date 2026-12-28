use std::{
    io::{Error as IoError, ErrorKind, Read, Result as IoResult, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use reqwest::{
    blocking::{Client, ClientBuilder},
    header::{CONTENT_RANGE, RANGE},
};
use symphonia::core::{
    codecs::{CODEC_TYPE_OPUS, CodecParameters},
    formats::{FormatOptions, Track},
    io::{MediaSource, MediaSourceStream},
    meta::MetadataOptions,
    probe::Hint,
};

const DURATION_LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_DURATION_REQUESTS: u8 = 16;
const MAX_DURATION_BYTES: u64 = 4 * 1024 * 1024;
const DURATION_RANGE_CHUNK_BYTES: u64 = 256 * 1024;
const MAX_ATTACHMENT_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy)]
struct RangeLimits {
    timeout: Duration,
    max_requests: u8,
    max_bytes: u64,
    chunk_bytes: u64,
}

impl RangeLimits {
    const fn production() -> Self {
        Self {
            timeout: DURATION_LOOKUP_TIMEOUT,
            // The existing one-byte attachment type/length request is also a
            // range request, so leave one slot and byte for it in the totals.
            max_requests: MAX_DURATION_REQUESTS - 1,
            max_bytes: MAX_DURATION_BYTES - 1,
            chunk_bytes: DURATION_RANGE_CHUNK_BYTES,
        }
    }
}

pub(super) async fn lookup_attachment_duration(
    url: String,
    file_name: String,
    content_length: u64,
) -> Option<Duration> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = cancelled.clone();
    let worker = tokio::task::spawn_blocking(move || {
        probe_duration_with_limits(
            &url,
            &file_name,
            content_length,
            RangeLimits::production(),
            worker_cancelled,
        )
    });
    match tokio::time::timeout(DURATION_LOOKUP_TIMEOUT, worker).await {
        Ok(Ok(duration)) => duration,
        Ok(Err(_)) => None,
        Err(_) => {
            cancelled.store(true, Ordering::Release);
            None
        }
    }
}

fn probe_duration_with_limits(
    url: &str,
    file_name: &str,
    content_length: u64,
    limits: RangeLimits,
    cancelled: Arc<AtomicBool>,
) -> Option<Duration> {
    if content_length == 0 || limits.chunk_bytes == 0 {
        return None;
    }
    let deadline = Instant::now().checked_add(limits.timeout)?;
    let request_timeout = limits.timeout.min(Duration::from_secs(1));
    let client = ClientBuilder::new()
        .connect_timeout(request_timeout)
        .timeout(request_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let source = BoundedRangeSource::new(client, url, content_length, deadline, limits, cancelled);
    probe_duration_from_source(Box::new(source), file_name)
}

fn probe_duration_from_source(source: Box<dyn MediaSource>, file_name: &str) -> Option<Duration> {
    let stream = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some((_, extension)) = file_name.rsplit_once('.') {
        hint.with_extension(extension);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;
    let track = probed
        .format
        .default_track()
        .filter(|track| is_audio_track(track))
        .or_else(|| {
            probed
                .format
                .tracks()
                .iter()
                .find(|track| is_audio_track(track))
        })?;
    duration_from_codec_params(&track.codec_params)
}

fn is_audio_track(track: &Track) -> bool {
    track.codec_params.channels.is_some() || track.codec_params.sample_rate.is_some()
}

fn duration_from_codec_params(params: &CodecParameters) -> Option<Duration> {
    if params.codec == CODEC_TYPE_OPUS && params.time_base.is_none() {
        return None;
    }
    let frames = params.n_frames?;
    let seconds = if let Some(time_base) = params.time_base {
        let time = time_base.calc_time(frames);
        time.seconds as f64 + time.frac
    } else {
        let sample_rate = params.sample_rate?;
        frames as f64 / f64::from(sample_rate)
    };
    if !seconds.is_finite() || seconds <= 0.0 || seconds > MAX_ATTACHMENT_DURATION.as_secs_f64() {
        return None;
    }
    let duration = Duration::try_from_secs_f64(seconds).ok()?;
    (duration > Duration::ZERO && duration <= MAX_ATTACHMENT_DURATION).then_some(duration)
}

struct BoundedRangeSource {
    client: Client,
    url: String,
    total_length: u64,
    position: u64,
    deadline: Instant,
    limits: RangeLimits,
    request_count: u8,
    downloaded_bytes: u64,
    cached_start: u64,
    cached: Vec<u8>,
    cancelled: Arc<AtomicBool>,
}

impl BoundedRangeSource {
    fn new(
        client: Client,
        url: &str,
        total_length: u64,
        deadline: Instant,
        limits: RangeLimits,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            client,
            url: url.to_owned(),
            total_length,
            position: 0,
            deadline,
            limits,
            request_count: 0,
            downloaded_bytes: 0,
            cached_start: 0,
            cached: Vec::new(),
            cancelled,
        }
    }

    fn fetch_position(&mut self) -> IoResult<()> {
        if self.cancelled.load(Ordering::Acquire) || Instant::now() >= self.deadline {
            return Err(IoError::new(
                ErrorKind::TimedOut,
                "duration lookup timed out",
            ));
        }
        if self.request_count >= self.limits.max_requests {
            return Err(IoError::other("duration range request limit reached"));
        }
        let remaining_bytes = self.limits.max_bytes.saturating_sub(self.downloaded_bytes);
        if remaining_bytes == 0 {
            return Err(IoError::other("duration range byte limit reached"));
        }
        let start = self.position / self.limits.chunk_bytes * self.limits.chunk_bytes;
        let length = self
            .limits
            .chunk_bytes
            .min(self.total_length.saturating_sub(start))
            .min(remaining_bytes);
        if length == 0 {
            return Err(IoError::other("duration range byte limit reached"));
        }
        let end = start + length - 1;
        let timeout = self.deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(IoError::new(
                ErrorKind::TimedOut,
                "duration lookup timed out",
            ));
        }
        self.request_count += 1;
        let response = self
            .client
            .get(&self.url)
            .header(RANGE, format!("bytes={start}-{end}"))
            .timeout(timeout)
            .send()
            .map_err(|_| IoError::other("duration range request failed"))?;
        if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(IoError::other(
                "duration range response was not partial content",
            ));
        }
        let content_range = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|header| header.to_str().ok())
            .and_then(parse_content_range)
            .ok_or_else(|| IoError::other("invalid duration content range"))?;
        if content_range != (start, end, self.total_length) {
            return Err(IoError::other(
                "duration content range did not match request",
            ));
        }
        if response
            .content_length()
            .is_some_and(|content_length| content_length != length)
        {
            return Err(IoError::other(
                "duration range response length did not match request",
            ));
        }
        let mut response = response;
        let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or_default());
        response
            .by_ref()
            .take(length)
            .read_to_end(&mut bytes)
            .map_err(|_| IoError::other("duration range response body failed"))?;
        if bytes.len() as u64 != length {
            return Err(IoError::other(
                "duration range response length did not match request",
            ));
        }
        self.downloaded_bytes += length;
        self.cached_start = start;
        self.cached = bytes;
        Ok(())
    }
}

impl Read for BoundedRangeSource {
    fn read(&mut self, output: &mut [u8]) -> IoResult<usize> {
        if output.is_empty() || self.position >= self.total_length {
            return Ok(0);
        }
        if self.cancelled.load(Ordering::Acquire) || Instant::now() >= self.deadline {
            return Err(IoError::new(
                ErrorKind::TimedOut,
                "duration lookup timed out",
            ));
        }
        let cached_end = self.cached_start.saturating_add(self.cached.len() as u64);
        if self.position < self.cached_start || self.position >= cached_end {
            self.fetch_position()?;
        }
        let offset = usize::try_from(self.position - self.cached_start)
            .map_err(|_| IoError::other("invalid duration range offset"))?;
        let count = output
            .len()
            .min(self.cached.len().saturating_sub(offset))
            .min(usize::try_from(self.total_length - self.position).unwrap_or(usize::MAX));
        if count == 0 {
            return Err(IoError::other("duration range returned no data"));
        }
        output[..count].copy_from_slice(&self.cached[offset..offset + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for BoundedRangeSource {
    fn seek(&mut self, position: SeekFrom) -> IoResult<u64> {
        let (base, offset) = match position {
            SeekFrom::Start(position) => {
                self.position = position;
                return Ok(position);
            }
            SeekFrom::Current(offset) => (self.position as i128, offset as i128),
            SeekFrom::End(offset) => (self.total_length as i128, offset as i128),
        };
        let next = base + offset;
        if next < 0 || next > u64::MAX as i128 {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "invalid duration seek",
            ));
        }
        self.position = next as u64;
        Ok(self.position)
    }
}

impl MediaSource for BoundedRangeSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.total_length)
    }
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Cursor, Read, Seek, SeekFrom, Write},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use super::{
        BoundedRangeSource, RangeLimits, duration_from_codec_params, lookup_attachment_duration,
        parse_content_range, probe_duration_from_source, probe_duration_with_limits,
    };
    use symphonia::core::{codecs::CodecParameters, io::MediaSource};

    struct CursorSource(Cursor<&'static [u8]>);

    impl Read for CursorSource {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(output)
        }
    }

    impl Seek for CursorSource {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(position)
        }
    }

    impl MediaSource for CursorSource {
        fn is_seekable(&self) -> bool {
            true
        }

        fn byte_len(&self) -> Option<u64> {
            Some(self.0.get_ref().len() as u64)
        }
    }

    struct TestServer {
        url: String,
        requests: Arc<AtomicUsize>,
        bytes: Arc<AtomicU64>,
    }

    #[test]
    fn probes_supported_fixture_formats_from_container_metadata() {
        for (name, body) in [
            (
                "tone.mp3",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.mp3").as_slice(),
            ),
            (
                "tone.m4a",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.m4a").as_slice(),
            ),
            (
                "video-index-at-end.mp4",
                include_bytes!(
                    "../../../wotoha-runtime/fixtures/attachments/video-index-at-end.mp4"
                )
                .as_slice(),
            ),
            (
                "tone.wav",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.wav").as_slice(),
            ),
            (
                "tone.flac",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.flac").as_slice(),
            ),
            (
                "vorbis.ogg",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/vorbis.ogg")
                    .as_slice(),
            ),
        ] {
            let source = CursorSource(Cursor::new(body));
            let duration = probe_duration_from_source(Box::new(source), name)
                .unwrap_or_else(|| panic!("{name} should expose an audio duration"));
            assert!(
                (duration.as_secs_f64() - 2.0).abs() < 0.3,
                "{name}: {duration:?}"
            );
        }
    }

    fn serve(body: &'static [u8], delay: Duration) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::new(AtomicU64::new(0));
        let request_count = requests.clone();
        let byte_count = bytes.clone();
        thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let mut request = Vec::new();
                let mut byte = [0; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    request.push(byte[0]);
                }
                if request.is_empty() {
                    continue;
                }
                request_count.fetch_add(1, Ordering::SeqCst);
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
                let range = request
                    .lines()
                    .find_map(|line| line.strip_prefix("range: bytes="))
                    .unwrap();
                let (start, end) = range.trim().split_once('-').unwrap();
                let start = start.parse::<usize>().unwrap();
                let end = end.parse::<usize>().unwrap().min(body.len() - 1);
                let selected = &body[start..=end];
                byte_count.fetch_add(selected.len() as u64, Ordering::SeqCst);
                let headers = format!(
                    "HTTP/1.1 206 Partial Content\r\ncontent-length: {}\r\ncontent-range: bytes {start}-{end}/{}\r\nconnection: close\r\n\r\n",
                    selected.len(),
                    body.len()
                );
                let _ = stream.write_all(headers.as_bytes());
                let _ = stream.write_all(selected);
            }
        });
        TestServer {
            url: format!("http://{address}/attachment?sig=private"),
            requests,
            bytes,
        }
    }

    fn limits(
        timeout: Duration,
        max_requests: u8,
        max_bytes: u64,
        chunk_bytes: u64,
    ) -> RangeLimits {
        RangeLimits {
            timeout,
            max_requests,
            max_bytes,
            chunk_bytes,
        }
    }

    #[test]
    fn production_limits_include_the_existing_type_probe() {
        let limits = RangeLimits::production();
        assert_eq!(
            u16::from(limits.max_requests) + 1,
            u16::from(super::MAX_DURATION_REQUESTS)
        );
        assert_eq!(limits.max_bytes + 1, super::MAX_DURATION_BYTES);
        assert!(limits.timeout <= Duration::from_secs(3));
    }

    #[tokio::test]
    async fn probes_supported_attachment_containers_without_decoding() {
        for (name, body) in [
            (
                "tone.mp3",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.mp3").as_slice(),
            ),
            (
                "tone.m4a",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.m4a").as_slice(),
            ),
            (
                "video-index-at-end.mp4",
                include_bytes!(
                    "../../../wotoha-runtime/fixtures/attachments/video-index-at-end.mp4"
                )
                .as_slice(),
            ),
            (
                "tone.wav",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.wav").as_slice(),
            ),
            (
                "tone.flac",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.flac").as_slice(),
            ),
            (
                "vorbis.ogg",
                include_bytes!("../../../wotoha-runtime/fixtures/attachments/vorbis.ogg")
                    .as_slice(),
            ),
        ] {
            let server = serve(body, Duration::ZERO);
            let duration =
                lookup_attachment_duration(server.url, name.to_owned(), body.len() as u64)
                    .await
                    .unwrap_or_else(|| panic!("{name} should expose an audio duration"));
            assert!(
                (duration.as_secs_f64() - 2.0).abs() < 0.3,
                "{name}: {duration:?}"
            );
            assert!(server.requests.load(Ordering::SeqCst) <= 16, "{name}");
            assert!(
                server.bytes.load(Ordering::SeqCst) <= 4 * 1024 * 1024,
                "{name}"
            );
        }
    }

    #[test]
    fn unknown_and_implausible_lengths_stay_unknown() {
        let unknown = CursorSource(Cursor::new(b"not a media container"));
        assert_eq!(
            probe_duration_from_source(Box::new(unknown), "unknown.mp3"),
            None
        );
        let opus_webm = CursorSource(Cursor::new(
            include_bytes!("../../../wotoha-runtime/fixtures/attachments/video.webm").as_slice(),
        ));
        assert_eq!(
            probe_duration_from_source(Box::new(opus_webm), "video.webm"),
            Some(Duration::from_millis(2_008))
        );
        let streamed_webm = CursorSource(Cursor::new(
            include_bytes!("../../../wotoha-runtime/fixtures/attachments/streamed.webm").as_slice(),
        ));
        assert_eq!(
            probe_duration_from_source(Box::new(streamed_webm), "streamed.webm"),
            None
        );

        let mut params = CodecParameters::new();
        params
            .with_sample_rate(48_000)
            .with_n_frames(48_000 * 60 * 60 * 24 + 1);
        assert_eq!(duration_from_codec_params(&params), None);
        let mut sample_rate_fallback = CodecParameters::new();
        sample_rate_fallback.with_sample_rate(10).with_n_frames(25);
        assert_eq!(
            duration_from_codec_params(&sample_rate_fallback),
            Some(Duration::from_millis(2_500))
        );
        let mut zero = CodecParameters::new();
        zero.with_sample_rate(48_000).with_n_frames(0);
        assert_eq!(duration_from_codec_params(&zero), None);

        let mut opus = CodecParameters::new();
        opus.for_codec(symphonia::core::codecs::CODEC_TYPE_OPUS)
            .with_sample_rate(48_000)
            .with_time_base(symphonia::core::units::TimeBase::new(1, 48_000))
            .with_n_frames(48_000 * 60);
        assert_eq!(
            duration_from_codec_params(&opus),
            Some(Duration::from_secs(60))
        );

        let mut opus_webm_without_length = CodecParameters::new();
        opus_webm_without_length
            .for_codec(symphonia::core::codecs::CODEC_TYPE_OPUS)
            .with_sample_rate(48_000)
            .with_time_base(symphonia::core::units::TimeBase::new(1, 1_000));
        assert_eq!(duration_from_codec_params(&opus_webm_without_length), None);
    }

    #[test]
    fn probes_ogg_opus_duration_from_container_metadata() {
        let opus = CursorSource(Cursor::new(
            include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.opus").as_slice(),
        ));
        let duration = probe_duration_from_source(Box::new(opus), "tone.opus")
            .expect("Ogg Opus should report a container duration");
        assert!(
            (duration.as_secs_f64() - 0.5065).abs() < 0.01,
            "{duration:?}"
        );
    }

    #[tokio::test]
    async fn slow_range_lookup_hits_its_deadline_and_keeps_the_url_private() {
        let body =
            include_bytes!("../../../wotoha-runtime/fixtures/attachments/tone.wav").as_slice();
        let server = serve(body, Duration::from_millis(250));
        let cancelled = Arc::new(AtomicBool::new(false));
        let url = server.url.clone();
        let started = Instant::now();
        let duration = tokio::task::spawn_blocking(move || {
            probe_duration_with_limits(
                &url,
                "tone.wav",
                body.len() as u64,
                limits(Duration::from_millis(100), 16, 4 * 1024 * 1024, 256 * 1024),
                cancelled,
            )
        })
        .await
        .unwrap();
        assert_eq!(duration, None);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!format!("{duration:?}").contains("private"));
    }

    #[test]
    fn range_reader_enforces_request_and_byte_caps() {
        let body: &'static [u8] = b"0123456789abcdef";
        for (max_requests, max_bytes) in [(1, 16), (16, 4)] {
            let server = serve(body, Duration::ZERO);
            let client = reqwest::blocking::Client::new();
            let mut reader = BoundedRangeSource::new(
                client,
                &server.url,
                body.len() as u64,
                Instant::now() + Duration::from_secs(1),
                limits(Duration::from_secs(1), max_requests, max_bytes, 4),
                Arc::new(AtomicBool::new(false)),
            );
            let mut received = Vec::new();
            let result = reader.read_to_end(&mut received);
            assert!(result.is_err());
            assert!(received.len() as u64 <= max_bytes);
            assert!(server.requests.load(Ordering::SeqCst) <= max_requests as usize);
            assert!(server.bytes.load(Ordering::SeqCst) <= max_bytes);
        }
    }

    #[test]
    fn content_range_parsing_requires_byte_ranges() {
        assert_eq!(parse_content_range("bytes 2-7/9"), Some((2, 7, 9)));
        assert_eq!(parse_content_range("bytes 2-7/*"), None);
        assert_eq!(parse_content_range("items 2-7/9"), None);
    }
}
