use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use songbird::input::{
    AsyncAdapterStream, AsyncReadOnlySource, Input, LiveInput, Parsed, RawAdapter,
};
use symphonia::core::{
    audio::SampleBuffer,
    errors::Error as SymphoniaError,
    formats::{SeekMode, SeekTo},
    units::Time,
};
use timestretch::{StreamProcessor, StretchError};
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use wotoha_core::automix::TempoEnvelope;

use crate::{seekable_http::BUFFER_BYTES, stream_error::HttpStreamError};

use crate::transition_dsp::{EqualizerControl, OutputTimeline, ThreeBandEqualizer};

// `timestretch 0.4.0/src/stream/processor.rs` uses this exact threshold for
// its bit-exact unity-ratio passthrough (target, current, and pitch ratios).
const UPSTREAM_RATIO_SNAP_THRESHOLD: f64 = 0.0001;

pub(crate) struct TempoStretchProcessor {
    // `None` is a deliberate global identity-envelope bypass.  Keeping the
    // upstream processor out of this path preserves frame 0 and avoids
    // assigning its nominal 6144-frame latency to a passthrough stream.
    inner: Option<StreamProcessor>,
    envelope: TempoEnvelope,
    sample_rate: u32,
    channels: usize,
    /// PCM frames emitted by the processor.
    ///
    /// `timestretch::StreamProcessor::latency_samples` is unfortunately named:
    /// its result is a per-channel frame count (as its `latency_secs` API and
    /// implementation make clear), not an interleaved-value count.
    emitted_frames: usize,
    latency_frames: usize,
    latency_values: usize,
    pending_value: Option<f32>,
}

#[derive(Clone, Copy)]
pub(crate) struct StretchTimeline {
    pub(crate) source_start: std::time::Duration,
    pub(crate) envelope: TempoEnvelope,
}

#[cfg(test)]
pub(crate) fn build_stretched_input(
    input: Input,
    source_start: std::time::Duration,
    envelope: TempoEnvelope,
) -> Result<(Input, StretchTimeline), String> {
    build_stretched_input_with_equalizer(input, source_start, envelope, None)
}

pub(crate) fn build_stretched_input_with_equalizer(
    input: Input,
    source_start: std::time::Duration,
    envelope: TempoEnvelope,
    equalizer: Option<EqualizerControl>,
) -> Result<(Input, StretchTimeline), String> {
    let Input::Live(LiveInput::Parsed(parsed), _) = input else {
        return Err("tempo stretching requires a parsed input".into());
    };
    let sample_rate = parsed
        .decoder
        .codec_params()
        .sample_rate
        .ok_or_else(|| "tempo stretching requires a known sample rate".to_owned())?;
    let channels = output_channel_count(
        parsed
            .decoder
            .codec_params()
            .channels
            .map(|channels| channels.count()),
    );
    let source_bpm = 120.0;
    let target_bpm = source_bpm * f64::from(envelope.initial_speed);
    let processor =
        TempoStretchProcessor::new(source_bpm, target_bpm, sample_rate, channels, envelope)
            .map_err(|error| error.to_string())?;
    let source_skip_frames = duration_frames(source_start, sample_rate);

    let cancelled = Arc::new(AtomicBool::new(false));
    let (reader, writer) = tokio::io::duplex(384 * 1024);
    let source = AsyncReadOnlySource::new(CancelOnDropReader {
        inner: reader,
        cancelled: cancelled.clone(),
    });
    let adapter = AsyncAdapterStream::new(Box::new(source), 128 * 1024);
    let output: Input = RawAdapter::new(adapter, sample_rate, channels as u32).into();
    let runtime = tokio::runtime::Handle::current();
    let worker = PcmWorker {
        writer,
        source_start,
        source_skip_frames,
        output_channels: channels,
        cancelled,
        runtime,
        equalizer,
    };
    tokio::task::spawn_blocking(move || {
        if let Err(error) = decode_and_stretch(parsed, processor, worker) {
            tracing::warn!(%error, "AutoMix tempo-stretch worker stopped");
        }
    });
    Ok((
        output,
        StretchTimeline {
            source_start,
            envelope,
        },
    ))
}

#[cfg(test)]
pub(crate) fn build_trimmed_input(
    input: Input,
    source_start: std::time::Duration,
) -> Result<Input, String> {
    build_trimmed_input_with_equalizer(input, source_start, None)
}

pub(crate) fn build_trimmed_input_with_equalizer(
    input: Input,
    source_start: std::time::Duration,
    equalizer: Option<EqualizerControl>,
) -> Result<Input, String> {
    if source_start.is_zero() {
        return Ok(input);
    }
    let Input::Live(LiveInput::Parsed(parsed), _) = input else {
        return Err("source trimming requires a parsed input".into());
    };
    let sample_rate = parsed
        .decoder
        .codec_params()
        .sample_rate
        .ok_or_else(|| "source trimming requires a known sample rate".to_owned())?;
    let channels = output_channel_count(
        parsed
            .decoder
            .codec_params()
            .channels
            .map(|channels| channels.count()),
    );

    let source_skip_frames = duration_frames(source_start, sample_rate);
    let cancelled = Arc::new(AtomicBool::new(false));
    let (reader, writer) = tokio::io::duplex(384 * 1024);
    let source = AsyncReadOnlySource::new(CancelOnDropReader {
        inner: reader,
        cancelled: cancelled.clone(),
    });
    let adapter = AsyncAdapterStream::new(Box::new(source), 128 * 1024);
    let output: Input = RawAdapter::new(adapter, sample_rate, channels as u32).into();
    let runtime = tokio::runtime::Handle::current();
    let worker = PcmWorker {
        writer,
        source_start,
        source_skip_frames,
        output_channels: channels,
        cancelled,
        runtime,
        equalizer,
    };
    tokio::task::spawn_blocking(move || {
        if let Err(error) = decode_and_trim(parsed, worker) {
            tracing::warn!(%error, "AutoMix source-trim worker stopped");
        }
    });
    Ok(output)
}

#[derive(Clone, Debug)]
pub(crate) struct RestoredStartError {
    pub(crate) message: String,
    pub(crate) http_status: Option<u16>,
}

const RESTORED_SEEK_PREROLL: Duration = Duration::from_millis(250);

/// Seek and decode the first restored audio on a blocking worker before the
/// resulting stream can be handed to Songbird's mixer.
pub(crate) async fn build_seeked_input_with_equalizer(
    input: Input,
    source_start: Duration,
    equalizer: Option<EqualizerControl>,
    source_cancellation: CancellationToken,
    buffer_limit: Arc<AtomicUsize>,
    timeout: Duration,
) -> Result<Input, RestoredStartError> {
    let Input::Live(LiveInput::Parsed(parsed), _) = input else {
        return Err(RestoredStartError {
            message: "restored source must be parsed before seeking".into(),
            http_status: None,
        });
    };
    let sample_rate = parsed
        .decoder
        .codec_params()
        .sample_rate
        .filter(|rate| *rate > 0)
        .ok_or_else(|| RestoredStartError {
            message: "restored source seek requires a known sample rate".into(),
            http_status: None,
        })?;
    let channels = output_channel_count(
        parsed
            .decoder
            .codec_params()
            .channels
            .map(|channels| channels.count()),
    );

    let cancelled = Arc::new(AtomicBool::new(false));
    let (reader, writer) = tokio::io::duplex(384 * 1024);
    let source = AsyncReadOnlySource::new(CancelOnDropReader {
        inner: reader,
        cancelled: cancelled.clone(),
    });
    let adapter = AsyncAdapterStream::new(Box::new(source), 128 * 1024);
    let output: Input = RawAdapter::new(adapter, sample_rate, channels as u32).into();
    let (ready_tx, ready_rx) = oneshot::channel();
    let worker = PcmWorker {
        writer,
        source_start,
        source_skip_frames: 0,
        output_channels: channels,
        cancelled: cancelled.clone(),
        runtime: tokio::runtime::Handle::current(),
        equalizer,
    };
    let worker_cancelled = cancelled.clone();
    let warning_cancelled = worker_cancelled.clone();
    let task = tokio::task::spawn_blocking(move || {
        let mut ready_tx = Some(ready_tx);
        let result =
            decode_after_container_seek(parsed, worker, sample_rate, &buffer_limit, &mut ready_tx);
        if let Err(error) = &result {
            if let Some(ready_tx) = ready_tx.take() {
                let _ = ready_tx.send(Err(error.clone()));
            } else if !warning_cancelled.load(Ordering::Relaxed) {
                tracing::warn!(
                    error = error.message.as_str(),
                    "restored source decoder stopped"
                );
            }
        }
        result
    });

    match tokio::time::timeout(timeout, ready_rx).await {
        Ok(Ok(Ok(()))) => {
            drop(task);
            Ok(output)
        }
        Ok(Ok(Err(error))) => {
            worker_cancelled.store(true, Ordering::Relaxed);
            source_cancellation.cancel();
            drop(output);
            let _ = task.await;
            Err(error)
        }
        Ok(Err(_)) => {
            worker_cancelled.store(true, Ordering::Relaxed);
            source_cancellation.cancel();
            drop(output);
            let _ = task.await;
            Err(RestoredStartError {
                message: "restored source worker ended before producing audio".into(),
                http_status: None,
            })
        }
        Err(_) => {
            worker_cancelled.store(true, Ordering::Relaxed);
            source_cancellation.cancel();
            drop(output);
            let _ = task.await;
            Err(RestoredStartError {
                message: "restored source seek and first decode exceeded its deadline".into(),
                http_status: None,
            })
        }
    }
}

fn decode_after_container_seek(
    mut parsed: Parsed,
    mut worker: PcmWorker,
    sample_rate: u32,
    buffer_limit: &AtomicUsize,
    ready_tx: &mut Option<oneshot::Sender<Result<(), RestoredStartError>>>,
) -> Result<(), RestoredStartError> {
    let time_base = parsed
        .format
        .tracks()
        .iter()
        .find(|track| track.id == parsed.track_id)
        .and_then(|track| track.codec_params.time_base)
        .ok_or_else(|| RestoredStartError {
            message: "restored source seek requires a container time base".into(),
            http_status: None,
        })?;
    // Seek just before the saved timestamp so demuxers that land on the first
    // packet after the requested timestamp still leave a packet-boundary tail
    // to trim exactly to the saved position.
    let seek_time = worker.source_start.saturating_sub(RESTORED_SEEK_PREROLL);
    let seeked = parsed
        .format
        .seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::from(seek_time),
                track_id: Some(parsed.track_id),
            },
        )
        .map_err(restored_seek_error)?;
    let requested_seconds = worker.source_start.as_secs_f64();
    let actual_time = time_base.calc_time(seeked.actual_ts);
    let actual_seconds = actual_time.seconds as f64 + actual_time.frac;
    if seeked.track_id != parsed.track_id {
        return Err(RestoredStartError {
            message: "container seek selected a different audio track".into(),
            http_status: None,
        });
    }
    parsed.decoder.reset();
    buffer_limit.store(BUFFER_BYTES, Ordering::Release);

    let delta_seconds = requested_seconds - actual_seconds;
    if !delta_seconds.is_finite() || delta_seconds < -1.0 / f64::from(sample_rate) {
        return Err(RestoredStartError {
            message: format!(
                "container seek landed after the requested position (actual={actual_seconds:.9}s, requested={requested_seconds:.9}s)"
            ),
            http_status: None,
        });
    }
    let timestamp_tick = time_base.calc_time(1);
    let timestamp_uncertainty_frames =
        ((timestamp_tick.seconds as f64 + timestamp_tick.frac) * f64::from(sample_rate)).ceil();
    let remaining_frames = (delta_seconds.max(0.0) * f64::from(sample_rate)).ceil();
    if remaining_frames + timestamp_uncertainty_frames > usize::MAX as f64 {
        return Err(RestoredStartError {
            message: "container seek remainder exceeds decoder limits".into(),
            http_status: None,
        });
    }
    // Packet timestamps are quantized to the container time base. Starting
    // from the preceding packet can therefore leave up to one timestamp tick
    // of pre-position audio in the first decoded block.
    worker.source_skip_frames = remaining_frames as usize + timestamp_uncertainty_frames as usize;
    let mut equalizer = worker.equalizer.take().map(|control| {
        StreamEqualizer::new(
            control,
            sample_rate,
            worker.output_channels,
            OutputTimeline::trimmed(worker.source_start),
        )
    });

    loop {
        if worker.cancelled.load(Ordering::Relaxed) {
            return Err(RestoredStartError {
                message: "restored source seek was cancelled".into(),
                http_status: None,
            });
        }
        let packet = match parsed.format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                if ready_tx.is_some() {
                    return Err(RestoredStartError {
                        message: "container seek produced no decodable audio packet".into(),
                        http_status: None,
                    });
                }
                break;
            }
            Err(error) => return Err(restored_seek_error(error)),
        };
        if packet.track_id() != parsed.track_id {
            continue;
        }
        let decoded = match parsed.decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(error) => return Err(restored_seek_error(error)),
        };
        let input_channels = decoded.spec().channels.count();
        if input_channels == 0 {
            return Err(RestoredStartError {
                message: "decoded restored audio has no channels".into(),
                http_status: None,
            });
        }
        let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
        buffer.copy_interleaved_ref(decoded);
        let available_frames = buffer.samples().len() / input_channels;
        let skip_frames = worker.source_skip_frames.min(available_frames);
        worker.source_skip_frames -= skip_frames;
        let source = &buffer.samples()[skip_frames * input_channels..];
        if source.is_empty() {
            continue;
        }
        let mut normalized = Vec::new();
        let samples = normalize_channels(
            source,
            input_channels,
            worker.output_channels,
            &mut normalized,
        )
        .map_err(|message| RestoredStartError {
            message,
            http_status: None,
        })?;
        let mut discard = 0;
        if let Some(equalizer) = equalizer.as_mut() {
            let mut samples = samples.to_vec();
            write_pcm_with_equalizer(
                &mut worker.writer,
                &mut samples,
                &mut discard,
                &worker.cancelled,
                &worker.runtime,
                worker.output_channels,
                Some(equalizer),
            )
            .map_err(|message| RestoredStartError {
                message,
                http_status: None,
            })?;
        } else {
            write_pcm(
                &mut worker.writer,
                samples,
                &mut discard,
                &worker.cancelled,
                &worker.runtime,
                worker.output_channels,
            )
            .map_err(|message| RestoredStartError {
                message,
                http_status: None,
            })?;
        }
        if let Some(ready_tx) = ready_tx.take() {
            let _ = ready_tx.send(Ok(()));
        }
    }
    let _ = worker.runtime.block_on(worker.writer.shutdown());
    Ok(())
}

fn restored_seek_error(error: SymphoniaError) -> RestoredStartError {
    let http_status = match &error {
        SymphoniaError::IoError(error) => error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<HttpStreamError>())
            .map(|error| error.status()),
        _ => None,
    };
    RestoredStartError {
        message: error.to_string(),
        http_status,
    }
}

fn output_channel_count(metadata_channels: Option<usize>) -> usize {
    metadata_channels
        .filter(|channels| (1..=2).contains(channels))
        .unwrap_or(2)
}

fn duration_frames(duration: std::time::Duration, sample_rate: u32) -> usize {
    (duration.as_secs_f64() * f64::from(sample_rate)) as usize
}

struct CancelOnDropReader<R> {
    inner: R,
    cancelled: Arc<AtomicBool>,
}

impl<R: AsyncRead + Unpin> AsyncRead for CancelOnDropReader<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(context, buffer)
    }
}

impl<R> Drop for CancelOnDropReader<R> {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

struct PcmWorker {
    writer: tokio::io::DuplexStream,
    source_start: std::time::Duration,
    source_skip_frames: usize,
    output_channels: usize,
    cancelled: Arc<AtomicBool>,
    runtime: tokio::runtime::Handle,
    equalizer: Option<EqualizerControl>,
}

fn decode_and_stretch(
    mut parsed: songbird::input::Parsed,
    mut processor: TempoStretchProcessor,
    mut worker: PcmWorker,
) -> Result<(), String> {
    let mut discard_output = processor.latency_frames();
    let mut equalizer = worker.equalizer.take().map(|control| {
        StreamEqualizer::new(
            control,
            processor.sample_rate,
            processor.channels,
            OutputTimeline::stretched(worker.source_start, processor.envelope),
        )
    });
    loop {
        if worker.cancelled.load(Ordering::Relaxed) {
            break;
        }
        let packet = match parsed.format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(error) => return Err(error.to_string()),
        };
        if packet.track_id() != parsed.track_id {
            continue;
        }
        let decoded = match parsed.decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(error) => return Err(error.to_string()),
        };
        let input_channels = decoded.spec().channels.count();
        if input_channels == 0 {
            return Err("decoded audio has no channels".into());
        }
        let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
        buffer.copy_interleaved_ref(decoded);
        let available_frames = buffer.samples().len() / input_channels;
        let skip_frames = worker.source_skip_frames.min(available_frames);
        worker.source_skip_frames -= skip_frames;
        let source = &buffer.samples()[skip_frames * input_channels..];
        let mut normalized = Vec::new();
        let input = normalize_channels(
            source,
            input_channels,
            worker.output_channels,
            &mut normalized,
        )?;
        if input.is_empty() {
            continue;
        }
        let mut output = Vec::with_capacity(input.len() * 2 + processor.latency_values());
        processor
            .process_into(input, &mut output)
            .map_err(|error| error.to_string())?;
        write_pcm_with_equalizer(
            &mut worker.writer,
            &mut output,
            &mut discard_output,
            &worker.cancelled,
            &worker.runtime,
            processor.channels,
            equalizer.as_mut(),
        )?;
    }
    let mut output = Vec::with_capacity(processor.latency_values().saturating_mul(4));
    processor
        .flush_into(&mut output)
        .map_err(|error| error.to_string())?;
    write_pcm_with_equalizer(
        &mut worker.writer,
        &mut output,
        &mut discard_output,
        &worker.cancelled,
        &worker.runtime,
        processor.channels,
        equalizer.as_mut(),
    )?;
    let _ = worker.runtime.block_on(worker.writer.shutdown());
    Ok(())
}

fn decode_and_trim(
    mut parsed: songbird::input::Parsed,
    mut worker: PcmWorker,
) -> Result<(), String> {
    let sample_rate = parsed
        .decoder
        .codec_params()
        .sample_rate
        .ok_or_else(|| "source trimming requires a known sample rate".to_owned())?;
    let mut equalizer = worker.equalizer.take().map(|control| {
        StreamEqualizer::new(
            control,
            sample_rate,
            worker.output_channels,
            OutputTimeline::trimmed(worker.source_start),
        )
    });
    loop {
        if worker.cancelled.load(Ordering::Relaxed) {
            break;
        }
        let packet = match parsed.format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(error) => return Err(error.to_string()),
        };
        if packet.track_id() != parsed.track_id {
            continue;
        }
        let decoded = match parsed.decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(error) => return Err(error.to_string()),
        };
        let input_channels = decoded.spec().channels.count();
        if input_channels == 0 {
            return Err("decoded audio has no channels".into());
        }
        let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
        buffer.copy_interleaved_ref(decoded);
        let available_frames = buffer.samples().len() / input_channels;
        let skip_frames = worker.source_skip_frames.min(available_frames);
        worker.source_skip_frames -= skip_frames;
        let source = &buffer.samples()[skip_frames * input_channels..];
        if !source.is_empty() {
            let mut normalized = Vec::new();
            let samples = normalize_channels(
                source,
                input_channels,
                worker.output_channels,
                &mut normalized,
            )?;
            let mut discard = 0;
            if let Some(equalizer) = equalizer.as_mut() {
                let mut owned = samples.to_vec();
                write_pcm_with_equalizer(
                    &mut worker.writer,
                    &mut owned,
                    &mut discard,
                    &worker.cancelled,
                    &worker.runtime,
                    worker.output_channels,
                    Some(equalizer),
                )?;
            } else {
                write_pcm(
                    &mut worker.writer,
                    samples,
                    &mut discard,
                    &worker.cancelled,
                    &worker.runtime,
                    worker.output_channels,
                )?;
            }
        }
    }
    let _ = worker.runtime.block_on(worker.writer.shutdown());
    Ok(())
}

fn normalize_channels<'a>(
    samples: &'a [f32],
    input_channels: usize,
    output_channels: usize,
    output: &'a mut Vec<f32>,
) -> Result<&'a [f32], String> {
    if input_channels == 0 || output_channels == 0 || !samples.len().is_multiple_of(input_channels)
    {
        return Err("invalid decoded channel layout".into());
    }
    if input_channels == output_channels {
        return Ok(samples);
    }

    output.clear();
    output.reserve(samples.len() / input_channels * output_channels);
    for frame in samples.chunks_exact(input_channels) {
        match output_channels {
            1 => output.push(frame.iter().copied().sum::<f32>() / input_channels as f32),
            2 if input_channels == 1 => output.extend_from_slice(&[frame[0], frame[0]]),
            2 => output.extend_from_slice(&frame[..2]),
            _ => {
                return Err(format!(
                    "unsupported output channel count: {output_channels}"
                ));
            }
        }
    }
    Ok(output)
}

fn write_pcm(
    writer: &mut tokio::io::DuplexStream,
    samples: &[f32],
    discard_frames: &mut usize,
    cancelled: &AtomicBool,
    runtime: &tokio::runtime::Handle,
    channels: usize,
) -> Result<(), String> {
    let skip = discard_interleaved_frames(samples, discard_frames, channels)
        .map_err(|error| error.to_string())?;
    if skip == samples.len() || cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    let samples = &samples[skip..];
    let mut bytes = Vec::with_capacity(std::mem::size_of_val(samples));
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    runtime
        .block_on(writer.write_all(&bytes))
        .map_err(|error| error.to_string())
}

struct StreamEqualizer {
    processor: ThreeBandEqualizer,
    timeline: OutputTimeline,
    output_frames: u64,
    channels: usize,
}

impl StreamEqualizer {
    fn new(
        control: EqualizerControl,
        sample_rate: u32,
        channels: usize,
        timeline: OutputTimeline,
    ) -> Self {
        Self {
            processor: ThreeBandEqualizer::new(control, sample_rate, channels),
            timeline,
            output_frames: 0,
            channels,
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        if self.channels == 0 {
            return;
        }
        self.processor
            .process_interleaved(samples, self.output_frames, self.timeline);
        self.output_frames += (samples.len() / self.channels) as u64;
    }
}

fn write_pcm_with_equalizer(
    writer: &mut tokio::io::DuplexStream,
    samples: &mut [f32],
    discard_frames: &mut usize,
    cancelled: &AtomicBool,
    runtime: &tokio::runtime::Handle,
    channels: usize,
    equalizer: Option<&mut StreamEqualizer>,
) -> Result<(), String> {
    let Some(equalizer) = equalizer else {
        return write_pcm(
            writer,
            samples,
            discard_frames,
            cancelled,
            runtime,
            channels,
        );
    };
    let skip = discard_interleaved_frames(samples, discard_frames, channels)
        .map_err(|error| error.to_string())?;
    if skip == samples.len() || cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    let samples = &mut samples[skip..];
    equalizer.process(samples);
    let mut bytes = Vec::with_capacity(std::mem::size_of_val(samples));
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    runtime
        .block_on(writer.write_all(&bytes))
        .map_err(|error| error.to_string())
}

impl TempoStretchProcessor {
    pub(crate) fn new(
        source_bpm: f64,
        target_bpm: f64,
        sample_rate: u32,
        channels: usize,
        envelope: TempoEnvelope,
    ) -> Result<Self, StretchError> {
        if sample_rate == 0 {
            return Err(StretchError::InvalidFormat(
                "sample rate must be greater than zero".into(),
            ));
        }
        if !(1..=2).contains(&channels) {
            return Err(StretchError::InvalidFormat(format!(
                "supported channel counts are 1 or 2, got {channels}"
            )));
        }

        let bypass = envelope_is_global_identity(envelope);
        let inner = if bypass {
            None
        } else {
            Some(StreamProcessor::try_from_tempo(
                source_bpm,
                target_bpm,
                sample_rate,
                channels as u32,
            )?)
        };
        let processor_latency_frames = inner.as_ref().map_or(0, StreamProcessor::latency_samples);
        let latency_frames = effective_latency_frames(envelope, processor_latency_frames);
        let latency_values = interleaved_values(latency_frames, channels).ok_or_else(|| {
            StretchError::InvalidFormat(
                "time-stretch latency exceeds interleaved PCM limits".into(),
            )
        })?;
        Ok(Self {
            inner,
            envelope,
            sample_rate,
            channels,
            emitted_frames: 0,
            latency_frames,
            latency_values,
            pending_value: None,
        })
    }

    /// Processes whole interleaved frames. Empty input is a valid no-op;
    /// malformed partial frames are rejected without modifying output.
    pub(crate) fn process_into(
        &mut self,
        input: &[f32],
        output: &mut Vec<f32>,
    ) -> Result<(), StretchError> {
        validate_interleaved_input(input, self.channels)?;
        if input.iter().any(|sample| !sample.is_finite()) {
            return Err(StretchError::NonFiniteInput);
        }

        if self.inner.is_none() {
            output.reserve(input.len());
            output.extend_from_slice(input);
            self.record_emitted_values(input.len())?;
            return Ok(());
        }

        let output_elapsed =
            audible_output_elapsed(self.emitted_frames, self.latency_frames, self.sample_rate);
        let speed = self.envelope.speed_at(output_elapsed);
        self.inner
            .as_mut()
            .expect("checked above")
            .set_stretch_ratio(1.0 / f64::from(speed))?;
        let mut generated = Vec::with_capacity(input.len().saturating_mul(2) + self.latency_values);
        self.inner
            .as_mut()
            .expect("checked above")
            .process_into(input, &mut generated)?;
        let emitted_values = self.append_complete_output(&generated, output)?;
        self.record_emitted_values(emitted_values)?;
        Ok(())
    }

    pub(crate) fn flush_into(&mut self, output: &mut Vec<f32>) -> Result<(), StretchError> {
        if self.inner.is_none() {
            return Ok(());
        }
        let mut generated = Vec::with_capacity(self.latency_values.saturating_mul(4));
        self.inner
            .as_mut()
            .expect("checked above")
            .flush_into(&mut generated)?;
        let mut emitted_values = self.append_complete_output(&generated, output)?;
        if let Some(pending) = self.pending_value.take() {
            // The upstream flush length correction can round to one value in
            // a stereo stream. Complete that terminal frame deterministically
            // instead of exposing a partial interleaved frame downstream.
            output.extend_from_slice(&[pending, 0.0]);
            emitted_values += 2;
        }
        self.record_emitted_values(emitted_values)?;
        Ok(())
    }

    pub(crate) fn latency_frames(&self) -> usize {
        self.latency_frames
    }

    pub(crate) fn latency_values(&self) -> usize {
        self.latency_values
    }

    fn record_emitted_values(&mut self, emitted_values: usize) -> Result<(), StretchError> {
        let emitted_frames = emitted_values / self.channels;
        if emitted_frames * self.channels != emitted_values {
            return Err(StretchError::InvalidState(
                "time-stretch emitted a partial interleaved frame",
            ));
        }
        self.emitted_frames =
            self.emitted_frames
                .checked_add(emitted_frames)
                .ok_or(StretchError::InvalidState(
                    "time-stretch output frame counter overflow",
                ))?;
        Ok(())
    }

    fn append_complete_output(
        &mut self,
        generated: &[f32],
        output: &mut Vec<f32>,
    ) -> Result<usize, StretchError> {
        if self.channels == 1 {
            output.extend_from_slice(generated);
            return Ok(generated.len());
        }

        let before = output.len();
        let mut start = 0;
        if let Some(pending) = self.pending_value.take() {
            if generated.is_empty() {
                self.pending_value = Some(pending);
                return Ok(0);
            }
            output.extend_from_slice(&[pending, generated[0]]);
            start = 1;
        }
        let remaining = generated.len() - start;
        let end = generated.len() - remaining % self.channels;
        if end < generated.len() {
            let last = generated[end];
            self.pending_value = Some(last);
        }
        output.extend_from_slice(&generated[start..end]);
        Ok(output.len() - before)
    }
}

fn interleaved_values(frames: usize, channels: usize) -> Option<usize> {
    frames.checked_mul(channels)
}

fn audible_output_frames(emitted_frames: usize, latency_frames: usize) -> usize {
    emitted_frames.saturating_sub(latency_frames)
}

fn audible_output_elapsed(
    emitted_frames: usize,
    latency_frames: usize,
    sample_rate: u32,
) -> std::time::Duration {
    std::time::Duration::from_secs_f64(
        audible_output_frames(emitted_frames, latency_frames) as f64 / f64::from(sample_rate),
    )
}

fn validate_interleaved_input(input: &[f32], channels: usize) -> Result<(), StretchError> {
    if channels == 0 || !input.len().is_multiple_of(channels) {
        return Err(StretchError::InvalidFormat(format!(
            "interleaved input has {} values, not a whole number of {channels}-channel frames",
            input.len()
        )));
    }
    Ok(())
}

/// Returns the number of leading values to discard while consuming only whole
/// interleaved frames.  This is shared by runtime chunk writes and preview
/// rendering so latency can never split a stereo frame.
pub(crate) fn discard_interleaved_frames(
    samples: &[f32],
    discard_frames: &mut usize,
    channels: usize,
) -> Result<usize, StretchError> {
    validate_interleaved_input(samples, channels)?;
    let skip_frames = (*discard_frames).min(samples.len() / channels);
    *discard_frames -= skip_frames;
    interleaved_values(skip_frames, channels).ok_or_else(|| {
        StretchError::InvalidFormat("latency discard exceeds interleaved PCM limits".into())
    })
}

fn ratio_is_upstream_unity(speed: f32) -> bool {
    let speed = f64::from(speed);
    speed.is_finite() && speed > 0.0 && (1.0 / speed - 1.0).abs() < UPSTREAM_RATIO_SNAP_THRESHOLD
}

fn envelope_is_global_identity(envelope: TempoEnvelope) -> bool {
    // A canonical envelope has no private phase-follow segments.  Requiring
    // this equality is deliberately stricter than timestretch's predicate:
    // a hidden future phase segment must not turn a later 1.0 change into an
    // incorrectly latency-free stream.
    let canonical = TempoEnvelope::new(
        envelope.initial_speed,
        envelope.mix_end_speed,
        envelope.hold,
        envelope.ramp,
    );
    envelope == canonical
        && ratio_is_upstream_unity(envelope.speed_at(Duration::ZERO))
        && ratio_is_upstream_unity(envelope.speed_at(envelope.hold))
        && ratio_is_upstream_unity(envelope.speed_at(envelope.hold.saturating_add(envelope.ramp)))
}

pub(crate) fn effective_latency_frames(
    envelope: TempoEnvelope,
    processor_latency_frames: usize,
) -> usize {
    if envelope_is_global_identity(envelope) {
        0
    } else {
        processor_latency_frames
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use songbird::input::{
        AudioStream, Parsed,
        codecs::{get_codec_registry, get_probe},
    };
    use symphonia::core::{
        audio::AudioBufferRef,
        codecs::{CodecDescriptor, CodecParameters, Decoder, DecoderOptions, FinalizeResult},
        errors::Result as SymphoniaResult,
        formats::Packet,
        io::MediaSource,
    };

    use super::*;

    #[test]
    fn tempo_timeline_starts_after_dsp_latency_is_discarded() {
        assert_eq!(audible_output_frames(512, 1_024), 0);
        assert_eq!(audible_output_frames(1_024, 1_024), 0);
        assert_eq!(audible_output_frames(1_280, 1_024), 256);
    }

    #[test]
    fn latency_frames_convert_to_complete_interleaved_frames() {
        assert_eq!(interleaved_values(1_024, 1), Some(1_024));
        assert_eq!(interleaved_values(1_024, 2), Some(2_048));
        assert_eq!(interleaved_values(usize::MAX, 2), None);

        let mut stereo = vec![0.0; 2_048];
        stereo.extend_from_slice(&[0.25, -0.75, 0.5, -0.5]);
        let discarded = interleaved_values(1_024, 2).unwrap();
        assert_eq!(&stereo[discarded..], &[0.25, -0.75, 0.5, -0.5]);
    }

    #[test]
    fn latency_discard_keeps_transients_on_whole_frames_for_all_runtime_layouts() {
        for (sample_rate, channels) in [(44_100, 1), (44_100, 2), (48_000, 1), (48_000, 2)] {
            let latency_frames = 1_024;
            let latency_values = interleaved_values(latency_frames, channels).unwrap();
            let transient = if channels == 1 {
                vec![0.75]
            } else {
                vec![0.75, -0.25]
            };
            let mut output = vec![0.0; latency_values];
            output.extend_from_slice(&transient);

            // This is the exact boundary used by both the streaming and
            // preview paths: latency is in frames, output is interleaved.
            let audible = &output[latency_values..];
            assert_eq!(audible, transient, "{sample_rate}Hz/{channels}ch");
            assert_eq!(audible.len() % channels, 0, "{sample_rate}Hz/{channels}ch");
        }
    }

    #[test]
    fn envelope_clock_counts_only_audible_emitted_frames() {
        for sample_rate in [44_100, 48_000] {
            let latency = 1_024;
            assert_eq!(
                audible_output_elapsed(latency, latency, sample_rate),
                Duration::ZERO
            );
            assert_eq!(
                audible_output_elapsed(latency + sample_rate as usize, latency, sample_rate),
                Duration::from_secs(1)
            );
        }
    }

    #[test]
    fn unity_stretch_removes_the_full_frame_latency_before_the_kick() {
        for (sample_rate, channels) in [(44_100, 1), (44_100, 2), (48_000, 1), (48_000, 2)] {
            let envelope = TempoEnvelope::new(1.0, 1.0, Duration::from_secs(20), Duration::ZERO);
            let mut processor =
                TempoStretchProcessor::new(120.0, 120.0, sample_rate, channels, envelope).unwrap();
            let kick_start = sample_rate as usize / 2;
            let input = kick_track(sample_rate, channels, kick_start);
            let mut output = Vec::with_capacity(input.len() * 2);
            for chunk in input.chunks(channels * 1_024) {
                processor.process_into(chunk, &mut output).unwrap();
            }
            processor.flush_into(&mut output).unwrap();

            let latency_values = processor.latency_values();
            let audible = &output[latency_values.min(output.len())..];
            let first_kick = first_frame_above(audible, channels, 0.1)
                .expect("the stretched kick should remain audible");
            let expected = kick_start.saturating_sub(processor.latency_frames);
            assert!(
                first_kick.abs_diff(expected) <= 256,
                "{sample_rate}Hz/{channels}ch: kick={first_kick}, expected={expected}"
            );
            if channels == 2 {
                assert_stereo_kick_sides(audible, first_kick);
            }
        }
    }

    #[test]
    fn global_identity_bypasses_latency_and_preserves_interleaved_pcm() {
        for (sample_rate, channels) in [(44_100, 1), (44_100, 2), (48_000, 1), (48_000, 2)] {
            let envelope = TempoEnvelope::new(1.0, 1.0, Duration::from_secs(20), Duration::ZERO);
            let frames = 2_049;
            let mut input = Vec::with_capacity(frames * channels);
            for frame in 0..frames {
                if frame == 0 {
                    input.extend(std::iter::repeat_n(0.75, channels));
                    if channels == 2 {
                        input[1] = -0.25;
                    }
                } else {
                    for channel in 0..channels {
                        input.push((frame as f32 + channel as f32 * 0.25) / 10_000.0);
                    }
                }
            }
            let mut processor =
                TempoStretchProcessor::new(120.0, 120.0, sample_rate, channels, envelope).unwrap();
            assert_eq!(processor.latency_frames(), 0);
            let mut output = Vec::new();
            for chunk in input.chunks(channels * 7) {
                processor.process_into(chunk, &mut output).unwrap();
            }
            processor.flush_into(&mut output).unwrap();
            assert_eq!(output, input, "{sample_rate}Hz/{channels}ch");
            assert_eq!(output.len() / channels, frames);
            if channels == 2 {
                assert_eq!(&output[..2], &[0.75, -0.25]);
            } else {
                assert_eq!(output[0], 0.75);
            }
        }
    }

    #[test]
    fn latency_discard_consumes_short_first_chunks_without_splitting_frames() {
        let mut remaining = 3;
        let first = [0.0, -0.0];
        let second = [0.0, -0.0, 0.0, -0.0];
        assert_eq!(
            discard_interleaved_frames(&first, &mut remaining, 2).unwrap(),
            2
        );
        assert_eq!(remaining, 2);
        assert_eq!(
            discard_interleaved_frames(&second, &mut remaining, 2).unwrap(),
            4
        );
        assert_eq!(remaining, 0);
    }

    #[test]
    fn invalid_formats_and_partial_input_return_typed_errors() {
        let envelope = TempoEnvelope::new(1.0, 1.0, Duration::ZERO, Duration::ZERO);
        for (sample_rate, channels) in [(0, 1), (48_000, 0), (48_000, 3)] {
            assert!(matches!(
                TempoStretchProcessor::new(120.0, 120.0, sample_rate, channels, envelope),
                Err(StretchError::InvalidFormat(_))
            ));
        }
        let mut processor = TempoStretchProcessor::new(120.0, 120.0, 48_000, 2, envelope).unwrap();
        let mut output = Vec::new();
        assert!(matches!(
            processor.process_into(&[1.0], &mut output),
            Err(StretchError::InvalidFormat(_))
        ));
        processor.process_into(&[], &mut output).unwrap();
        assert!(output.is_empty());
    }

    #[test]
    fn effective_latency_stays_when_envelope_can_change_later() {
        let near_unity = TempoEnvelope::new(
            1.0 + 0.5 * UPSTREAM_RATIO_SNAP_THRESHOLD as f32,
            1.0 + 0.5 * UPSTREAM_RATIO_SNAP_THRESHOLD as f32,
            Duration::from_secs(1),
            Duration::ZERO,
        );
        let identity = TempoStretchProcessor::new(120.0, 120.0, 48_000, 1, near_unity).unwrap();
        assert_eq!(identity.latency_frames(), 0);

        let changes_later = TempoEnvelope::new(1.0, 0.96, Duration::from_secs(1), Duration::ZERO);
        let stretched = TempoStretchProcessor::new(120.0, 120.0, 48_000, 1, changes_later).unwrap();
        assert_eq!(stretched.latency_frames(), 6_144);
    }

    #[test]
    fn stretches_tempo_while_preserving_tone_pitch() {
        const SAMPLE_RATE: u32 = 48_000;
        let envelope = TempoEnvelope::new(
            120.0 / 124.0,
            120.0 / 124.0,
            Duration::from_secs(20),
            Duration::ZERO,
        );
        let mut processor = TempoStretchProcessor::new(124.0, 120.0, SAMPLE_RATE, 1, envelope)
            .expect("valid tempo configuration");
        let latency = processor.latency_values();
        let input = sine(440.0, SAMPLE_RATE, 4.0);
        let mut output = Vec::with_capacity(input.len() * 2);
        for chunk in input.chunks(1_024) {
            processor.process_into(chunk, &mut output).unwrap();
        }
        processor.flush_into(&mut output).unwrap();

        assert!(output.len() > input.len());
        let from = latency.min(output.len() / 4);
        let to = (from + SAMPLE_RATE as usize * 2).min(output.len());
        let frequency = estimate_frequency(&output[from..to], SAMPLE_RATE);
        assert!((frequency - 440.0).abs() < 3.0, "frequency={frequency}");
    }

    #[test]
    fn follows_envelope_back_to_unity() {
        const SAMPLE_RATE: u32 = 48_000;
        let envelope = TempoEnvelope::new(
            0.96,
            0.96,
            Duration::from_millis(500),
            Duration::from_millis(500),
        );
        let mut processor = TempoStretchProcessor::new(125.0, 120.0, SAMPLE_RATE, 1, envelope)
            .expect("valid tempo configuration");
        let input = sine(220.0, SAMPLE_RATE, 3.0);
        let mut output = Vec::with_capacity(input.len() * 2);
        for chunk in input.chunks(960) {
            processor.process_into(chunk, &mut output).unwrap();
        }
        processor.flush_into(&mut output).unwrap();
        assert!(output.iter().all(|sample| sample.is_finite()));
        assert!(output.len() > input.len());
    }

    #[test]
    fn tempo_ramp_produces_less_extension_than_a_constant_slowdown() {
        const SAMPLE_RATE: u32 = 48_000;
        let input = sine(220.0, SAMPLE_RATE, 8.0);
        let process = |envelope| {
            let mut processor =
                TempoStretchProcessor::new(120.0, 108.0, SAMPLE_RATE, 1, envelope).unwrap();
            let mut output = Vec::with_capacity(input.len() * 2);
            for chunk in input.chunks(960) {
                processor.process_into(chunk, &mut output).unwrap();
            }
            processor.flush_into(&mut output).unwrap();
            output
        };
        let constant = process(TempoEnvelope::new(
            0.9,
            0.9,
            Duration::from_secs(20),
            Duration::ZERO,
        ));
        let ramped = process(TempoEnvelope::new(
            0.9,
            0.9,
            Duration::from_millis(250),
            Duration::from_millis(750),
        ));

        assert!(ramped.len() > input.len());
        assert!(
            ramped.len() + SAMPLE_RATE as usize / 4 < constant.len(),
            "ramped={}, constant={}",
            ramped.len(),
            constant.len()
        );
    }

    #[test]
    fn stretches_stereo_without_collapsing_channels_or_pitch() {
        const SAMPLE_RATE: u32 = 48_000;
        let envelope = TempoEnvelope::new(0.96, 0.96, Duration::from_secs(20), Duration::ZERO);
        let mut processor = TempoStretchProcessor::new(125.0, 120.0, SAMPLE_RATE, 2, envelope)
            .expect("valid stereo tempo configuration");
        let latency = processor.latency_values();
        let left = sine(330.0, SAMPLE_RATE, 4.0);
        let right = sine(660.0, SAMPLE_RATE, 4.0);
        let mut input = Vec::with_capacity(left.len() * 2);
        for (left, right) in left.into_iter().zip(right) {
            input.extend_from_slice(&[left, right]);
        }
        let mut output = Vec::with_capacity(input.len() * 2);
        for chunk in input.chunks(2_048) {
            processor.process_into(chunk, &mut output).unwrap();
        }
        processor.flush_into(&mut output).unwrap();

        assert!(output.len() > input.len());
        let from = latency.min(output.len() / 4);
        let from = from + from % 2;
        let to = (from + SAMPLE_RATE as usize * 2 * 2).min(output.len());
        let mut output_left = Vec::with_capacity((to - from) / 2);
        let mut output_right = Vec::with_capacity((to - from) / 2);
        for frame in output[from..to].chunks_exact(2) {
            output_left.push(frame[0]);
            output_right.push(frame[1]);
        }
        let left_frequency = spectral_peak_frequency(&output_left, SAMPLE_RATE, 300, 360);
        let right_frequency = spectral_peak_frequency(&output_right, SAMPLE_RATE, 620, 700);
        assert!(
            (left_frequency - 330.0).abs() < 3.0,
            "left_frequency={left_frequency}"
        );
        assert!(
            (right_frequency - 660.0).abs() < 3.0,
            "right_frequency={right_frequency}"
        );
    }

    #[test]
    fn dropping_pcm_reader_cancels_stretch_worker() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reader, _writer) = tokio::io::duplex(64);
        let reader = CancelOnDropReader {
            inner: reader,
            cancelled: cancelled.clone(),
        };

        assert!(!cancelled.load(Ordering::Relaxed));
        drop(reader);
        assert!(cancelled.load(Ordering::Relaxed));
    }

    #[test]
    fn missing_channel_metadata_defaults_to_stereo() {
        assert_eq!(output_channel_count(None), 2);
        assert_eq!(output_channel_count(Some(1)), 1);
        assert_eq!(output_channel_count(Some(2)), 2);
        assert_eq!(output_channel_count(Some(6)), 2);
    }

    #[test]
    fn normalizes_mono_frames_to_stereo() {
        let mut output = Vec::new();
        let normalized = normalize_channels(&[0.25, -0.5], 1, 2, &mut output).unwrap();
        assert_eq!(normalized, [0.25, 0.25, -0.5, -0.5]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn songbird_adapter_trims_and_streams_stretched_pcm() {
        const SAMPLE_RATE: u32 = 48_000;
        let input = Input::from(sine_wav(440.0, SAMPLE_RATE, 5.0));
        let playable = input
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .unwrap();
        let envelope = TempoEnvelope::new(
            120.0 / 124.0,
            120.0 / 124.0,
            Duration::from_secs(20),
            Duration::ZERO,
        );
        let (stretched, timeline) =
            build_stretched_input(playable, Duration::from_secs(1), envelope).unwrap();
        assert_eq!(timeline.source_start, Duration::from_secs(1));
        let playable = stretched
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .unwrap();
        let Input::Live(LiveInput::Parsed(mut parsed), _) = playable else {
            panic!("raw adapter should parse");
        };
        let mut samples = Vec::new();
        while samples.len() < SAMPLE_RATE as usize * 2 {
            let packet = parsed.format.next_packet().unwrap();
            let decoded = parsed.decoder.decode(&packet).unwrap();
            let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
            buffer.copy_interleaved_ref(decoded);
            samples.extend_from_slice(buffer.samples());
        }
        let frequency = estimate_frequency(&samples, SAMPLE_RATE);
        assert!((frequency - 440.0).abs() < 3.0, "frequency={frequency}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trims_unseekable_input_before_native_playback() {
        const SAMPLE_RATE: u32 = 48_000;
        let playable = unseekable_playable(two_tone_wav(SAMPLE_RATE)).await;
        let Input::Live(LiveInput::Parsed(ref parsed), _) = playable else {
            panic!("WAV should parse");
        };
        assert!(!parsed.supports_backseek);

        let trimmed = build_trimmed_input(playable, Duration::from_secs(1)).unwrap();
        let samples = decode_samples(trimmed, SAMPLE_RATE as usize).await;
        let frequency = estimate_frequency(&samples, SAMPLE_RATE);
        assert!((frequency - 440.0).abs() < 3.0, "frequency={frequency}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trims_input_when_decoder_channel_metadata_is_missing() {
        const SAMPLE_RATE: u32 = 48_000;
        let playable = Input::from(two_tone_wav(SAMPLE_RATE))
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .unwrap();
        let playable = without_channel_metadata(playable);

        let trimmed = build_trimmed_input(playable, Duration::from_secs(1)).unwrap();
        let samples = decode_samples(trimmed, SAMPLE_RATE as usize * 2).await;
        let left = samples
            .chunks_exact(2)
            .map(|frame| frame[0])
            .collect::<Vec<_>>();
        let frequency = estimate_frequency(&left, SAMPLE_RATE);
        assert!((frequency - 440.0).abs() < 3.0, "frequency={frequency}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trims_unseekable_input_before_tempo_stretch() {
        const SAMPLE_RATE: u32 = 48_000;
        let playable = unseekable_playable(two_tone_wav(SAMPLE_RATE)).await;
        let envelope = TempoEnvelope::new(1.0, 1.0, Duration::from_secs(20), Duration::ZERO);
        let (trimmed, timeline) =
            build_stretched_input(playable, Duration::from_secs(1), envelope).unwrap();
        assert_eq!(timeline.source_start, Duration::from_secs(1));
        let samples = decode_samples(trimmed, SAMPLE_RATE as usize).await;
        let frequency = estimate_frequency(&samples, SAMPLE_RATE);
        assert!((frequency - 440.0).abs() < 3.0, "frequency={frequency}");
    }

    async fn unseekable_playable(bytes: Vec<u8>) -> Input {
        let (reader, mut writer) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            writer.write_all(&bytes).await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let source = AsyncReadOnlySource::new(reader);
        let adapter = AsyncAdapterStream::new(Box::new(source), 64 * 1024);
        let input: Box<dyn MediaSource> = Box::new(adapter);
        Input::Live(LiveInput::Raw(AudioStream { input }), None)
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .unwrap()
    }

    async fn decode_samples(input: Input, minimum: usize) -> Vec<f32> {
        let playable = input
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .unwrap();
        let Input::Live(LiveInput::Parsed(mut parsed), _) = playable else {
            panic!("raw adapter should parse");
        };
        let mut samples = Vec::new();
        while samples.len() < minimum {
            let packet = parsed.format.next_packet().unwrap();
            let decoded = parsed.decoder.decode(&packet).unwrap();
            let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
            buffer.copy_interleaved_ref(decoded);
            samples.extend_from_slice(buffer.samples());
        }
        samples
    }

    fn without_channel_metadata(input: Input) -> Input {
        let Input::Live(LiveInput::Parsed(parsed), composer) = input else {
            panic!("input should be parsed");
        };
        let Parsed {
            format,
            decoder,
            track_id,
            meta,
            supports_backseek,
        } = parsed;
        let decoder = Box::new(MissingChannelMetadataDecoder::new(decoder));
        Input::Live(
            LiveInput::Parsed(Parsed {
                format,
                decoder,
                track_id,
                meta,
                supports_backseek,
            }),
            composer,
        )
    }

    struct MissingChannelMetadataDecoder {
        inner: Box<dyn Decoder>,
        params: CodecParameters,
    }

    impl MissingChannelMetadataDecoder {
        fn new(inner: Box<dyn Decoder>) -> Self {
            let mut params = inner.codec_params().clone();
            params.channels = None;
            Self { inner, params }
        }
    }

    impl Decoder for MissingChannelMetadataDecoder {
        fn try_new(_params: &CodecParameters, _options: &DecoderOptions) -> SymphoniaResult<Self> {
            unreachable!("test wrapper is created around an existing decoder")
        }

        fn supported_codecs() -> &'static [CodecDescriptor] {
            &[]
        }

        fn reset(&mut self) {
            self.inner.reset();
        }

        fn codec_params(&self) -> &CodecParameters {
            &self.params
        }

        fn decode(&mut self, packet: &Packet) -> SymphoniaResult<AudioBufferRef<'_>> {
            self.inner.decode(packet)
        }

        fn finalize(&mut self) -> FinalizeResult {
            self.inner.finalize()
        }

        fn last_decoded(&self) -> AudioBufferRef<'_> {
            self.inner.last_decoded()
        }
    }

    fn sine(frequency: f32, sample_rate: u32, seconds: f32) -> Vec<f32> {
        (0..(sample_rate as f32 * seconds) as usize)
            .map(|index| {
                (std::f32::consts::TAU * frequency * index as f32 / sample_rate as f32).sin() * 0.5
            })
            .collect()
    }

    fn kick_track(sample_rate: u32, channels: usize, kick_start: usize) -> Vec<f32> {
        let frames = sample_rate as usize * 2;
        let kick_frames = sample_rate as usize / 40;
        let mut output = vec![0.0; frames * channels];
        for frame in 0..kick_frames {
            let amplitude = 1.0 - frame as f32 / kick_frames as f32;
            let sample = (std::f32::consts::TAU * 65.0 * frame as f32 / sample_rate as f32).sin()
                * amplitude;
            let index = (kick_start + frame) * channels;
            output[index] = sample;
            if channels == 2 {
                output[index + 1] = -sample * 0.5;
            }
        }
        output
    }

    fn first_frame_above(samples: &[f32], channels: usize, threshold: f32) -> Option<usize> {
        samples
            .chunks_exact(channels)
            .position(|frame| frame.iter().any(|sample| sample.abs() > threshold))
    }

    fn assert_stereo_kick_sides(samples: &[f32], first_kick: usize) {
        let window = &samples[first_kick * 2..]
            .chunks_exact(2)
            .take(512)
            .collect::<Vec<_>>();
        let left_energy = window.iter().map(|frame| frame[0] * frame[0]).sum::<f32>();
        let right_energy = window.iter().map(|frame| frame[1] * frame[1]).sum::<f32>();
        let cross_energy = window.iter().map(|frame| frame[0] * frame[1]).sum::<f32>();
        assert!(left_energy > 0.1, "left transient was not preserved");
        assert!(right_energy > 0.01, "right transient was not preserved");
        assert!(
            cross_energy < 0.0,
            "left/right transient polarity was not preserved"
        );
        let ratio = (right_energy / left_energy).sqrt();
        assert!((0.3..0.7).contains(&ratio), "right/left kick ratio={ratio}");
    }

    fn estimate_frequency(samples: &[f32], sample_rate: u32) -> f32 {
        let crossings = samples
            .windows(2)
            .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
            .count();
        crossings as f32 * sample_rate as f32 / samples.len() as f32
    }

    fn spectral_peak_frequency(
        samples: &[f32],
        sample_rate: u32,
        minimum: u32,
        maximum: u32,
    ) -> f32 {
        let samples = &samples[..samples.len().min(sample_rate as usize)];
        (minimum..=maximum)
            .map(|frequency| {
                let omega = std::f64::consts::TAU * frequency as f64 / sample_rate as f64;
                let (real, imaginary) = samples.iter().enumerate().fold(
                    (0.0_f64, 0.0_f64),
                    |(real, imaginary), (index, sample)| {
                        let phase = omega * index as f64;
                        (
                            real + f64::from(*sample) * phase.cos(),
                            imaginary - f64::from(*sample) * phase.sin(),
                        )
                    },
                );
                (real * real + imaginary * imaginary, frequency as f32)
            })
            .max_by(|left, right| left.0.total_cmp(&right.0))
            .map(|(_, frequency)| frequency)
            .unwrap_or_default()
    }

    fn sine_wav(frequency: f32, sample_rate: u32, seconds: f32) -> Vec<u8> {
        let samples = sine(frequency, sample_rate, seconds);
        samples_wav(&samples, sample_rate)
    }

    fn two_tone_wav(sample_rate: u32) -> Vec<u8> {
        let mut samples = sine(220.0, sample_rate, 1.0);
        samples.extend(sine(440.0, sample_rate, 2.0));
        samples_wav(&samples, sample_rate)
    }

    fn samples_wav(samples: &[f32], sample_rate: u32) -> Vec<u8> {
        let data_len = samples.len() * size_of::<i16>();
        let mut wav = Vec::with_capacity(44 + data_len);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * size_of::<i16>() as u32).to_le_bytes());
        wav.extend_from_slice(&(size_of::<i16>() as u16).to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data_len as u32).to_le_bytes());
        for sample in samples {
            wav.extend_from_slice(&((sample * i16::MAX as f32) as i16).to_le_bytes());
        }
        wav
    }
}
