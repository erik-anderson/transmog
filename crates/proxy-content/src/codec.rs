use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use async_compression::tokio::{
    bufread::{
        BrotliDecoder as AsyncBrotliDecoder, DeflateDecoder as AsyncDeflateDecoder,
        GzipDecoder as AsyncGzipDecoder, ZlibDecoder as AsyncZlibDecoder,
        ZstdDecoder as AsyncZstdDecoder,
    },
    write::{
        BrotliEncoder as AsyncBrotliEncoder, GzipEncoder as AsyncGzipEncoder,
        ZlibEncoder as AsyncZlibEncoder, ZstdEncoder as AsyncZstdEncoder,
    },
};
use async_compression::zstd::DParameter;
use bytes::Bytes;
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use transmog_core::{BodyFrame, HeaderBlock};

use crate::{ContentBudget, ContentCoding, ContentLimitError, ContentLimits, ContentWorkLimits};

const MINIMUM_ZSTD_WINDOW_BYTES: usize = 1 << 10;

/// Compatibility policy for the historically ambiguous HTTP `deflate` coding.
///
/// RFC 9110 defines `deflate` as a zlib-wrapped stream. Some legacy senders
/// incorrectly emit a raw DEFLATE stream instead.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DeflateCompatibility {
    /// Accept only the standards-conformant zlib wrapper.
    #[default]
    StrictZlib,
    /// Accept zlib, or select raw DEFLATE when the first two bytes cannot be a
    /// valid zlib header.
    AllowRaw,
}

/// Optional decoder interoperability policy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContentDecoderOptions {
    deflate_compatibility: DeflateCompatibility,
}

impl ContentDecoderOptions {
    /// Creates strict decoder options.
    pub const fn new() -> Self {
        Self {
            deflate_compatibility: DeflateCompatibility::StrictZlib,
        }
    }

    /// Selects the HTTP `deflate` compatibility policy.
    #[must_use]
    pub const fn with_deflate_compatibility(mut self, compatibility: DeflateCompatibility) -> Self {
        self.deflate_compatibility = compatibility;
        self
    }

    /// Returns the configured HTTP `deflate` compatibility policy.
    pub const fn deflate_compatibility(self) -> DeflateCompatibility {
        self.deflate_compatibility
    }
}

/// A bounded incremental decoder for one HTTP content-coding layer.
///
/// Input and output use canonical [`BodyFrame`] values. Data frame boundaries
/// are not representation boundaries and may change during decoding. A
/// trailers frame is held until [`finish`](Self::finish) has validated the
/// compressed stream, then emitted after all decoded data.
#[derive(Debug)]
pub struct ContentDecoder {
    coding: ContentCoding,
    engine: DecoderEngine,
    budget: ContentBudget,
    pending: Vec<u8>,
    deflate_probe: Option<Vec<u8>>,
    stream_complete: bool,
    trailers: Option<HeaderBlock>,
    work: CodecWorkBudget,
    terminal: bool,
}

const DECODE_CHUNK_BYTES: usize = 64 * 1024;

enum Pump {
    Complete,
    NeedInput,
    Chunk,
}

/// Bounded output for one encoded input or the final validation step.
/// Read until [`None`] before supplying more input. Dropping this reader
/// early leaves the decoder terminal, including on cancellation.
pub struct DecodedChunks<'a> {
    decoder: &'a mut ContentDecoder,
    finishing: bool,
    state: DrainState,
    elapsed_before: Duration,
}

enum DrainState {
    Pump,
    Drained,
    Done,
    Failed,
}

impl DecodedChunks<'_> {
    /// Returns the next decoded bytes, or [`None`] after draining this step.
    /// Outputs remain provisional until successful end-of-stream validation.
    ///
    /// # Errors
    /// Reports malformed or incomplete content, work and expansion limits,
    /// and allocation failures. Errors leave the decoder terminal.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, ContentCodecError> {
        match self.state {
            DrainState::Done => return Ok(None),
            DrainState::Failed => {
                return Err(ContentCodecError::AlreadyFinished {
                    coding: self.decoder.coding,
                });
            }
            DrainState::Drained => {}
            DrainState::Pump => {
                // Cancellation cannot turn a partially drained input into EOF.
                self.state = DrainState::Failed;
                let more = self.decoder.pump(self.finishing, true).await?;
                let work = &self.decoder.work;
                if work.elapsed.saturating_sub(self.elapsed_before)
                    > work.limits.max_operation_duration()
                {
                    return Err(ContentCodecError::Timeout {
                        coding: self.decoder.coding,
                    });
                }
                self.state = if more {
                    DrainState::Pump
                } else {
                    DrainState::Drained
                };
                if !self.decoder.pending.is_empty() {
                    return Ok(Some(Bytes::from(std::mem::take(&mut self.decoder.pending))));
                }
            }
        }
        self.state = DrainState::Done;
        self.decoder.terminal = self.finishing;
        Ok(None)
    }
}

impl ContentDecoder {
    /// Creates a decoder for a supported coding.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the codec cannot honor the configured
    /// resource limits.
    pub fn new(coding: ContentCoding, limits: ContentLimits) -> Result<Self, ContentCodecError> {
        Self::with_options(coding, limits, ContentDecoderOptions::default())
    }

    /// Creates a decoder with explicit interoperability options.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the codec cannot honor the configured
    /// resource limits or interoperability policy.
    pub fn with_options(
        coding: ContentCoding,
        limits: ContentLimits,
        options: ContentDecoderOptions,
    ) -> Result<Self, ContentCodecError> {
        let engine = match coding {
            ContentCoding::Gzip => {
                let mut decoder = AsyncGzipDecoder::new(ChunkReader::new());
                decoder.multiple_members(true);
                DecoderEngine::Gzip(decoder)
            }
            ContentCoding::Brotli => {
                DecoderEngine::Brotli(AsyncBrotliDecoder::new(ChunkReader::new()))
            }
            ContentCoding::Deflate => {
                DecoderEngine::Zlib(AsyncZlibDecoder::new(ChunkReader::new()))
            }
            ContentCoding::Zstd => {
                let configured = limits.max_decoder_window_bytes().get();
                if configured < MINIMUM_ZSTD_WINDOW_BYTES {
                    return Err(ContentCodecError::DecoderWindowTooSmall {
                        coding,
                        minimum: MINIMUM_ZSTD_WINDOW_BYTES,
                        configured,
                    });
                }
                let mut decoder = AsyncZstdDecoder::with_params(
                    ChunkReader::new(),
                    &[DParameter::window_log_max(configured.ilog2())],
                );
                decoder.multiple_members(true);
                DecoderEngine::Zstd(decoder)
            }
        };
        let deflate_probe = (coding == ContentCoding::Deflate
            && options.deflate_compatibility() == DeflateCompatibility::AllowRaw)
            .then(Vec::new);
        Ok(Self {
            coding,
            engine,
            budget: ContentBudget::new(limits),
            pending: Vec::new(),
            deflate_probe,
            stream_complete: false,
            trailers: None,
            work: CodecWorkBudget::new(limits.work_limits()),
            terminal: false,
        })
    }

    /// Accepts one encoded body frame and returns decoded data made available
    /// by that input.
    ///
    /// A trailers frame produces no immediate output. Call [`finish`](Self::finish)
    /// to validate the codec footer and release the terminal trailers.
    ///
    /// # Errors
    ///
    /// Fails closed on malformed input, a configured limit, invalid frame
    /// ordering, or use after a terminal success or failure.
    pub async fn on_frame(
        &mut self,
        frame: BodyFrame,
    ) -> Result<Vec<BodyFrame>, ContentCodecError> {
        self.ensure_active()?;
        // Cancellation during a cooperative yield can leave partial output.
        // Only a completed operation may re-enable this decoder.
        self.terminal = true;
        let result = match frame {
            BodyFrame::Data(bytes) => self.decode_data(&bytes).await,
            BodyFrame::Trailers(trailers) => {
                if self.trailers.replace(trailers).is_some() {
                    Err(ContentCodecError::DuplicateTrailers)
                } else {
                    Ok(Vec::new())
                }
            }
        };
        self.terminal = result.is_err();
        result
    }

    /// Completes and validates the compressed stream.
    ///
    /// Any final decoded data precedes the optional terminal trailers frame.
    /// Completion is one-shot, including after an error.
    ///
    /// # Errors
    ///
    /// Returns a typed truncation, corruption, limit, allocation, sequencing,
    /// or terminal-state failure.
    pub async fn finish(&mut self) -> Result<Vec<BodyFrame>, ContentCodecError> {
        self.ensure_active()?;
        self.terminal = true;
        if self.begin_finish() {
            self.pump(true, false).await?;
        }
        let mut output = self.drain_data();
        if let Some(trailers) = self.trailers.take() {
            output.push(BodyFrame::Trailers(trailers));
        }
        Ok(output)
    }

    async fn decode_data(&mut self, bytes: &Bytes) -> Result<Vec<BodyFrame>, ContentCodecError> {
        if self.begin_data(bytes)? {
            self.pump(false, false).await?;
        }
        Ok(self.drain_data())
    }

    /// Drains a data-only stream in bounded chunks, even when a single
    /// encoded frame expands to a large part of the body. Pass Some(bytes)
    /// for each input and None once at EOF to validate the compressed stream.
    /// This interface does not accept trailers.
    ///
    /// # Errors
    /// Reports an input limit, invalid frame ordering or a terminal decoder.
    pub fn chunks(&mut self, input: Option<Bytes>) -> Result<DecodedChunks<'_>, ContentCodecError> {
        self.ensure_active()?;
        self.terminal = true;
        if self.trailers.is_some() {
            return Err(ContentCodecError::DataAfterTrailers);
        }
        let finishing = input.is_none();
        let more = match input {
            Some(bytes) => self.begin_data(&bytes)?,
            None => self.begin_finish(),
        };
        Ok(DecodedChunks {
            elapsed_before: self.work.elapsed,
            decoder: self,
            finishing,
            state: if more {
                DrainState::Pump
            } else {
                DrainState::Drained
            },
        })
    }

    fn begin_finish(&mut self) -> bool {
        if self.stream_complete {
            return false;
        }
        if let Some(probe) = self.deflate_probe.take() {
            self.engine.push(Bytes::from(probe));
        }
        self.engine.finish_input();
        true
    }

    fn begin_data(&mut self, bytes: &Bytes) -> Result<bool, ContentCodecError> {
        if self.trailers.is_some() {
            return Err(ContentCodecError::DataAfterTrailers);
        }
        if self.stream_complete && !bytes.is_empty() {
            return Err(ContentCodecError::InvalidData {
                coding: self.coding,
            });
        }
        self.budget.record_encoded(bytes.len())?;
        Ok(self.queue_encoded(bytes))
    }

    fn queue_encoded(&mut self, bytes: &Bytes) -> bool {
        let Some(mut probe) = self.deflate_probe.take() else {
            self.engine.push(bytes.clone());
            return true;
        };
        if probe.len().saturating_add(bytes.len()) < 2 {
            probe.extend_from_slice(bytes);
            self.deflate_probe = Some(probe);
            return false;
        }

        let first = probe.first().copied().unwrap_or(bytes[0]);
        let second = if probe.is_empty() { bytes[1] } else { bytes[0] };
        if !is_zlib_header(first, second) {
            self.engine.select_raw_deflate();
        }
        if !probe.is_empty() {
            self.engine.push(Bytes::from(probe));
        }
        self.engine.push(bytes.clone());
        true
    }

    // Return true only when another bounded output chunk may be ready.
    async fn pump(&mut self, finishing: bool, chunked: bool) -> Result<bool, ContentCodecError> {
        let mut operation = self.work.begin(self.coding)?;
        let result = self.pump_inner(&mut operation, chunked).await;
        self.work.complete(&operation)?;
        match result? {
            Pump::Chunk => return Ok(true),
            Pump::NeedInput if finishing => {
                return Err(ContentCodecError::Codec {
                    coding: self.coding,
                });
            }
            Pump::NeedInput => {}
            Pump::Complete => {
                self.stream_complete = true;
                if self.engine.has_buffered_input() {
                    return Err(ContentCodecError::InvalidData {
                        coding: self.coding,
                    });
                }
            }
        }
        Ok(false)
    }

    async fn pump_inner(
        &mut self,
        operation: &mut CodecWorkOperation,
        chunked: bool,
    ) -> Result<Pump, ContentCodecError> {
        loop {
            let mut bytes = [0_u8; 8 * 1024];
            let work_limit = operation.max_bytes_per_yield();
            let (result, consumed, quantum_exhausted) = {
                // `Context` is intentionally scoped to this single poll. It is
                // not `Send` and must never be retained across a yield point.
                let waker = std::task::Waker::noop();
                let mut context = Context::from_waker(waker);
                let mut output_limit = bytes.len().min(work_limit);
                if chunked {
                    output_limit = output_limit.min(DECODE_CHUNK_BYTES - self.pending.len());
                }
                self.engine
                    .poll_read(&mut context, &mut bytes[..output_limit], work_limit)
            };
            match result {
                Poll::Ready(Ok(0)) => {
                    operation.checkpoint(consumed).await?;
                    return Ok(Pump::Complete);
                }
                Poll::Ready(Ok(written)) => {
                    self.budget.record_decoded(written)?;
                    if self.pending.try_reserve(written).is_err() {
                        return Err(ContentCodecError::ResourceExhausted {
                            coding: self.coding,
                        });
                    }
                    self.pending.extend_from_slice(&bytes[..written]);
                    operation.checkpoint(consumed.max(written)).await?;
                    if chunked && self.pending.len() == DECODE_CHUNK_BYTES {
                        // A new pump starts a new work quantum. Yield before
                        // returning even when the configured quantum is larger.
                        if operation.work_since_yield > 0 {
                            tokio::task::yield_now().await;
                        }
                        return Ok(Pump::Chunk);
                    }
                }
                Poll::Ready(Err(error)) => {
                    return Err(map_decode_io_error(self.coding, &error));
                }
                Poll::Pending if quantum_exhausted => {
                    operation.checkpoint(consumed.max(work_limit)).await?;
                }
                Poll::Pending => {
                    operation.checkpoint(consumed).await?;
                    return Ok(Pump::NeedInput);
                }
            }
        }
    }

    fn drain_data(&mut self) -> Vec<BodyFrame> {
        if self.pending.is_empty() {
            Vec::new()
        } else {
            vec![BodyFrame::Data(Bytes::from(std::mem::take(
                &mut self.pending,
            )))]
        }
    }

    fn ensure_active(&self) -> Result<(), ContentCodecError> {
        if self.terminal {
            Err(ContentCodecError::AlreadyFinished {
                coding: self.coding,
            })
        } else {
            Ok(())
        }
    }
}

/// A bounded incremental encoder for one HTTP content-coding layer.
///
/// Decoded data is accepted as canonical [`BodyFrame`] values. Trailers are
/// held until [`finish`](Self::finish) writes the codec footer, so trailers can
/// never precede encoded bytes.
#[derive(Debug)]
pub struct ContentEncoder {
    coding: ContentCoding,
    engine: EncoderEngine,
    capture: SharedCapture,
    limits: ContentLimits,
    input_bytes: usize,
    trailers: Option<HeaderBlock>,
    work: CodecWorkBudget,
    terminal: bool,
}

impl ContentEncoder {
    /// Creates an encoder for a supported coding.
    ///
    /// # Errors
    ///
    /// Returns a typed error when codec initialization cannot honor the
    /// configured policy.
    pub fn new(coding: ContentCoding, limits: ContentLimits) -> Result<Self, ContentCodecError> {
        let (writer, capture) = CaptureWriter::new(limits);
        let engine = match coding {
            ContentCoding::Gzip => EncoderEngine::Gzip(AsyncGzipEncoder::new(writer)),
            ContentCoding::Brotli => {
                EncoderEngine::Brotli(Box::new(AsyncBrotliEncoder::new(writer)))
            }
            ContentCoding::Deflate => EncoderEngine::Zlib(AsyncZlibEncoder::new(writer)),
            ContentCoding::Zstd => EncoderEngine::Zstd(AsyncZstdEncoder::new(writer)),
        };
        Ok(Self {
            coding,
            engine,
            capture,
            limits,
            input_bytes: 0,
            trailers: None,
            work: CodecWorkBudget::new(limits.work_limits()),
            terminal: false,
        })
    }

    /// Accepts one decoded body frame and returns encoded data made available
    /// by that input.
    ///
    /// A trailers frame produces no immediate output. Call [`finish`](Self::finish)
    /// to write the codec footer and release terminal trailers.
    ///
    /// # Errors
    ///
    /// Fails closed on a configured limit, invalid frame ordering, codec
    /// failure, or use after a terminal success or failure.
    pub async fn on_frame(
        &mut self,
        frame: BodyFrame,
    ) -> Result<Vec<BodyFrame>, ContentCodecError> {
        self.ensure_active()?;
        let result = match frame {
            BodyFrame::Data(bytes) => self.encode_data(&bytes).await,
            BodyFrame::Trailers(trailers) => {
                if self.trailers.replace(trailers).is_some() {
                    Err(ContentCodecError::DuplicateTrailers)
                } else {
                    Ok(Vec::new())
                }
            }
        };
        if result.is_err() {
            self.terminal = true;
        }
        result
    }

    /// Completes the compressed stream and emits optional terminal trailers.
    ///
    /// Completion is one-shot, including after an error.
    ///
    /// # Errors
    ///
    /// Returns a typed limit, allocation, codec, sequencing, or terminal-state
    /// failure.
    pub async fn finish(&mut self) -> Result<Vec<BodyFrame>, ContentCodecError> {
        self.ensure_active()?;
        self.terminal = true;
        let operation = self.work.begin(self.coding)?;
        let result = self.engine.shutdown().await;
        self.work.complete(&operation)?;
        if result.is_err() {
            return Err(map_encode_io_error(self.coding, &self.capture));
        }
        let mut output = self.capture.drain_data(self.coding)?;
        if let Some(trailers) = self.trailers.take() {
            output.push(BodyFrame::Trailers(trailers));
        }
        Ok(output)
    }

    async fn encode_data(&mut self, bytes: &Bytes) -> Result<Vec<BodyFrame>, ContentCodecError> {
        if self.trailers.is_some() {
            return Err(ContentCodecError::DataAfterTrailers);
        }
        self.record_input(bytes.len())?;
        let mut operation = self.work.begin(self.coding)?;
        let result = self.encode_chunks(bytes, &mut operation).await;
        self.work.complete(&operation)?;
        result?;
        self.capture.drain_data(self.coding)
    }

    async fn encode_chunks(
        &mut self,
        bytes: &Bytes,
        operation: &mut CodecWorkOperation,
    ) -> Result<(), ContentCodecError> {
        let quantum = operation.max_bytes_per_yield();
        for chunk in bytes.chunks(quantum) {
            if self.engine.write_all(chunk).await.is_err() {
                return Err(map_encode_io_error(self.coding, &self.capture));
            }
            operation.checkpoint(chunk.len()).await?;
        }
        Ok(())
    }

    fn record_input(&mut self, bytes: usize) -> Result<(), ContentCodecError> {
        let attempted = self.input_bytes.saturating_add(bytes);
        let limit = self.limits.max_decoded_bytes().get();
        if attempted > limit {
            return Err(ContentLimitError::DecodedBytes { limit, attempted }.into());
        }
        self.input_bytes = attempted;
        Ok(())
    }

    fn ensure_active(&self) -> Result<(), ContentCodecError> {
        if self.terminal {
            Err(ContentCodecError::AlreadyFinished {
                coding: self.coding,
            })
        } else {
            Ok(())
        }
    }
}

/// A content codec failed without exposing dependency-specific error types.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ContentCodecError {
    /// A finite content resource limit was exceeded.
    #[error(transparent)]
    Limit(#[from] ContentLimitError),
    /// A codec's configured history-window bound is below its supported minimum.
    #[error(
        "{coding:?} decoder window limit {configured} bytes is below the minimum {minimum} bytes"
    )]
    DecoderWindowTooSmall {
        /// Codec requiring the history window.
        coding: ContentCoding,
        /// Smallest supported bound in bytes.
        minimum: usize,
        /// Configured bound in bytes.
        configured: usize,
    },
    /// Data appeared after terminal trailers.
    #[error("content codec received data after trailers")]
    DataAfterTrailers,
    /// More than one trailers frame appeared.
    #[error("content codec received duplicate trailers")]
    DuplicateTrailers,
    /// A completed or failed codec was used again.
    #[error("{coding:?} content codec is already terminal")]
    AlreadyFinished {
        /// Codec associated with the terminal state.
        coding: ContentCoding,
    },
    /// The compressed stream ended before a complete representation arrived.
    #[error("truncated {coding:?} content")]
    Truncated {
        /// Codec which detected truncation.
        coding: ContentCoding,
    },
    /// The compressed representation was malformed or failed validation.
    #[error("invalid {coding:?} content")]
    InvalidData {
        /// Codec which rejected the input.
        coding: ContentCoding,
    },
    /// A bounded output allocation could not be satisfied.
    #[error("unable to allocate bounded {coding:?} codec output")]
    ResourceExhausted {
        /// Codec whose output allocation failed.
        coding: ContentCoding,
    },
    /// Active codec work exceeded an operation or cumulative body deadline.
    #[error("{coding:?} content codec exceeded its configured work deadline")]
    Timeout {
        /// Codec which exceeded the deadline.
        coding: ContentCoding,
    },
    /// The codec engine failed for another reason.
    #[error("{coding:?} content codec failed")]
    Codec {
        /// Codec which failed.
        coding: ContentCoding,
    },
}

#[derive(Debug)]
struct CodecWorkBudget {
    limits: ContentWorkLimits,
    elapsed: Duration,
}

impl CodecWorkBudget {
    const fn new(limits: ContentWorkLimits) -> Self {
        Self {
            limits,
            elapsed: Duration::ZERO,
        }
    }

    fn begin(&self, coding: ContentCoding) -> Result<CodecWorkOperation, ContentCodecError> {
        self.begin_at(coding, Instant::now())
    }

    fn begin_at(
        &self,
        coding: ContentCoding,
        started: Instant,
    ) -> Result<CodecWorkOperation, ContentCodecError> {
        if self.elapsed >= self.limits.max_body_duration() {
            return Err(ContentCodecError::Timeout { coding });
        }
        Ok(CodecWorkOperation {
            coding,
            limits: self.limits,
            elapsed_before: self.elapsed,
            started,
            work_since_yield: 0,
        })
    }

    fn complete(&mut self, operation: &CodecWorkOperation) -> Result<(), ContentCodecError> {
        self.complete_at(operation, Instant::now())
    }

    fn complete_at(
        &mut self,
        operation: &CodecWorkOperation,
        finished: Instant,
    ) -> Result<(), ContentCodecError> {
        let elapsed = finished.saturating_duration_since(operation.started);
        self.elapsed = self.elapsed.saturating_add(elapsed);
        operation.ensure_within(finished)?;
        Ok(())
    }
}

#[derive(Debug)]
struct CodecWorkOperation {
    coding: ContentCoding,
    limits: ContentWorkLimits,
    elapsed_before: Duration,
    started: Instant,
    work_since_yield: usize,
}

impl CodecWorkOperation {
    fn max_bytes_per_yield(&self) -> usize {
        self.limits.max_bytes_per_yield().get()
    }

    async fn checkpoint(&mut self, work: usize) -> Result<(), ContentCodecError> {
        self.work_since_yield = self.work_since_yield.saturating_add(work);
        self.ensure_within(Instant::now())?;
        if self.work_since_yield >= self.max_bytes_per_yield() {
            self.work_since_yield = 0;
            tokio::task::yield_now().await;
            self.ensure_within(Instant::now())?;
        }
        Ok(())
    }

    fn ensure_within(&self, now: Instant) -> Result<(), ContentCodecError> {
        let operation_elapsed = now.saturating_duration_since(self.started);
        let body_elapsed = self.elapsed_before.saturating_add(operation_elapsed);
        if operation_elapsed > self.limits.max_operation_duration()
            || body_elapsed > self.limits.max_body_duration()
        {
            Err(ContentCodecError::Timeout {
                coding: self.coding,
            })
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
enum DecoderEngine {
    Gzip(AsyncGzipDecoder<ChunkReader>),
    Brotli(AsyncBrotliDecoder<ChunkReader>),
    Zlib(AsyncZlibDecoder<ChunkReader>),
    RawDeflate(AsyncDeflateDecoder<ChunkReader>),
    Zstd(AsyncZstdDecoder<ChunkReader>),
}

impl DecoderEngine {
    fn push(&mut self, bytes: Bytes) {
        match self {
            Self::Gzip(engine) => engine.get_mut().push(bytes),
            Self::Brotli(engine) => engine.get_mut().push(bytes),
            Self::Zlib(engine) => engine.get_mut().push(bytes),
            Self::RawDeflate(engine) => engine.get_mut().push(bytes),
            Self::Zstd(engine) => engine.get_mut().push(bytes),
        }
    }

    fn finish_input(&mut self) {
        match self {
            Self::Gzip(engine) => engine.get_mut().finish(),
            Self::Brotli(engine) => engine.get_mut().finish(),
            Self::Zlib(engine) => engine.get_mut().finish(),
            Self::RawDeflate(engine) => engine.get_mut().finish(),
            Self::Zstd(engine) => engine.get_mut().finish(),
        }
    }

    fn poll_read(
        &mut self,
        context: &mut Context<'_>,
        output: &mut [u8],
        input_quantum: usize,
    ) -> (Poll<io::Result<usize>>, usize, bool) {
        self.reader_mut().begin_work_quantum(input_quantum);
        let mut read = ReadBuf::new(output);
        let result = match self {
            Self::Gzip(engine) => Pin::new(engine).poll_read(context, &mut read),
            Self::Brotli(engine) => Pin::new(engine).poll_read(context, &mut read),
            Self::Zlib(engine) => Pin::new(engine).poll_read(context, &mut read),
            Self::RawDeflate(engine) => Pin::new(engine).poll_read(context, &mut read),
            Self::Zstd(engine) => Pin::new(engine).poll_read(context, &mut read),
        };
        let result = match result {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(read.filled().len())),
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => Poll::Pending,
        };
        let (consumed, exhausted) = self.reader_mut().finish_work_quantum();
        (result, consumed, exhausted)
    }

    fn has_buffered_input(&self) -> bool {
        match self {
            Self::Gzip(engine) => engine.get_ref().has_remaining(),
            Self::Brotli(engine) => engine.get_ref().has_remaining(),
            Self::Zlib(engine) => engine.get_ref().has_remaining(),
            Self::RawDeflate(engine) => engine.get_ref().has_remaining(),
            Self::Zstd(engine) => engine.get_ref().has_remaining(),
        }
    }

    fn select_raw_deflate(&mut self) {
        *self = Self::RawDeflate(AsyncDeflateDecoder::new(ChunkReader::new()));
    }

    fn reader_mut(&mut self) -> &mut ChunkReader {
        match self {
            Self::Gzip(engine) => engine.get_mut(),
            Self::Brotli(engine) => engine.get_mut(),
            Self::Zlib(engine) => engine.get_mut(),
            Self::RawDeflate(engine) => engine.get_mut(),
            Self::Zstd(engine) => engine.get_mut(),
        }
    }
}

#[derive(Debug)]
struct ChunkReader {
    chunks: VecDeque<Bytes>,
    offset: usize,
    finished: bool,
    work_remaining: usize,
    work_consumed: usize,
    work_exhausted: bool,
}

impl ChunkReader {
    const fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            offset: 0,
            finished: false,
            work_remaining: usize::MAX,
            work_consumed: 0,
            work_exhausted: false,
        }
    }

    fn push(&mut self, bytes: Bytes) {
        if !bytes.is_empty() {
            self.chunks.push_back(bytes);
        }
    }

    const fn finish(&mut self) {
        self.finished = true;
    }

    fn has_remaining(&self) -> bool {
        self.chunks
            .front()
            .is_some_and(|chunk| self.offset < chunk.len())
            || self.chunks.len() > 1
    }

    fn begin_work_quantum(&mut self, bytes: usize) {
        self.work_remaining = bytes;
        self.work_consumed = 0;
        self.work_exhausted = false;
    }

    const fn finish_work_quantum(&self) -> (usize, bool) {
        (self.work_consumed, self.work_exhausted)
    }
}

impl AsyncRead for ChunkReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.as_mut().poll_fill_buf(context) {
            Poll::Ready(Ok(available)) => {
                let written = available.len().min(output.remaining());
                output.put_slice(&available[..written]);
                self.consume(written);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncBufRead for ChunkReader {
    fn poll_fill_buf(
        mut self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<io::Result<&[u8]>> {
        while self
            .chunks
            .front()
            .is_some_and(|chunk| self.offset == chunk.len())
        {
            self.chunks.pop_front();
            self.offset = 0;
        }
        if self.chunks.is_empty() && !self.finished {
            return Poll::Pending;
        }
        if !self.chunks.is_empty() && self.work_remaining == 0 {
            self.work_exhausted = true;
            return Poll::Pending;
        }
        let this = self.get_mut();
        Poll::Ready(Ok(this.chunks.front().map_or(&[], |chunk| {
            let end = this
                .offset
                .saturating_add(this.work_remaining)
                .min(chunk.len());
            &chunk[this.offset..end]
        })))
    }

    fn consume(mut self: Pin<&mut Self>, amount: usize) {
        let available = self
            .chunks
            .front()
            .map_or(0, |chunk| chunk.len().saturating_sub(self.offset));
        let consumed = amount.min(available).min(self.work_remaining);
        self.offset = self.offset.saturating_add(consumed);
        self.work_remaining = self.work_remaining.saturating_sub(consumed);
        self.work_consumed = self.work_consumed.saturating_add(consumed);
    }
}

#[derive(Debug)]
enum EncoderEngine {
    Gzip(AsyncGzipEncoder<CaptureWriter>),
    Brotli(Box<AsyncBrotliEncoder<CaptureWriter>>),
    Zlib(AsyncZlibEncoder<CaptureWriter>),
    Zstd(AsyncZstdEncoder<CaptureWriter>),
}

impl EncoderEngine {
    async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Gzip(engine) => engine.write_all(bytes).await,
            Self::Brotli(engine) => engine.write_all(bytes).await,
            Self::Zlib(engine) => engine.write_all(bytes).await,
            Self::Zstd(engine) => engine.write_all(bytes).await,
        }
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        match self {
            Self::Gzip(engine) => engine.shutdown().await,
            Self::Brotli(engine) => engine.shutdown().await,
            Self::Zlib(engine) => engine.shutdown().await,
            Self::Zstd(engine) => engine.shutdown().await,
        }
    }
}

#[derive(Debug)]
enum CaptureFailure {
    Limit(ContentLimitError),
    Allocation,
}

#[derive(Debug)]
struct CaptureState {
    budget: ContentBudget,
    pending: Vec<u8>,
    failure: Option<CaptureFailure>,
}

type SharedCapture = Arc<Mutex<CaptureState>>;

#[derive(Clone, Debug)]
struct CaptureWriter {
    state: SharedCapture,
}

impl CaptureWriter {
    fn new(limits: ContentLimits) -> (Self, SharedCapture) {
        let state = Arc::new(Mutex::new(CaptureState {
            budget: ContentBudget::new(limits),
            pending: Vec::new(),
            failure: None,
        }));
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

impl AsyncWrite for CaptureWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut state = lock_capture(&self.state);
        if state.failure.is_some() {
            return Poll::Ready(Err(io::Error::other("content capture already failed")));
        }
        let result = state.budget.record_output(bytes.len());
        if let Err(error) = result {
            state.failure = Some(CaptureFailure::Limit(error));
            return Poll::Ready(Err(io::Error::other("content limit exceeded")));
        }
        if state.pending.try_reserve(bytes.len()).is_err() {
            state.failure = Some(CaptureFailure::Allocation);
            return Poll::Ready(Err(io::Error::other("content output allocation failed")));
        }
        state.pending.extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

trait CaptureAccess {
    fn drain_data(&self, coding: ContentCoding) -> Result<Vec<BodyFrame>, ContentCodecError>;
}

impl CaptureAccess for SharedCapture {
    fn drain_data(&self, coding: ContentCoding) -> Result<Vec<BodyFrame>, ContentCodecError> {
        let mut state = lock_capture(self);
        if state.failure.is_some() {
            return Err(capture_failure(coding, &mut state));
        }
        if state.pending.is_empty() {
            Ok(Vec::new())
        } else {
            Ok(vec![BodyFrame::Data(Bytes::from(std::mem::take(
                &mut state.pending,
            )))])
        }
    }
}

fn lock_capture(capture: &SharedCapture) -> MutexGuard<'_, CaptureState> {
    capture
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn capture_failure(coding: ContentCoding, state: &mut CaptureState) -> ContentCodecError {
    match state.failure.take() {
        Some(CaptureFailure::Limit(error)) => error.into(),
        Some(CaptureFailure::Allocation) => ContentCodecError::ResourceExhausted { coding },
        None => ContentCodecError::Codec { coding },
    }
}

fn map_decode_io_error(coding: ContentCoding, error: &io::Error) -> ContentCodecError {
    match error.kind() {
        io::ErrorKind::UnexpectedEof => ContentCodecError::Truncated { coding },
        _ => ContentCodecError::InvalidData { coding },
    }
}

fn map_encode_io_error(coding: ContentCoding, capture: &SharedCapture) -> ContentCodecError {
    let mut state = lock_capture(capture);
    if state.failure.is_some() {
        capture_failure(coding, &mut state)
    } else {
        ContentCodecError::Codec { coding }
    }
}

const fn is_zlib_header(compression_method: u8, flags: u8) -> bool {
    compression_method & 0x0f == 8
        && compression_method >> 4 <= 7
        && u16::from_be_bytes([compression_method, flags]).is_multiple_of(31)
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroUsize,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use transmog_core::HeaderField;

    use super::*;

    fn limits(
        encoded: usize,
        decoded: usize,
        output: usize,
        ratio: usize,
        slack: usize,
    ) -> ContentLimits {
        limits_with_window(encoded, decoded, output, 16 * 1024 * 1024, ratio, slack)
    }

    fn limits_with_window(
        encoded: usize,
        decoded: usize,
        output: usize,
        decoder_window: usize,
        ratio: usize,
        slack: usize,
    ) -> ContentLimits {
        ContentLimits::new(
            NonZeroUsize::new(encoded).unwrap(),
            NonZeroUsize::new(decoded).unwrap(),
            NonZeroUsize::new(output).unwrap(),
            NonZeroUsize::new(decoder_window).unwrap(),
            NonZeroUsize::new(ratio).unwrap(),
            slack,
            NonZeroUsize::new(4).unwrap(),
        )
    }

    fn generous_limits() -> ContentLimits {
        limits(1024 * 1024, 1024 * 1024, 1024 * 1024, 1000, 1024 * 1024)
    }

    fn work_limits(bytes: usize, operation: Duration, body: Duration) -> ContentWorkLimits {
        ContentWorkLimits::new(NonZeroUsize::new(bytes).unwrap(), operation, body).unwrap()
    }

    const fn enabled_codings() -> [ContentCoding; 4] {
        [
            ContentCoding::Gzip,
            ContentCoding::Brotli,
            ContentCoding::Deflate,
            ContentCoding::Zstd,
        ]
    }

    fn append_frames(data: &mut Vec<u8>, frames: Vec<BodyFrame>) -> Option<HeaderBlock> {
        let mut trailers = None;
        for frame in frames {
            match frame {
                BodyFrame::Data(bytes) => data.extend_from_slice(&bytes),
                BodyFrame::Trailers(value) => {
                    assert!(trailers.replace(value).is_none());
                }
            }
        }
        trailers
    }

    async fn encode_with_chunks(coding: ContentCoding, data: &[u8], chunk_size: usize) -> Vec<u8> {
        let mut codec = ContentEncoder::new(coding, generous_limits()).unwrap();
        let mut output = Vec::new();
        for chunk in data.chunks(chunk_size) {
            let frames = codec
                .on_frame(BodyFrame::Data(Bytes::copy_from_slice(chunk)))
                .await
                .unwrap();
            assert!(append_frames(&mut output, frames).is_none());
        }
        let frames = codec.finish().await.unwrap();
        assert!(append_frames(&mut output, frames).is_none());
        output
    }

    async fn decode_with_chunks(
        coding: ContentCoding,
        data: &[u8],
        chunk_size: usize,
        codec_limits: ContentLimits,
    ) -> Result<Vec<u8>, ContentCodecError> {
        decode_with_options(
            coding,
            data,
            chunk_size,
            codec_limits,
            ContentDecoderOptions::default(),
        )
        .await
    }

    async fn decode_with_options(
        coding: ContentCoding,
        data: &[u8],
        chunk_size: usize,
        codec_limits: ContentLimits,
        options: ContentDecoderOptions,
    ) -> Result<Vec<u8>, ContentCodecError> {
        let mut codec = ContentDecoder::with_options(coding, codec_limits, options).unwrap();
        let mut output = Vec::new();
        for chunk in data.chunks(chunk_size) {
            let frames = codec
                .on_frame(BodyFrame::Data(Bytes::copy_from_slice(chunk)))
                .await?;
            assert!(append_frames(&mut output, frames).is_none());
        }
        let frames = codec.finish().await?;
        assert!(append_frames(&mut output, frames).is_none());
        Ok(output)
    }

    #[tokio::test]
    async fn canceled_decoder_cannot_resume_or_report_successful_validation() {
        let coding = ContentCoding::Gzip;
        let input = vec![b'x'; DECODE_CHUNK_BYTES * 4];
        let encoded = Bytes::from(encode_with_chunks(coding, &input, input.len()).await);
        let mut decoder = ContentDecoder::new(coding, generous_limits()).unwrap();
        {
            let mut frame = std::pin::pin!(decoder.on_frame(BodyFrame::Data(encoded.clone())));
            let mut cx = Context::from_waker(std::task::Waker::noop());
            assert!(frame.as_mut().poll(&mut cx).is_pending());
            assert!(frame.as_mut().poll(&mut cx).is_pending());
        }
        assert!(matches!(
            decoder.chunks(None),
            Err(ContentCodecError::AlreadyFinished { .. })
        ));
        let limits = generous_limits().with_work_limits(work_limits(
            DECODE_CHUNK_BYTES * 2,
            Duration::from_secs(2),
            Duration::from_secs(10),
        ));
        let mut decoder = ContentDecoder::new(coding, limits).unwrap();
        {
            let mut chunks = decoder.chunks(Some(encoded)).unwrap();
            {
                let mut next = std::pin::pin!(chunks.next_chunk());
                let mut cx = Context::from_waker(std::task::Waker::noop());
                assert!(next.as_mut().poll(&mut cx).is_pending());
            }
            assert!(matches!(
                chunks.next_chunk().await,
                Err(ContentCodecError::AlreadyFinished { .. })
            ));
        }
        assert!(decoder.finish().await.is_err());
    }

    #[tokio::test]
    async fn enabled_codings_round_trip_across_single_byte_boundaries() {
        let input = b"streaming content across deliberately tiny frames";
        for coding in enabled_codings() {
            let encoded = encode_with_chunks(coding, input, 1).await;
            let decoded = decode_with_chunks(coding, &encoded, 1, generous_limits())
                .await
                .unwrap();
            assert_eq!(decoded, input, "{coding:?}");
        }
    }

    #[tokio::test]
    async fn fixed_vectors_decode_independently_of_our_encoder() {
        const GZIP_HELLO: &[u8] = &[
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xcb, 0x48, 0xcd, 0xc9,
            0xc9, 0x07, 0x00, 0x86, 0xa6, 0x10, 0x36, 0x05, 0x00, 0x00, 0x00,
        ];
        const BROTLI_HELLO: &[u8] = &[0x0b, 0x02, 0x80, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x03];
        const ZLIB_HELLO: &[u8] = &[
            0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x06, 0x2c, 0x02, 0x15,
        ];
        const ZSTD_HELLO: &[u8] = &[
            0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x58, 0x29, 0x00, 0x00, 0x68, 0x65, 0x6c, 0x6c, 0x6f,
        ];

        for (coding, encoded) in [
            (ContentCoding::Gzip, GZIP_HELLO),
            (ContentCoding::Brotli, BROTLI_HELLO),
            (ContentCoding::Deflate, ZLIB_HELLO),
            (ContentCoding::Zstd, ZSTD_HELLO),
        ] {
            assert_eq!(
                decode_with_chunks(coding, encoded, 1, generous_limits())
                    .await
                    .unwrap(),
                b"hello",
                "{coding:?}"
            );
        }
    }

    #[tokio::test]
    async fn output_round_trips_across_input_chunk_boundaries() {
        let input = vec![b'a'; 32 * 1024];
        for coding in enabled_codings() {
            // A backend can choose different compressed blocks when input arrives in pieces.
            for chunk_size in [input.len(), 37] {
                let encoded = encode_with_chunks(coding, &input, chunk_size).await;
                let decoded = decode_with_chunks(coding, &encoded, 17, generous_limits())
                    .await
                    .unwrap();
                assert_eq!(
                    decoded, input,
                    "{coding:?} with {chunk_size}-byte input chunks"
                );
            }
        }
    }

    #[tokio::test]
    async fn empty_representations_are_valid_for_enabled_codings() {
        for coding in enabled_codings() {
            let encoded = encode_with_chunks(coding, b"", 1).await;
            assert_ne!(encoded, [] as [u8; 0]);
            assert_eq!(
                decode_with_chunks(coding, &encoded, 1, generous_limits())
                    .await
                    .unwrap(),
                b""
            );
        }
    }

    #[tokio::test]
    async fn terminal_trailers_follow_all_codec_output() {
        let trailers = HeaderBlock::from_fields(vec![
            HeaderField::try_new("x-checkpoint", "complete").unwrap(),
        ]);
        for coding in enabled_codings() {
            let mut encoder = ContentEncoder::new(coding, generous_limits()).unwrap();
            let initial = encoder
                .on_frame(BodyFrame::Data(Bytes::from_static(b"body")))
                .await
                .unwrap();
            assert!(
                initial
                    .iter()
                    .all(|frame| matches!(frame, BodyFrame::Data(_)))
            );
            assert_eq!(
                encoder
                    .on_frame(BodyFrame::Trailers(trailers.clone()))
                    .await
                    .unwrap(),
                [] as [transmog_core::BodyFrame; 0]
            );
            let final_frames = encoder.finish().await.unwrap();
            assert!(
                matches!(final_frames.last(), Some(BodyFrame::Trailers(value)) if value == &trailers)
            );
            assert!(
                final_frames[..final_frames.len() - 1]
                    .iter()
                    .all(|frame| matches!(frame, BodyFrame::Data(_)))
            );
        }
    }

    #[tokio::test]
    async fn malformed_and_truncated_streams_fail_closed() {
        for coding in enabled_codings() {
            let malformed = vec![0xff; 32];
            let malformed_error = decode_with_chunks(coding, &malformed, 3, generous_limits())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    malformed_error,
                    ContentCodecError::InvalidData { .. }
                        | ContentCodecError::Truncated { .. }
                        | ContentCodecError::Codec { .. }
                ),
                "{coding:?}: {malformed_error:?}"
            );

            let encoded = encode_with_chunks(coding, b"complete source body", 4).await;
            let truncated = &encoded[..encoded.len() - 1];
            let truncated_error = decode_with_chunks(coding, truncated, 2, generous_limits())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    truncated_error,
                    ContentCodecError::InvalidData { .. }
                        | ContentCodecError::Truncated { .. }
                        | ContentCodecError::Codec { .. }
                ),
                "{coding:?}: {truncated_error:?}"
            );
        }
    }

    #[tokio::test]
    async fn gzip_checksum_corruption_is_rejected() {
        let mut encoded = encode_with_chunks(ContentCoding::Gzip, b"checksum body", 3).await;
        let last = encoded.len() - 1;
        encoded[last] ^= 0x80;
        assert!(
            decode_with_chunks(ContentCoding::Gzip, &encoded, 1, generous_limits())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn every_concatenated_gzip_member_is_decoded_and_validated() {
        let first = encode_with_chunks(ContentCoding::Gzip, b"first", 5).await;
        let second = encode_with_chunks(ContentCoding::Gzip, b"second", 6).await;
        let concatenated = [first.clone(), second.clone()].concat();
        assert_eq!(
            decode_with_chunks(ContentCoding::Gzip, &concatenated, 1, generous_limits())
                .await
                .unwrap(),
            b"firstsecond"
        );

        let mut trailing_junk = concatenated;
        trailing_junk.extend_from_slice(b"not another gzip member");
        assert!(
            decode_with_chunks(
                ContentCoding::Gzip,
                &trailing_junk,
                trailing_junk.len(),
                generous_limits()
            )
            .await
            .is_err()
        );

        let mut corrupt_second = second;
        let checksum_byte = corrupt_second.len() - 8;
        corrupt_second[checksum_byte] ^= 0x80;
        assert!(
            decode_with_chunks(
                ContentCoding::Gzip,
                &[first, corrupt_second].concat(),
                1,
                generous_limits()
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn bytes_after_a_complete_brotli_stream_are_rejected() {
        let mut encoded = encode_with_chunks(ContentCoding::Brotli, b"complete", 3).await;
        encoded.extend_from_slice(b"trailing junk");
        assert!(
            decode_with_chunks(
                ContentCoding::Brotli,
                &encoded,
                encoded.len(),
                generous_limits()
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn zstd_concatenated_frames_and_decoder_window_bound_are_enforced() {
        let first = encode_with_chunks(ContentCoding::Zstd, b"first", 5).await;
        let second = encode_with_chunks(ContentCoding::Zstd, b"second", 6).await;
        let concatenated = [first, second].concat();
        assert_eq!(
            decode_with_chunks(ContentCoding::Zstd, &concatenated, 1, generous_limits())
                .await
                .unwrap(),
            b"firstsecond"
        );

        let source = vec![b'z'; 64 * 1024];
        let encoded = encode_with_chunks(ContentCoding::Zstd, &source, source.len()).await;
        let small_window = limits_with_window(
            encoded.len(),
            source.len(),
            source.len(),
            1024,
            1000,
            source.len(),
        );
        assert!(matches!(
            decode_with_chunks(ContentCoding::Zstd, &encoded, encoded.len(), small_window).await,
            Err(ContentCodecError::InvalidData {
                coding: ContentCoding::Zstd
            })
        ));
    }

    #[tokio::test]
    async fn raw_deflate_compatibility_is_explicit_and_header_driven() {
        const RAW_DEFLATE_HELLO: &[u8] = &[0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
        const ZLIB_HELLO: &[u8] = &[
            0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x06, 0x2c, 0x02, 0x15,
        ];

        assert!(
            decode_with_chunks(
                ContentCoding::Deflate,
                RAW_DEFLATE_HELLO,
                1,
                generous_limits()
            )
            .await
            .is_err()
        );

        let compatibility =
            ContentDecoderOptions::new().with_deflate_compatibility(DeflateCompatibility::AllowRaw);
        assert_eq!(
            decode_with_options(
                ContentCoding::Deflate,
                RAW_DEFLATE_HELLO,
                1,
                generous_limits(),
                compatibility
            )
            .await
            .unwrap(),
            b"hello"
        );
        assert_eq!(
            decode_with_options(
                ContentCoding::Deflate,
                ZLIB_HELLO,
                1,
                generous_limits(),
                compatibility
            )
            .await
            .unwrap(),
            b"hello"
        );
    }

    #[tokio::test]
    async fn encoded_decoded_ratio_and_output_limits_are_typed() {
        for coding in enabled_codings() {
            let encoded = encode_with_chunks(coding, &vec![b'z'; 8192], 8192).await;

            let encoded_error = decode_with_chunks(
                coding,
                &encoded,
                encoded.len(),
                limits(encoded.len() - 1, 16 * 1024, 16 * 1024, 1000, 16 * 1024),
            )
            .await
            .unwrap_err();
            assert!(matches!(
                encoded_error,
                ContentCodecError::Limit(ContentLimitError::EncodedBytes { .. })
            ));

            let decoded_error = decode_with_chunks(
                coding,
                &encoded,
                encoded.len(),
                limits(encoded.len(), 8191, 16 * 1024, 1000, 16 * 1024),
            )
            .await
            .unwrap_err();
            assert!(matches!(
                decoded_error,
                ContentCodecError::Limit(ContentLimitError::DecodedBytes { .. })
            ));

            let ratio_error = decode_with_chunks(
                coding,
                &encoded,
                encoded.len(),
                limits(encoded.len(), 16 * 1024, 16 * 1024, 2, 16),
            )
            .await
            .unwrap_err();
            assert!(matches!(
                ratio_error,
                ContentCodecError::Limit(ContentLimitError::ExpansionRatio { .. })
            ));
        }

        let mut encoder =
            ContentEncoder::new(ContentCoding::Brotli, limits(1024, 1024, 1, 100, 1024)).unwrap();
        let first = encoder
            .on_frame(BodyFrame::Data(Bytes::from_static(b"output limit")))
            .await;
        let output_error = match first {
            Err(error) => error,
            Ok(_) => encoder.finish().await.unwrap_err(),
        };
        assert!(matches!(
            output_error,
            ContentCodecError::Limit(ContentLimitError::OutputBytes { .. })
        ));

        let mut encoder =
            ContentEncoder::new(ContentCoding::Gzip, limits(1024, 4, 1024, 100, 1024)).unwrap();
        assert!(matches!(
            encoder
                .on_frame(BodyFrame::Data(Bytes::from_static(b"12345")))
                .await,
            Err(ContentCodecError::Limit(ContentLimitError::DecodedBytes {
                limit: 4,
                attempted: 5
            }))
        ));
    }

    #[tokio::test]
    async fn deterministic_decompression_bombs_stop_at_the_decoded_limit() {
        const DECODED_LIMIT: usize = 64 * 1024;
        let source = vec![b'z'; 512 * 1024];
        for coding in enabled_codings() {
            let encoded = encode_with_chunks(coding, &source, 4096).await;
            assert!(
                encoded.len().saturating_mul(100) < source.len(),
                "fixture is not highly compressible for {coding:?}"
            );
            for chunk_size in [1, 7, encoded.len()] {
                let codec_limits = limits(
                    encoded.len(),
                    DECODED_LIMIT,
                    DECODED_LIMIT,
                    10_000,
                    source.len(),
                );
                let mut decoder = ContentDecoder::new(coding, codec_limits).unwrap();
                let mut released = Vec::new();
                let mut error = None;
                for chunk in encoded.chunks(chunk_size.max(1)) {
                    match decoder
                        .on_frame(BodyFrame::Data(Bytes::copy_from_slice(chunk)))
                        .await
                    {
                        Ok(frames) => {
                            assert!(append_frames(&mut released, frames).is_none());
                        }
                        Err(failure) => {
                            error = Some(failure);
                            break;
                        }
                    }
                }
                let error = if let Some(error) = error {
                    error
                } else {
                    decoder.finish().await.unwrap_err()
                };
                assert!(
                    matches!(
                        error,
                        ContentCodecError::Limit(ContentLimitError::DecodedBytes {
                            limit: DECODED_LIMIT,
                            ..
                        })
                    ),
                    "{coding:?} with {chunk_size}-byte chunks returned {error:?}"
                );
                assert!(released.len() <= DECODED_LIMIT);
            }
        }
    }

    #[test]
    fn codec_work_deadlines_accept_exact_boundaries_and_reject_overruns() {
        let limits = work_limits(16, Duration::from_millis(5), Duration::from_millis(10));
        let first_start = Instant::now();
        let mut budget = CodecWorkBudget::new(limits);
        let first = budget.begin_at(ContentCoding::Gzip, first_start).unwrap();
        first
            .ensure_within(first_start + Duration::from_millis(5))
            .unwrap();
        budget
            .complete_at(&first, first_start + Duration::from_millis(5))
            .unwrap();

        let second_start = first_start + Duration::from_secs(1);
        let second = budget.begin_at(ContentCoding::Gzip, second_start).unwrap();
        budget
            .complete_at(&second, second_start + Duration::from_millis(5))
            .unwrap();
        assert!(matches!(
            budget.begin_at(ContentCoding::Gzip, second_start + Duration::from_secs(1)),
            Err(ContentCodecError::Timeout {
                coding: ContentCoding::Gzip
            })
        ));

        let overrun_start = Instant::now();
        let overrun = CodecWorkBudget::new(limits)
            .begin_at(ContentCoding::Brotli, overrun_start)
            .unwrap();
        assert_eq!(
            overrun
                .ensure_within(overrun_start + Duration::from_millis(5) + Duration::from_nanos(1)),
            Err(ContentCodecError::Timeout {
                coding: ContentCoding::Brotli
            })
        );
    }

    #[tokio::test]
    async fn codec_work_quantum_yields_before_large_operations_complete() {
        let codec_limits = generous_limits().with_work_limits(work_limits(
            1024,
            Duration::from_secs(2),
            Duration::from_secs(10),
        ));
        let started = Arc::new(AtomicBool::new(false));
        let peer_ran = Arc::new(AtomicBool::new(false));
        let codec = {
            let started = Arc::clone(&started);
            let peer_ran = Arc::clone(&peer_ran);
            async move {
                let mut encoder = ContentEncoder::new(ContentCoding::Gzip, codec_limits).unwrap();
                started.store(true, Ordering::SeqCst);
                encoder
                    .on_frame(BodyFrame::Data(Bytes::from(vec![b'x'; 256 * 1024])))
                    .await
                    .unwrap();
                assert!(
                    peer_ran.load(Ordering::SeqCst),
                    "codec operation completed without a cooperative yield"
                );
            }
        };
        let peer = async {
            while !started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            peer_ran.store(true, Ordering::SeqCst);
        };

        tokio::join!(codec, peer);

        let source = (0_usize..256 * 1024)
            .map(|index| u8::try_from((index * 31 + index / 251) & 0xff).unwrap())
            .collect::<Vec<_>>();
        let encoded = encode_with_chunks(ContentCoding::Gzip, &source, source.len()).await;
        started.store(false, Ordering::SeqCst);
        peer_ran.store(false, Ordering::SeqCst);
        let decoder = {
            let started = Arc::clone(&started);
            let peer_ran = Arc::clone(&peer_ran);
            async move {
                let mut decoder = ContentDecoder::new(ContentCoding::Gzip, codec_limits).unwrap();
                started.store(true, Ordering::SeqCst);
                decoder
                    .on_frame(BodyFrame::Data(Bytes::from(encoded)))
                    .await
                    .unwrap();
                assert!(
                    peer_ran.load(Ordering::SeqCst),
                    "decoder operation completed without a cooperative yield"
                );
            }
        };
        let peer = async {
            while !started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            peer_ran.store(true, Ordering::SeqCst);
        };

        tokio::join!(decoder, peer);
    }

    #[tokio::test]
    async fn codec_timeout_is_typed_and_makes_the_codec_terminal() {
        let codec_limits = generous_limits().with_work_limits(work_limits(
            1,
            Duration::from_nanos(1),
            Duration::from_nanos(1),
        ));
        let mut encoder = ContentEncoder::new(ContentCoding::Brotli, codec_limits).unwrap();
        assert_eq!(
            encoder
                .on_frame(BodyFrame::Data(Bytes::from(vec![b'x'; 64 * 1024])))
                .await,
            Err(ContentCodecError::Timeout {
                coding: ContentCoding::Brotli
            })
        );
        assert_eq!(
            encoder.finish().await,
            Err(ContentCodecError::AlreadyFinished {
                coding: ContentCoding::Brotli
            })
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborting_a_large_codec_operation_is_prompt_and_isolated() {
        let started = Arc::new(tokio::sync::Notify::new());
        let codec_limits = limits(
            8 * 1024 * 1024,
            8 * 1024 * 1024,
            8 * 1024 * 1024,
            1000,
            8 * 1024 * 1024,
        )
        .with_work_limits(work_limits(
            1,
            Duration::from_secs(5),
            Duration::from_secs(10),
        ));
        let task = {
            let started = Arc::clone(&started);
            tokio::spawn(async move {
                let mut encoder = ContentEncoder::new(ContentCoding::Gzip, codec_limits).unwrap();
                started.notify_one();
                encoder
                    .on_frame(BodyFrame::Data(Bytes::from(vec![b'x'; 4 * 1024 * 1024])))
                    .await
            })
        };

        started.notified().await;
        tokio::task::yield_now().await;
        task.abort();
        let failure = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("aborted codec operation did not stop promptly")
            .unwrap_err();
        assert!(failure.is_cancelled());

        let encoded = encode_with_chunks(ContentCoding::Gzip, b"independent", 3).await;
        assert_eq!(
            decode_with_chunks(ContentCoding::Gzip, &encoded, 2, generous_limits())
                .await
                .unwrap(),
            b"independent"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_many_owned_codec_tasks_leaves_other_codecs_independent() {
        const TASKS: usize = 64;
        let ready = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::with_capacity(TASKS);
        for index in 0..TASKS {
            let ready = Arc::clone(&ready);
            tasks.push(tokio::spawn(async move {
                let coding = enabled_codings()[index % enabled_codings().len()];
                let mut encoder = ContentEncoder::new(coding, generous_limits()).unwrap();
                let _ = encoder
                    .on_frame(BodyFrame::Data(Bytes::from(vec![b'x'; 64 * 1024])))
                    .await
                    .unwrap();
                ready.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
            }));
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            while ready.load(Ordering::SeqCst) != TASKS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("codec tasks did not reach their cancellation point");

        for coding in enabled_codings() {
            let encoded = encode_with_chunks(coding, b"unrelated", 2).await;
            assert_eq!(
                decode_with_chunks(coding, &encoded, 1, generous_limits())
                    .await
                    .unwrap(),
                b"unrelated"
            );
        }

        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            assert!(task.await.unwrap_err().is_cancelled());
        }
    }

    #[tokio::test]
    async fn sequencing_and_terminal_state_are_enforced() {
        let trailers = HeaderBlock::new();
        let mut decoder = ContentDecoder::new(ContentCoding::Gzip, generous_limits()).unwrap();
        decoder
            .on_frame(BodyFrame::Trailers(trailers.clone()))
            .await
            .unwrap();
        assert_eq!(
            decoder
                .on_frame(BodyFrame::Data(Bytes::from_static(b"late")))
                .await,
            Err(ContentCodecError::DataAfterTrailers)
        );
        assert!(matches!(
            decoder.finish().await,
            Err(ContentCodecError::AlreadyFinished { .. })
        ));

        let mut encoder = ContentEncoder::new(ContentCoding::Brotli, generous_limits()).unwrap();
        encoder
            .on_frame(BodyFrame::Trailers(trailers.clone()))
            .await
            .unwrap();
        assert_eq!(
            encoder.on_frame(BodyFrame::Trailers(trailers)).await,
            Err(ContentCodecError::DuplicateTrailers)
        );

        let mut encoder = ContentEncoder::new(ContentCoding::Gzip, generous_limits()).unwrap();
        encoder.finish().await.unwrap();
        assert!(matches!(
            encoder.finish().await,
            Err(ContentCodecError::AlreadyFinished { .. })
        ));
    }

    #[test]
    fn invalid_codec_configuration_is_typed() {
        let too_small = limits_with_window(1024, 1024, 1024, 1023, 100, 1024);
        assert!(matches!(
            ContentDecoder::new(ContentCoding::Zstd, too_small),
            Err(ContentCodecError::DecoderWindowTooSmall {
                coding: ContentCoding::Zstd,
                minimum: 1024,
                configured: 1023
            })
        ));
    }

    #[test]
    fn codec_state_can_move_with_an_owned_async_body_task() {
        fn assert_send<T: Send>() {}
        assert_send::<ContentDecoder>();
        assert_send::<ContentEncoder>();
    }
}
