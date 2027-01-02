use std::{
    io::{ErrorKind, Read, Seek, SeekFrom},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use songbird::input::{AudioStream, AudioStreamError, Compose, Input, core::io::MediaSource};
use tokio_util::sync::CancellationToken;
use wotoha_contracts::TrackEndSourceOutcome;

const UNKNOWN_LENGTH: u64 = u64::MAX;

#[derive(Clone, Debug)]
pub(crate) struct SourceObservation {
    shared: Arc<ObservationState>,
}

#[derive(Debug)]
struct ObservationState {
    position: AtomicU64,
    furthest: AtomicU64,
    byte_len: AtomicU64,
    observed: AtomicBool,
    cancellation_filter_active: AtomicBool,
    last_error_present: AtomicBool,
    last_error: Mutex<Option<ErrorKind>>,
}

impl Default for SourceObservation {
    fn default() -> Self {
        Self {
            shared: Arc::new(ObservationState {
                position: AtomicU64::new(0),
                furthest: AtomicU64::new(0),
                byte_len: AtomicU64::new(UNKNOWN_LENGTH),
                observed: AtomicBool::new(false),
                cancellation_filter_active: AtomicBool::new(false),
                last_error_present: AtomicBool::new(false),
                last_error: Mutex::new(None),
            }),
        }
    }
}

impl SourceObservation {
    pub(crate) fn finish_startup_cancellation_filter(&self) {
        self.shared
            .cancellation_filter_active
            .store(false, Ordering::Release);
    }

    pub(crate) fn outcome(&self) -> TrackEndSourceOutcome {
        if let Some(kind) = *self
            .shared
            .last_error
            .lock()
            .expect("source observation error mutex poisoned")
        {
            return TrackEndSourceOutcome::Failed(kind);
        }
        let byte_len = self.shared.byte_len.load(Ordering::Acquire);
        if byte_len != UNKNOWN_LENGTH && self.shared.furthest.load(Ordering::Acquire) < byte_len {
            return TrackEndSourceOutcome::Incomplete;
        }
        if self.shared.observed.load(Ordering::Acquire) {
            TrackEndSourceOutcome::Complete
        } else {
            TrackEndSourceOutcome::Unknown
        }
    }

    #[cfg(test)]
    fn position_and_furthest(&self) -> (u64, u64) {
        (
            self.shared.position.load(Ordering::Acquire),
            self.shared.furthest.load(Ordering::Acquire),
        )
    }
}

pub(crate) fn observe_live_input(
    input: Input,
    cancellation: Option<CancellationToken>,
    known_byte_len: Option<u64>,
) -> (Input, SourceObservation) {
    let observation = SourceObservation::default();
    if let Some(byte_len) = known_byte_len {
        observation
            .shared
            .byte_len
            .store(byte_len, Ordering::Release);
    }
    observation
        .shared
        .cancellation_filter_active
        .store(cancellation.is_some(), Ordering::Release);
    let Input::Lazy(inner) = input else {
        return (input, observation);
    };
    (
        Input::Lazy(Box::new(ObservedCompose {
            inner,
            observation: observation.clone(),
            cancellation,
        })),
        observation,
    )
}

struct ObservedCompose {
    inner: Box<dyn Compose>,
    observation: SourceObservation,
    cancellation: Option<CancellationToken>,
}

impl ObservedCompose {
    fn wrap(&self, stream: AudioStream<Box<dyn MediaSource>>) -> AudioStream<Box<dyn MediaSource>> {
        AudioStream {
            input: Box::new(ObservedMediaSource {
                inner: stream.input,
                observation: self.observation.clone(),
                cancellation: self.cancellation.clone(),
            }),
        }
    }
}

#[async_trait]
impl Compose for ObservedCompose {
    fn create(&mut self) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        self.inner.create().map(|stream| self.wrap(stream))
    }

    async fn create_async(
        &mut self,
    ) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        self.inner
            .create_async()
            .await
            .map(|stream| self.wrap(stream))
    }

    fn should_create_async(&self) -> bool {
        self.inner.should_create_async()
    }

    async fn aux_metadata(&mut self) -> Result<songbird::input::AuxMetadata, AudioStreamError> {
        self.inner.aux_metadata().await
    }
}

struct ObservedMediaSource {
    inner: Box<dyn MediaSource>,
    observation: SourceObservation,
    cancellation: Option<CancellationToken>,
}

impl ObservedMediaSource {
    fn mark_position(&self, position: u64) {
        self.observation
            .shared
            .position
            .store(position, Ordering::Release);
        self.observation
            .shared
            .furthest
            .fetch_max(position, Ordering::AcqRel);
        self.observation
            .shared
            .observed
            .store(true, Ordering::Release);
    }
}

impl Read for ObservedMediaSource {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self.inner.read(buffer) {
            Ok(read) => {
                if read > 0
                    && self
                        .observation
                        .shared
                        .last_error_present
                        .swap(false, Ordering::AcqRel)
                {
                    *self
                        .observation
                        .shared
                        .last_error
                        .lock()
                        .expect("source observation error mutex poisoned") = None;
                }
                let current = self.observation.shared.position.load(Ordering::Acquire);
                self.mark_position(current.saturating_add(read as u64));
                Ok(read)
            }
            Err(error) => {
                if error.kind() != ErrorKind::Interrupted
                    && !(self
                        .observation
                        .shared
                        .cancellation_filter_active
                        .load(Ordering::Acquire)
                        && self
                            .cancellation
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled))
                {
                    *self
                        .observation
                        .shared
                        .last_error
                        .lock()
                        .expect("source observation error mutex poisoned") = Some(error.kind());
                    self.observation
                        .shared
                        .last_error_present
                        .store(true, Ordering::Release);
                }
                Err(error)
            }
        }
    }
}

impl Seek for ObservedMediaSource {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        let position = self.inner.seek(position)?;
        self.mark_position(position);
        Ok(position)
    }
}

impl MediaSource for ObservedMediaSource {
    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        let byte_len = self.inner.byte_len();
        if let Some(byte_len) = byte_len {
            self.observation
                .shared
                .byte_len
                .store(byte_len, Ordering::Release);
        }
        byte_len
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        io::{Cursor, Error, ErrorKind, Read, Seek, SeekFrom},
        pin::Pin,
        sync::mpsc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll},
        thread,
        time::Duration,
    };

    use super::{ObservedMediaSource, SourceObservation, observe_live_input};
    use async_trait::async_trait;
    use songbird::input::{
        AsyncAdapterStream, AsyncMediaSource, AudioStream, AudioStreamError, Compose, Input,
        core::io::MediaSource,
    };
    use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
    use tokio_util::sync::CancellationToken;
    use wotoha_contracts::TrackEndSourceOutcome;

    fn run_bounded_current_thread(future: impl Future<Output = ()> + Send + 'static) {
        let (completion, result) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread test runtime should build");
            let finished = runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(10), future)
                    .await
                    .is_ok()
            });
            let _ = completion.send(finished);
        });
        match result.recv_timeout(Duration::from_secs(11)) {
            Ok(true) => {}
            Ok(false) => panic!("async adapter composition exceeded ten seconds"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("async adapter composition blocked the current-thread runtime")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("async adapter composition task panicked")
            }
        }
    }

    struct ErrorOnceSource {
        bytes: Cursor<Vec<u8>>,
        fail_once: bool,
    }

    impl std::io::Read for ErrorOnceSource {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.fail_once {
                self.fail_once = false;
                return Err(Error::new(ErrorKind::BrokenPipe, "temporary failure"));
            }
            self.bytes.read(buffer)
        }
    }

    impl std::io::Seek for ErrorOnceSource {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.bytes.seek(position)
        }
    }

    impl MediaSource for ErrorOnceSource {
        fn is_seekable(&self) -> bool {
            true
        }

        fn byte_len(&self) -> Option<u64> {
            Some(self.bytes.get_ref().len() as u64)
        }
    }

    fn source(bytes: &[u8]) -> (ObservedMediaSource, SourceObservation) {
        let observation = SourceObservation::default();
        observation
            .shared
            .byte_len
            .store(bytes.len() as u64, Ordering::Release);
        let source = ObservedMediaSource {
            inner: Box::new(Cursor::new(bytes.to_vec())),
            observation: observation.clone(),
            cancellation: None,
        };
        (source, observation)
    }

    #[test]
    fn clean_end_is_complete() {
        let (mut source, observation) = source(b"complete");
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes).unwrap();
        assert_eq!(observation.outcome(), TrackEndSourceOutcome::Complete);
    }

    #[test]
    fn demuxer_byte_len_query_is_recorded() {
        let observation = SourceObservation::default();
        let source = ObservedMediaSource {
            inner: Box::new(Cursor::new(b"file".to_vec())),
            observation: observation.clone(),
            cancellation: None,
        };
        assert_eq!(observation.outcome(), TrackEndSourceOutcome::Unknown);
        assert_eq!(source.byte_len(), Some(4));
        assert_eq!(observation.outcome(), TrackEndSourceOutcome::Incomplete);
    }

    #[test]
    fn terminal_read_error_is_recorded_by_kind() {
        let observation = SourceObservation::default();
        let mut source = ObservedMediaSource {
            inner: Box::new(ErrorOnceSource {
                bytes: Cursor::new(b"bytes".to_vec()),
                fail_once: true,
            }),
            observation: observation.clone(),
            cancellation: None,
        };
        let mut byte = [0; 1];
        assert_eq!(
            source.read(&mut byte).unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        assert_eq!(
            observation.outcome(),
            TrackEndSourceOutcome::Failed(ErrorKind::BrokenPipe)
        );
    }

    #[test]
    fn an_error_retried_by_the_source_is_not_terminal_to_the_demuxer() {
        let observation = SourceObservation::default();
        observation.shared.byte_len.store(5, Ordering::Release);
        let mut source = ObservedMediaSource {
            inner: Box::new(RetryingSource {
                bytes: Cursor::new(b"bytes".to_vec()),
                retry_once: true,
            }),
            observation: observation.clone(),
            cancellation: None,
        };
        let mut byte = [0; 1];
        assert_eq!(source.read(&mut byte).unwrap(), 1);
        assert_eq!(observation.outcome(), TrackEndSourceOutcome::Incomplete);
    }

    #[test]
    fn successful_read_after_a_tolerated_error_clears_the_error() {
        let observation = SourceObservation::default();
        let mut source = ObservedMediaSource {
            inner: Box::new(ErrorOnceSource {
                bytes: Cursor::new(b"usable bytes".to_vec()),
                fail_once: true,
            }),
            observation: observation.clone(),
            cancellation: None,
        };
        let mut byte = [0; 1];
        assert_eq!(
            source.read(&mut byte).unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        assert_eq!(
            observation.outcome(),
            TrackEndSourceOutcome::Failed(ErrorKind::BrokenPipe)
        );

        assert_eq!(source.read(&mut byte).unwrap(), 1);
        assert_eq!(observation.outcome(), TrackEndSourceOutcome::Complete);
    }

    struct RetryingSource {
        bytes: Cursor<Vec<u8>>,
        retry_once: bool,
    }

    impl std::io::Read for RetryingSource {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.retry_once {
                self.retry_once = false;
                let _adapter_error = Error::new(ErrorKind::BrokenPipe, "retried internally");
            }
            self.bytes.read(buffer)
        }
    }

    impl std::io::Seek for RetryingSource {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.bytes.seek(position)
        }
    }

    impl MediaSource for RetryingSource {
        fn is_seekable(&self) -> bool {
            true
        }

        fn byte_len(&self) -> Option<u64> {
            Some(self.bytes.get_ref().len() as u64)
        }
    }

    #[test]
    fn interrupted_and_cancelled_errors_are_ignored() {
        let observation = SourceObservation::default();
        observation
            .shared
            .cancellation_filter_active
            .store(true, Ordering::Release);
        let token = CancellationToken::new();
        let mut source = ObservedMediaSource {
            inner: Box::new(ErrorOnceSource {
                bytes: Cursor::new(Vec::new()),
                fail_once: true,
            }),
            observation: observation.clone(),
            cancellation: Some(token.clone()),
        };
        // Interrupted is always ignored, including when it represents cancellation.
        let mut interrupted = ObservedMediaSource {
            inner: Box::new(InterruptedSource),
            observation: observation.clone(),
            cancellation: Some(token.clone()),
        };
        token.cancel();
        let mut byte = [0; 1];
        let _ = source.read(&mut byte);
        let _ = interrupted.read(&mut byte);
        assert_eq!(observation.outcome(), TrackEndSourceOutcome::Unknown);

        observation.finish_startup_cancellation_filter();
        let mut later_error = ObservedMediaSource {
            inner: Box::new(ErrorOnceSource {
                bytes: Cursor::new(Vec::new()),
                fail_once: true,
            }),
            observation: observation.clone(),
            cancellation: Some(token),
        };
        assert_eq!(
            later_error.read(&mut byte).unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        assert_eq!(
            observation.outcome(),
            TrackEndSourceOutcome::Failed(ErrorKind::BrokenPipe)
        );
    }

    struct InterruptedSource;

    impl std::io::Read for InterruptedSource {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            Err(Error::new(ErrorKind::Interrupted, "cancelled"))
        }
    }

    impl std::io::Seek for InterruptedSource {
        fn seek(&mut self, _position: SeekFrom) -> std::io::Result<u64> {
            Ok(0)
        }
    }

    impl MediaSource for InterruptedSource {
        fn is_seekable(&self) -> bool {
            false
        }

        fn byte_len(&self) -> Option<u64> {
            None
        }
    }

    #[test]
    fn seeks_back_and_forward_track_current_and_furthest_positions() {
        let (mut source, observation) = source(b"0123456789");
        source.seek(SeekFrom::Start(8)).unwrap();
        source.seek(SeekFrom::Start(3)).unwrap();
        assert_eq!(observation.position_and_furthest(), (3, 8));
        assert_eq!(observation.outcome(), TrackEndSourceOutcome::Incomplete);
        source.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(observation.position_and_furthest(), (10, 10));
        assert_eq!(observation.outcome(), TrackEndSourceOutcome::Complete);
    }

    struct LocalAsyncSource {
        bytes: Vec<u8>,
        position: usize,
        byte_len_calls: Arc<AtomicUsize>,
    }

    impl AsyncRead for LocalAsyncSource {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let remaining = &self.bytes[self.position..];
            let count = remaining.len().min(buffer.remaining());
            if count > 0 {
                buffer.put_slice(&remaining[..count]);
                self.position += count;
            }
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncSeek for LocalAsyncSource {
        fn start_seek(self: Pin<&mut Self>, _position: SeekFrom) -> std::io::Result<()> {
            Err(Error::new(
                ErrorKind::Unsupported,
                "local source is not seekable",
            ))
        }

        fn poll_complete(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
        ) -> Poll<std::io::Result<u64>> {
            Poll::Ready(Err(Error::new(
                ErrorKind::Unsupported,
                "local source is not seekable",
            )))
        }
    }

    #[async_trait]
    impl AsyncMediaSource for LocalAsyncSource {
        fn is_seekable(&self) -> bool {
            false
        }

        async fn byte_len(&self) -> Option<u64> {
            self.byte_len_calls.fetch_add(1, Ordering::SeqCst);
            Some(self.bytes.len() as u64)
        }
    }

    struct LocalAsyncCompose {
        byte_len_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Compose for LocalAsyncCompose {
        fn create(&mut self) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
            Err(AudioStreamError::Unsupported)
        }

        async fn create_async(
            &mut self,
        ) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
            let source: Box<dyn AsyncMediaSource> = Box::new(LocalAsyncSource {
                bytes: b"local async source".to_vec(),
                position: 0,
                byte_len_calls: self.byte_len_calls.clone(),
            });
            Ok(AudioStream {
                input: Box::new(AsyncAdapterStream::new(source, 64)),
            })
        }

        fn should_create_async(&self) -> bool {
            true
        }

        async fn aux_metadata(&mut self) -> Result<songbird::input::AuxMetadata, AudioStreamError> {
            Ok(songbird::input::AuxMetadata::default())
        }
    }

    #[test]
    fn async_compose_does_not_block_to_query_adapter_byte_len() {
        run_bounded_current_thread(async {
            let byte_len_calls = Arc::new(AtomicUsize::new(0));
            let input: Input = Input::Lazy(Box::new(LocalAsyncCompose {
                byte_len_calls: byte_len_calls.clone(),
            }));
            let (Input::Lazy(mut compose), observation) = observe_live_input(input, None, Some(18))
            else {
                panic!("async source should remain lazy");
            };
            assert_eq!(observation.outcome(), TrackEndSourceOutcome::Incomplete);
            let _stream = compose
                .create_async()
                .await
                .expect("local async source should be created");

            assert_eq!(byte_len_calls.load(Ordering::SeqCst), 0);
        });
    }
}
