use thiserror::Error;
use transmog_core::{
    BodyFrame, BoundedBodyBuffer, HeaderBlock,
    intercept::{BodyPipeline, BodyPipelineError, BodyRepresentation, BodyRepresentationError},
};

use crate::{
    ContentBudget, ContentCodecError, ContentCodingError, ContentCodingStack, ContentDecoder,
    ContentDecoderOptions, ContentEncoder, ContentLength, ContentLimitError, ContentLimits,
    ContentMode, ContentOutput, ContentPlan, ContentPolicy,
    plan::{repaired_raw_output_headers, restore_representation_headers},
};

/// A Hooks v2 body pipeline wrapped in bounded content decoding and encoding.
///
/// Construction resolves the aggregate representation requirement before any
/// bytes are processed. Neutral pipelines retain exact coded bytes, raw
/// pipelines never invoke codecs, and decoded pipelines reverse the source
/// coding stack before hooks and optionally restore it afterward.
#[derive(Debug)]
pub struct ContentBodyPipeline {
    optional_input: Option<BoundedBodyBuffer>,
    original_headers: Option<HeaderBlock>,
    forwarding_original: bool,
    initial_output: Vec<BodyFrame>,
    initial_input: (usize, bool),
    buffered_output: Option<Vec<BodyFrame>>,
    body: BodyPipeline,
    plan: Option<ContentPlan>,
    decoders: DecoderStack,
    encoders: EncoderStack,
    budget: ContentBudget,
    hook_headers: HeaderBlock,
    output_headers: HeaderBlock,
    decoded_source_frames: bool,
    terminal: bool,
}

impl ContentBodyPipeline {
    /// Constructs a pipeline from an embedding application's listener policy.
    ///
    /// Disabled policy preserves coded bodies exactly when every semantic hook
    /// is optional. A required semantic hook instead fails before consuming the
    /// body. Identity bodies remain available to semantic hooks because no
    /// decoding capability is required.
    ///
    /// # Errors
    ///
    /// Returns a typed policy, coding, codec, or representation failure.
    pub fn from_policy(
        mut body: BodyPipeline,
        source_headers: &HeaderBlock,
        policy: ContentPolicy,
    ) -> Result<Self, ContentPipelineError> {
        if policy.mode() != ContentMode::Disabled {
            let output = match policy.mode() {
                ContentMode::InspectToIdentity => ContentOutput::Identity,
                ContentMode::PreserveOriginalOutput => ContentOutput::PreserveOriginal,
                ContentMode::Disabled => unreachable!("disabled mode handled above"),
            };
            return Self::new(
                body,
                source_headers,
                output,
                policy.limits(),
                policy.decoder_options(),
            );
        }

        match body.representation() {
            BodyRepresentation::Neutral | BodyRepresentation::Raw => Self::new(
                body,
                source_headers,
                ContentOutput::Identity,
                policy.limits(),
                policy.decoder_options(),
            ),
            BodyRepresentation::DecodedRequired | BodyRepresentation::DecodedIfSupported => {
                let optional = body.representation() == BodyRepresentation::DecodedIfSupported;
                match ContentCodingStack::from_headers(
                    source_headers,
                    policy.limits().max_coding_layers(),
                ) {
                    Ok(stack) if stack.is_empty() => Self::new(
                        body,
                        source_headers,
                        ContentOutput::Identity,
                        policy.limits(),
                        policy.decoder_options(),
                    ),
                    Ok(_) | Err(ContentCodingError::Unsupported(_)) if optional => {
                        body.decline_optional_decoded()?;
                        Ok(Self::direct(body, source_headers, policy.limits()))
                    }
                    Ok(_) => Err(ContentPipelineError::DecodingDisabled),
                    Err(_) if body.decline_optional_message(false) => {
                        Ok(Self::direct(body, source_headers, policy.limits()))
                    }
                    Err(error) => Err(error.into()),
                }
            }
        }
    }

    /// Resolves content policy and constructs one body pipeline.
    ///
    /// Unsupported coding disables a wholly optional decoded pipeline and
    /// preserves exact bytes. Required decoding, malformed coding syntax, and
    /// incompatible codec configuration fail before body processing starts.
    ///
    /// # Errors
    ///
    /// Returns a typed coding, codec, or representation-policy failure.
    pub fn new(
        mut body: BodyPipeline,
        source_headers: &HeaderBlock,
        output: ContentOutput,
        limits: ContentLimits,
        decoder_options: ContentDecoderOptions,
    ) -> Result<Self, ContentPipelineError> {
        let requirement = body.representation();
        if requirement == BodyRepresentation::Neutral {
            return Ok(Self::direct(body, source_headers, limits));
        }
        if requirement == BodyRepresentation::Raw {
            let output_headers = if body.modifies_body() {
                repaired_raw_output_headers(source_headers)
            } else {
                source_headers.clone()
            };
            body.set_head_headers(output_headers.clone());
            return Ok(Self {
                optional_input: body.optional_message_limit().map(BoundedBodyBuffer::new),
                original_headers: body
                    .optional_message_limit()
                    .map(|_| source_headers.clone()),
                forwarding_original: false,
                initial_output: Vec::new(),
                initial_input: (0, false),
                buffered_output: None,
                body,
                plan: None,
                decoders: DecoderStack::default(),
                encoders: EncoderStack::default(),
                budget: ContentBudget::new(limits),
                hook_headers: source_headers.clone(),
                output_headers,
                decoded_source_frames: false,
                terminal: false,
            });
        }

        let plan = match ContentPlan::for_body_pipeline(
            source_headers,
            output,
            limits,
            body.modifies_body(),
        ) {
            Ok(plan) => plan,
            Err(ContentCodingError::Unsupported(_))
                if requirement == BodyRepresentation::DecodedIfSupported =>
            {
                body.decline_optional_decoded()?;
                return Ok(Self::direct(body, source_headers, limits));
            }
            Err(_) if body.decline_optional_message(false) => {
                return Ok(Self::direct(body, source_headers, limits));
            }
            Err(error) => return Err(error.into()),
        };

        let decoded_source_frames = plan.original().is_empty() || body.inspects_source_body();
        let decoders = if plan.original().is_empty() || !body.inspects_source_body() {
            DecoderStack::default()
        } else {
            DecoderStack::new(&plan, limits, decoder_options)?
        };
        let encoders = match output {
            ContentOutput::Identity => EncoderStack::default(),
            ContentOutput::PreserveOriginal => EncoderStack::new(&plan, limits)?,
        };
        let hook_headers = plan.headers_for_decoded_hooks(source_headers);
        let output_headers = plan.headers_for_output(&hook_headers, ContentLength::Streaming);
        body.set_head_headers(hook_headers.clone());

        Ok(Self {
            optional_input: body.optional_message_limit().map(BoundedBodyBuffer::new),
            original_headers: body
                .optional_message_limit()
                .map(|_| source_headers.clone()),
            forwarding_original: false,
            initial_output: Vec::new(),
            initial_input: (0, false),
            buffered_output: None,
            body,
            plan: Some(plan),
            decoders,
            encoders,
            budget: ContentBudget::new(limits),
            hook_headers,
            output_headers,
            decoded_source_frames,
            terminal: false,
        })
    }

    fn direct(body: BodyPipeline, source_headers: &HeaderBlock, limits: ContentLimits) -> Self {
        Self {
            optional_input: None,
            original_headers: None,
            forwarding_original: false,
            initial_output: Vec::new(),
            initial_input: (0, false),
            buffered_output: None,
            body,
            plan: None,
            decoders: DecoderStack::default(),
            encoders: EncoderStack::default(),
            budget: ContentBudget::new(limits),
            hook_headers: source_headers.clone(),
            output_headers: source_headers.clone(),
            decoded_source_frames: false,
            terminal: false,
        }
    }

    /// Head fields presented alongside body events.
    pub const fn hook_headers(&self) -> &HeaderBlock {
        &self.hook_headers
    }

    /// Streaming output head fields, repaired before head commitment.
    pub const fn output_headers(&self) -> &HeaderBlock {
        &self.output_headers
    }

    /// Whether message hooks require completion before headers can be sent.
    pub const fn buffers_head(&self) -> bool {
        self.body.buffers_head()
    }

    /// Resolves any pending header-only decisions before the head can be committed.
    ///
    /// # Errors
    /// Returns a hook execution failure or rejected decision.
    pub async fn resolve_head_fallbacks(&mut self) -> Result<(), ContentPipelineError> {
        if self.body.resolve_head_fallbacks().await?
            && let Some(head) = self.body.head()
        {
            self.output_headers = self
                .plan
                .as_ref()
                .filter(|_| !self.forwarding_original)
                .map_or_else(
                    || head.headers().clone(),
                    |plan| plan.headers_for_output(head.headers(), ContentLength::Streaming),
                );
        }
        Ok(())
    }

    /// Whether initial or complete body inspection still holds message headers.
    pub fn head_pending(&self) -> bool {
        self.body.head_pending()
    }

    /// Applies a transport's complete-message bound before reading the first frame.
    pub fn limit_optional_input(&mut self, transport_limit: usize) -> bool {
        if let Some(input) = &mut self.optional_input {
            debug_assert!(input.is_empty());
            *input = BoundedBodyBuffer::new(input.limit().min(transport_limit));
        }
        self.body.only_optional_head_buffers()
    }

    /// Whether the source and all hooks completed before the transport pump began.
    pub const fn has_buffered_output(&self) -> bool {
        self.buffered_output.is_some()
    }

    /// Final encoded frames when the complete output is available before head commitment.
    pub fn completed_output(&self) -> Option<&[BodyFrame]> {
        self.buffered_output.as_deref()
    }

    /// Current message head; output headers are exposed separately after codec repair.
    pub fn head(&self) -> Option<&transmog_core::intercept::BufferedHead> {
        self.body.head()
    }

    /// Retains already-processed bounded output for the existing stream pump.
    /// The source must have been fully consumed and this pipeline completed.
    ///
    /// # Panics
    /// Panics if processing is unfinished or retained output has not been consumed.
    pub fn retain_completed_output(&mut self, frames: Vec<BodyFrame>) {
        assert!(self.terminal && self.buffered_output.is_none());
        self.buffered_output = Some(frames);
    }

    /// Retains bounded initial output and source accounting until headers are released.
    pub fn retain_initial_output(
        &mut self,
        frames: Vec<BodyFrame>,
        input_bytes: usize,
        trailers: bool,
    ) {
        self.initial_output = frames;
        self.initial_input = (input_bytes, trailers);
    }

    /// Takes prepared initial frames and the input accounting carried into the stream pump.
    pub fn take_initial_output(&mut self) -> (Vec<BodyFrame>, usize, bool) {
        let (bytes, trailers) = std::mem::take(&mut self.initial_input);
        (std::mem::take(&mut self.initial_output), bytes, trailers)
    }

    /// Stops body processing and suppresses prepared output when the response forbids a body.
    pub fn discard_completed_output(&mut self) {
        self.initial_output.clear();
        self.buffered_output = Some(Vec::new());
        self.terminal = true;
    }

    /// Final aggregate representation after optional-policy resolution.
    pub const fn representation(&self) -> BodyRepresentation {
        self.body.representation()
    }

    /// Whether body bytes or representation metadata can change.
    pub fn modifies_body(&self) -> bool {
        !self.forwarding_original
            && (self.body.modifies_body()
                || self
                    .plan
                    .as_ref()
                    .is_some_and(ContentPlan::transforms_representation))
    }

    /// Processes one canonical source frame.
    ///
    /// # Errors
    ///
    /// Fails closed on invalid sequencing, coding, resource limits, hook
    /// failures, or use after a terminal result.
    pub async fn process(
        &mut self,
        frame: BodyFrame,
    ) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        self.ensure_active()?;
        self.resolve_head_fallbacks().await?;
        if self.forwarding_original {
            return Ok(vec![frame]);
        }
        if let Some(input) = &mut self.optional_input {
            match input.push(frame.clone()) {
                Ok(()) => return Ok(Vec::new()),
                Err(transmog_core::BodyLimitError::LimitExceeded { .. }) => {
                    let mut frames = self.take_original_frames();
                    self.body.decline_optional_message(true);
                    self.restore_original(false);
                    self.resolve_head_fallbacks().await?;
                    frames.push(frame);
                    return Ok(frames);
                }
                Err(error) => return Err(BodyPipelineError::InvalidSequence(error).into()),
            }
        }
        self.process_coded(frame).await
    }

    async fn process_coded(
        &mut self,
        frame: BodyFrame,
    ) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        if self.plan.is_some()
            && let BodyFrame::Data(bytes) = &frame
        {
            self.budget.record_encoded(bytes.len())?;
        }
        let result = self.process_inner(frame).await;
        if let Some(head) = self.body.head() {
            self.output_headers = self.plan.as_ref().map_or_else(
                || head.headers().clone(),
                |plan| plan.headers_for_output(head.headers(), ContentLength::Streaming),
            );
        }
        if result.is_err() {
            self.terminal = true;
        }
        result
    }

    /// Completes every decoder, hook stage, and encoder in dependency order.
    ///
    /// # Errors
    ///
    /// Fails closed on truncation, invalid sequencing, resource limits, hook
    /// failures, or repeated completion.
    pub async fn finish(&mut self) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        if let Some(frames) = self.buffered_output.take() {
            return Ok(frames);
        }
        self.ensure_active()?;
        self.resolve_head_fallbacks().await?;
        if self.forwarding_original {
            self.terminal = true;
            return Ok(Vec::new());
        }
        if self.optional_input.is_some() {
            let original = self.take_original_frames();
            let result = self.finish_optional(&original).await;
            self.terminal = true;
            match result {
                Ok(_) if self.body.forwarded_original() => {
                    self.restore_original(true);
                    return Ok(original);
                }
                Ok(frames) => return Ok(frames),
                Err(error)
                    if !error
                        .optional_input_failure()
                        .is_some_and(|overflow| self.body.decline_optional_message(overflow)) =>
                {
                    return Err(error);
                }
                Err(_) => {}
            }
            self.restore_original(false);
            self.resolve_head_fallbacks().await?;
            return Ok(original);
        }
        self.finish_coded().await
    }

    fn take_original_frames(&mut self) -> Vec<BodyFrame> {
        self.optional_input
            .take()
            .expect("optional input active")
            .into_frames()
    }

    fn restore_original(&mut self, preserve_header_edits: bool) {
        self.forwarding_original = true;
        let source = self
            .original_headers
            .take()
            .expect("optional source headers");
        self.output_headers = if let Some(head) = self.body.head().filter(|_| preserve_header_edits)
        {
            if self.body.forwarded_original_with_wire_head() {
                head.headers().clone()
            } else {
                restore_representation_headers(&source, head.headers(), self.plan.is_some())
            }
        } else {
            source
        };
        self.body.set_head_headers(self.output_headers.clone());
    }

    async fn finish_optional(
        &mut self,
        original: &[BodyFrame],
    ) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        let mut frames = Vec::new();
        for frame in original {
            if let BodyFrame::Data(bytes) = frame {
                for offset in (0..bytes.len()).step_by(32 * 1024) {
                    let part = bytes.slice(offset..(offset + 32 * 1024).min(bytes.len()));
                    frames.extend(self.process_coded(BodyFrame::Data(part)).await?);
                }
            } else {
                frames.extend(self.process_coded(frame.clone()).await?);
            }
        }
        frames.extend(self.finish_coded().await?);
        Ok(frames)
    }

    async fn finish_coded(&mut self) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        self.terminal = true;

        let decoded = {
            let _timing = (!self.decoders.is_empty())
                .then(|| self.body.measure_work("decode", "Content decoding"))
                .flatten();
            self.decoders.finish().await
        };
        let mut output = self.accept_decoded_input(decoded).await?;
        let body_output = self.body.finish().await?;
        if self.body.forwarded_original() {
            return Ok(Vec::new());
        }
        if let Some(head) = self.body.head() {
            self.output_headers = match &self.plan {
                // Only this editor has seen the final body. Its input head
                // already omitted the origin's representation validators.
                Some(plan) if self.original_headers.is_some() => {
                    let partial_response = matches!(
                        head,
                        transmog_core::intercept::BufferedHead::Response(response)
                            if response.status == 206 && !multipart_byte_ranges(&response.headers)
                    );
                    plan.headers_after_message_edit(
                        head.headers(),
                        ContentLength::Streaming,
                        partial_response,
                    )
                }
                Some(plan) => plan.headers_for_output(head.headers(), ContentLength::Streaming),
                None => head.headers().clone(),
            };
        }
        output.extend(self.process_hook_output(body_output).await?);
        let encoded = {
            let _timing = (!self.encoders.0.is_empty())
                .then(|| self.body.measure_work("encode", "Content encoding"))
                .flatten();
            self.encoders.finish().await?
        };
        output.extend(self.record_output(encoded)?);
        Ok(output)
    }

    async fn process_inner(
        &mut self,
        frame: BodyFrame,
    ) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        let decoded = if self.decoders.is_empty() {
            if !self.decoded_source_frames {
                return self.process_hook_input(vec![frame], false).await;
            }
            Ok(vec![frame])
        } else {
            let _timing = self.body.measure_work("decode", "Content decoding");
            self.decoders.process(frame).await
        };
        self.accept_decoded_input(decoded).await
    }

    async fn accept_decoded_input(
        &mut self,
        decoded: Result<Vec<BodyFrame>, ContentCodecError>,
    ) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        let frames = decoded
            .map_err(ContentPipelineError::from)
            .and_then(|frames| {
                for frame in &frames {
                    if let BodyFrame::Data(bytes) = frame {
                        self.budget.record_decoded(bytes.len())?;
                    }
                }
                Ok(frames)
            });
        match frames {
            Ok(frames) => self.process_hook_input(frames, true).await,
            Err(error)
                if error.optional_input_failure().is_some_and(|overflow| {
                    self.body
                        .decline_optional_source_before_replacement(overflow)
                }) =>
            {
                self.decoders = DecoderStack::default();
                self.decoded_source_frames = false;
                self.resolve_head_fallbacks().await?;
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        }
    }

    async fn process_hook_input(
        &mut self,
        frames: Vec<BodyFrame>,
        decoded: bool,
    ) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        let mut output = Vec::new();
        for mut frame in frames {
            if decoded {
                self.repair_trailers(&mut frame);
            }
            output.extend(self.body.process(frame).await?);
        }
        self.process_hook_output(output).await
    }

    async fn process_hook_output(
        &mut self,
        mut frames: Vec<BodyFrame>,
    ) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        if self.plan.is_some() {
            for frame in &mut frames {
                self.repair_trailers(frame);
            }
        }
        let encoded = {
            let _timing = (!self.encoders.0.is_empty())
                .then(|| self.body.measure_work("encode", "Content encoding"))
                .flatten();
            self.encoders.process(frames).await?
        };
        self.record_output(encoded)
    }

    fn repair_trailers(&self, frame: &mut BodyFrame) {
        let (Some(plan), BodyFrame::Trailers(trailers)) = (&self.plan, frame) else {
            return;
        };
        *trailers = plan.repaired_trailers(trailers);
    }

    fn record_output(
        &mut self,
        frames: Vec<BodyFrame>,
    ) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        if self.plan.is_some() {
            for frame in &frames {
                if let BodyFrame::Data(bytes) = frame {
                    self.budget.record_output(bytes.len())?;
                }
            }
        }
        Ok(frames)
    }

    fn ensure_active(&self) -> Result<(), ContentPipelineError> {
        if self.terminal {
            Err(ContentPipelineError::AlreadyFinished)
        } else {
            Ok(())
        }
    }
}

fn multipart_byte_ranges(headers: &HeaderBlock) -> bool {
    let mut content_types = headers.values("content-type");
    content_types.next().is_some_and(|value| {
        value
            .split(|byte| *byte == b';')
            .next()
            .is_some_and(|media| {
                media
                    .trim_ascii()
                    .eq_ignore_ascii_case(b"multipart/byteranges")
            })
    }) && content_types.next().is_none()
}

#[derive(Debug, Default)]
struct DecoderStack(Vec<ContentDecoder>);

impl DecoderStack {
    fn new(
        plan: &ContentPlan,
        limits: ContentLimits,
        options: ContentDecoderOptions,
    ) -> Result<Self, ContentCodecError> {
        plan.original()
            .decode_order()
            .map(|coding| ContentDecoder::with_options(coding, limits, options))
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    async fn process(&mut self, frame: BodyFrame) -> Result<Vec<BodyFrame>, ContentCodecError> {
        self.process_from(0, vec![frame]).await
    }

    async fn finish(&mut self) -> Result<Vec<BodyFrame>, ContentCodecError> {
        let mut output = Vec::new();
        for index in 0..self.0.len() {
            let frames = self.0[index].finish().await?;
            output.extend(self.process_from(index + 1, frames).await?);
        }
        Ok(output)
    }

    async fn process_from(
        &mut self,
        start: usize,
        mut frames: Vec<BodyFrame>,
    ) -> Result<Vec<BodyFrame>, ContentCodecError> {
        for decoder in &mut self.0[start..] {
            let mut output = Vec::new();
            for frame in frames {
                output.extend(decoder.on_frame(frame).await?);
            }
            frames = output;
        }
        Ok(frames)
    }
}

#[derive(Debug, Default)]
struct EncoderStack(Vec<ContentEncoder>);

impl EncoderStack {
    fn new(plan: &ContentPlan, limits: ContentLimits) -> Result<Self, ContentCodecError> {
        plan.original()
            .encode_order()
            .map(|coding| ContentEncoder::new(coding, limits))
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
    }

    async fn process(
        &mut self,
        frames: Vec<BodyFrame>,
    ) -> Result<Vec<BodyFrame>, ContentCodecError> {
        self.process_from(0, frames).await
    }

    async fn finish(&mut self) -> Result<Vec<BodyFrame>, ContentCodecError> {
        let mut output = Vec::new();
        for index in 0..self.0.len() {
            let frames = self.0[index].finish().await?;
            output.extend(self.process_from(index + 1, frames).await?);
        }
        Ok(output)
    }

    async fn process_from(
        &mut self,
        start: usize,
        mut frames: Vec<BodyFrame>,
    ) -> Result<Vec<BodyFrame>, ContentCodecError> {
        for encoder in &mut self.0[start..] {
            let mut output = Vec::new();
            for frame in frames {
                output.extend(encoder.on_frame(frame).await?);
            }
            frames = output;
        }
        Ok(frames)
    }
}

/// Failure constructing or running a content-aware body pipeline.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ContentPipelineError {
    /// A required semantic hook encountered a coded body while decoding was disabled.
    #[error("content decoding is disabled but a hook requires decoded bytes")]
    DecodingDisabled,
    /// Selected body plans had an invalid representation policy.
    #[error(transparent)]
    Representation(#[from] BodyRepresentationError),
    /// The content-coding header was malformed, unsupported, or too deep.
    #[error(transparent)]
    Coding(#[from] ContentCodingError),
    /// A codec rejected data or configuration.
    #[error(transparent)]
    Codec(#[from] ContentCodecError),
    /// Hooks v2 planning or body processing failed.
    #[error(transparent)]
    Body(#[from] BodyPipelineError),
    /// A whole-pipeline content budget was exceeded.
    #[error(transparent)]
    Limit(#[from] ContentLimitError),
    /// The content pipeline was used after completion or failure.
    #[error("content body pipeline is already terminal")]
    AlreadyFinished,
}

impl ContentPipelineError {
    // Only failures to inspect the input can release an optional pause. A
    // failed operator decision, cancellation or malformed frame order must propagate.
    fn optional_input_failure(&self) -> Option<bool> {
        match self {
            Self::Limit(_)
            | Self::Codec(ContentCodecError::Limit(_))
            | Self::Body(BodyPipelineError::InvalidSequence(
                transmog_core::BodyLimitError::LimitExceeded { .. },
            )) => Some(true),
            Self::Codec(
                ContentCodecError::InvalidData { .. }
                | ContentCodecError::Truncated { .. }
                | ContentCodecError::Timeout { .. }
                | ContentCodecError::Codec { .. }
                | ContentCodecError::ResourceExhausted { .. },
            ) => Some(false),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroUsize,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use bytes::Bytes;
    use transmog_core::{
        ConnectionId, HeaderField, HttpLegVersion, RequestHead, SessionId, SessionMetadata,
        StreamId, Target,
        intercept::{
            BodyFilter, BodyHookError, BodyPipelineLimits, BodyPlan, BoxBodyFuture, BoxHookFuture,
            BufferedBody, BufferedBodyHandler, ExchangeInterceptor, ExchangeMetadata,
            HookInitError, HookLimits, InterceptorChainFactory, InterceptorFactory,
            InterceptorRegistration, InterceptorRequirement, RequestBodyAction, RequestBodyEvent,
            RequestHeadOutcome,
        },
    };

    use super::*;
    use crate::{ContentCoding, ContentWorkLimits};

    #[derive(Clone)]
    enum TestPlan {
        PassThrough,
        RawPrefix,
        DecodedPrefix,
        OptionalPrefix(Arc<AtomicUsize>),
        OptionalMessage(NonZeroUsize, Arc<AtomicUsize>),
        OptionalHeadEdit(Vec<HeaderField>),
        Replace(Bytes),
    }

    struct TestFactory(TestPlan);

    impl InterceptorFactory for TestFactory {
        fn create(
            &self,
            _metadata: &ExchangeMetadata,
        ) -> Result<Arc<dyn ExchangeInterceptor>, HookInitError> {
            Ok(Arc::new(TestInterceptor(self.0.clone())))
        }
    }

    struct TestInterceptor(TestPlan);

    impl ExchangeInterceptor for TestInterceptor {
        fn on_request_body(
            &self,
            _event: RequestBodyEvent,
        ) -> BoxHookFuture<'_, RequestBodyAction> {
            let action = match &self.0 {
                TestPlan::PassThrough => RequestBodyAction::pass_through(),
                TestPlan::RawPrefix => {
                    RequestBodyAction::raw(BodyPlan::Transform(Box::new(PrefixOnce::default())))
                }
                TestPlan::DecodedPrefix => {
                    RequestBodyAction::decoded(BodyPlan::Transform(Box::new(PrefixOnce::default())))
                }
                TestPlan::OptionalPrefix(calls) => RequestBodyAction::decoded_if_supported(
                    BodyPlan::Transform(Box::new(PrefixOnce {
                        seen: false,
                        calls: Some(Arc::clone(calls)),
                    })),
                ),
                TestPlan::OptionalMessage(limit, calls) => {
                    RequestBodyAction::decoded_if_supported(BodyPlan::Buffer {
                        limit: *limit,
                        handler: Box::new(ContinueMessage(Arc::clone(calls))),
                    })
                }
                TestPlan::OptionalHeadEdit(fields) => {
                    RequestBodyAction::decoded_if_supported(BodyPlan::Buffer {
                        limit: NonZeroUsize::new(1024).unwrap(),
                        handler: Box::new(EditMessageHead(fields.clone())),
                    })
                }
                TestPlan::Replace(bytes) => RequestBodyAction::decoded(BodyPlan::Replace(
                    BufferedBody::try_new(bytes.len(), bytes.clone(), None).unwrap(),
                )),
            };
            Box::pin(async move { action })
        }
    }

    struct ContinueMessage(Arc<AtomicUsize>);

    impl BufferedBodyHandler for ContinueMessage {
        fn edits_head(&self) -> bool {
            true
        }
        fn skip_on_overflow(&self) -> bool {
            true
        }

        fn on_body(
            &mut self,
            body: BufferedBody,
        ) -> BoxBodyFuture<'_, Result<BufferedBody, BodyHookError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(body) })
        }
    }

    struct EditMessageHead(Vec<HeaderField>);

    impl BufferedBodyHandler for EditMessageHead {
        fn edits_head(&self) -> bool {
            true
        }

        fn skip_on_overflow(&self) -> bool {
            true
        }

        fn on_body(
            &mut self,
            body: BufferedBody,
        ) -> BoxBodyFuture<'_, Result<BufferedBody, BodyHookError>> {
            let mut head = body.head().unwrap().clone();
            let mut headers = head.headers().clone();
            for field in std::mem::take(&mut self.0) {
                headers.push(field);
            }
            head.set_headers(headers);
            Box::pin(async move { Ok(body.with_head(head)) })
        }
    }

    #[derive(Default)]
    struct PrefixOnce {
        seen: bool,
        calls: Option<Arc<AtomicUsize>>,
    }

    impl BodyFilter for PrefixOnce {
        fn on_frame(
            &mut self,
            frame: BodyFrame,
        ) -> BoxBodyFuture<'_, Result<Vec<BodyFrame>, BodyHookError>> {
            if let Some(calls) = &self.calls {
                calls.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async move {
                match frame {
                    BodyFrame::Data(bytes) if !bytes.is_empty() && !self.seen => {
                        self.seen = true;
                        let mut output = Vec::with_capacity(bytes.len() + 1);
                        output.push(b'x');
                        output.extend_from_slice(&bytes);
                        Ok(vec![BodyFrame::Data(Bytes::from(output))])
                    }
                    frame => Ok(vec![frame]),
                }
            })
        }
    }

    fn metadata() -> ExchangeMetadata {
        ExchangeMetadata::from_session(
            &SessionMetadata {
                session_id: SessionId(1),
                downstream_connection_id: ConnectionId(2),
                stream_id: StreamId(3),
                client_addr: "127.0.0.1:1000".parse().unwrap(),
                client_identity: transmog_core::ClientIdentity::default(),
                proxy_addr: "127.0.0.1:2000".parse().unwrap(),
                ingress_version: HttpLegVersion::Http2,
                egress_version: None,
            },
            Target {
                scheme: "https".to_owned(),
                authority: "example.test".to_owned(),
                host: "example.test".to_owned(),
                port: 443,
                path: "/".to_owned(),
                query: None,
            },
        )
    }

    fn request(headers: HeaderBlock) -> RequestHead {
        RequestHead {
            method: "POST".to_owned(),
            target: metadata().original_target.as_target().clone(),
            headers,
            source_version: HttpLegVersion::Http2,
        }
    }

    async fn body_pipeline(headers: HeaderBlock, plan: TestPlan) -> BodyPipeline {
        body_pipeline_with_plans(headers, vec![plan]).await
    }

    async fn body_pipeline_with_plans(headers: HeaderBlock, plans: Vec<TestPlan>) -> BodyPipeline {
        let factory = InterceptorChainFactory::new(
            plans
                .into_iter()
                .enumerate()
                .map(|(index, plan)| {
                    InterceptorRegistration::new(
                        format!("content-test-{index}"),
                        Arc::new(TestFactory(plan)),
                        InterceptorRequirement::Required,
                    )
                })
                .collect(),
            HookLimits::default(),
        );
        let mut chain = factory.create_exchange(metadata()).unwrap();
        let request = request(headers);
        let RequestHeadOutcome::Continue { head, .. } = chain.request_head(request).await.unwrap()
        else {
            panic!("test interceptor unexpectedly terminated at request head");
        };
        chain
            .request_body_pipeline(&head, BodyPipelineLimits::default())
            .await
            .unwrap()
    }

    fn headers(coding: &str) -> HeaderBlock {
        HeaderBlock::from_fields(vec![
            HeaderField::try_new("content-encoding", coding).unwrap(),
            HeaderField::try_new("content-length", "123").unwrap(),
            HeaderField::try_new("etag", "\"old\"").unwrap(),
            HeaderField::try_new("x-preserved", "yes").unwrap(),
        ])
    }

    async fn encode_layer(coding: ContentCoding, input: &[u8]) -> Vec<u8> {
        let mut encoder = ContentEncoder::new(coding, ContentLimits::default()).unwrap();
        let mut frames = encoder
            .on_frame(BodyFrame::Data(Bytes::copy_from_slice(input)))
            .await
            .unwrap();
        frames.extend(encoder.finish().await.unwrap());
        data(frames)
    }

    async fn decode_layer(coding: ContentCoding, input: &[u8]) -> Vec<u8> {
        let mut decoder = ContentDecoder::new(coding, ContentLimits::default()).unwrap();
        let mut frames = decoder
            .on_frame(BodyFrame::Data(Bytes::copy_from_slice(input)))
            .await
            .unwrap();
        frames.extend(decoder.finish().await.unwrap());
        data(frames)
    }

    fn data(frames: Vec<BodyFrame>) -> Vec<u8> {
        frames
            .into_iter()
            .filter_map(|frame| match frame {
                BodyFrame::Data(bytes) => Some(bytes),
                BodyFrame::Trailers(_) => None,
            })
            .flatten()
            .collect()
    }

    async fn drive(
        pipeline: &mut ContentBodyPipeline,
        frames: Vec<BodyFrame>,
    ) -> Result<Vec<BodyFrame>, ContentPipelineError> {
        let mut output = Vec::new();
        for frame in frames {
            output.extend(pipeline.process(frame).await?);
        }
        output.extend(pipeline.finish().await?);
        Ok(output)
    }

    #[tokio::test]
    async fn decoded_multilayer_pipeline_uses_reverse_decode_and_forward_encode_order() {
        let gzip = encode_layer(ContentCoding::Gzip, b"hello").await;
        let encoded = encode_layer(ContentCoding::Brotli, &gzip).await;
        let source_headers = headers("gzip, br");
        let body = body_pipeline(source_headers.clone(), TestPlan::DecodedPrefix).await;
        let mut pipeline = ContentBodyPipeline::new(
            body,
            &source_headers,
            ContentOutput::PreserveOriginal,
            ContentLimits::default(),
            ContentDecoderOptions::default(),
        )
        .unwrap();

        assert!(
            pipeline
                .hook_headers()
                .values("content-encoding")
                .next()
                .is_none()
        );
        assert!(pipeline.hook_headers().values("etag").next().is_none());
        assert_eq!(
            pipeline
                .output_headers()
                .values("content-encoding")
                .collect::<Vec<_>>(),
            [b"gzip, br".as_slice()]
        );

        let trailers = HeaderBlock::from_fields(vec![
            HeaderField::try_new("content-digest", "sha-256=:stale:").unwrap(),
            HeaderField::try_new("x-trailer", "kept").unwrap(),
        ]);
        let mut input = encoded
            .chunks(1)
            .map(|chunk| BodyFrame::Data(Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>();
        input.push(BodyFrame::Trailers(trailers));
        let output = drive(&mut pipeline, input).await.unwrap();

        let final_trailers = output
            .iter()
            .find_map(|frame| match frame {
                BodyFrame::Trailers(trailers) => Some(trailers),
                BodyFrame::Data(_) => None,
            })
            .unwrap();
        assert!(final_trailers.values("content-digest").next().is_none());
        assert_eq!(
            final_trailers.values("x-trailer").collect::<Vec<_>>(),
            [b"kept".as_slice()]
        );

        let output = data(output);
        let brotli_decoded = decode_layer(ContentCoding::Brotli, &output).await;
        let decoded = decode_layer(ContentCoding::Gzip, &brotli_decoded).await;
        assert_eq!(decoded, b"xhello");
    }

    #[tokio::test]
    async fn neutral_pipeline_preserves_headers_frames_and_boundaries() {
        let source_headers = headers("gzip");
        let body = body_pipeline(source_headers.clone(), TestPlan::PassThrough).await;
        let mut pipeline = ContentBodyPipeline::new(
            body,
            &source_headers,
            ContentOutput::Identity,
            ContentLimits::default(),
            ContentDecoderOptions::default(),
        )
        .unwrap();
        let trailers = HeaderBlock::from_fields(vec![
            HeaderField::try_new("content-digest", "unchanged").unwrap(),
        ]);
        let input = vec![
            BodyFrame::Data(Bytes::from_static(b"first")),
            BodyFrame::Data(Bytes::from_static(b"second")),
            BodyFrame::Trailers(trailers),
        ];
        let output = drive(&mut pipeline, input.clone()).await.unwrap();
        assert_eq!(output, input);
        assert_eq!(pipeline.hook_headers(), &source_headers);
        assert_eq!(pipeline.output_headers(), &source_headers);
        assert!(!pipeline.modifies_body());
    }

    #[tokio::test]
    async fn raw_pipeline_never_invokes_codecs_and_repairs_stale_output_metadata() {
        let source_headers = headers("gzip");
        let body = body_pipeline(source_headers.clone(), TestPlan::RawPrefix).await;
        let mut pipeline = ContentBodyPipeline::new(
            body,
            &source_headers,
            ContentOutput::Identity,
            ContentLimits::default(),
            ContentDecoderOptions::default(),
        )
        .unwrap();
        let output = drive(
            &mut pipeline,
            vec![BodyFrame::Data(Bytes::from_static(b"not-valid-gzip"))],
        )
        .await
        .unwrap();
        assert_eq!(data(output), b"xnot-valid-gzip");
        assert_eq!(
            pipeline
                .output_headers()
                .values("content-encoding")
                .collect::<Vec<_>>(),
            [b"gzip".as_slice()]
        );
        assert!(
            pipeline
                .output_headers()
                .values("content-length")
                .next()
                .is_none()
        );
        assert!(pipeline.output_headers().values("etag").next().is_none());
    }

    #[tokio::test]
    async fn optional_continue_preserves_encoded_bytes_and_skips_oversize_or_corrupt_input() {
        let encoded = encode_layer(ContentCoding::Gzip, &[b'a'; 4096]).await;
        for (wire, limit, expected_calls) in [
            (encoded.as_slice(), 8192, 1),
            (encoded.as_slice(), 128, 0),
            (encoded.as_slice(), 8, 0),
            (&b"undecodable"[..], 128, 0),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let source = headers("gzip");
            let body = body_pipeline(
                source.clone(),
                TestPlan::OptionalMessage(NonZeroUsize::new(limit).unwrap(), Arc::clone(&calls)),
            )
            .await;
            let mut pipeline = ContentBodyPipeline::new(
                body,
                &source,
                ContentOutput::PreserveOriginal,
                ContentLimits::default(),
                ContentDecoderOptions::default(),
            )
            .unwrap();
            let trailers =
                HeaderBlock::from_fields(vec![HeaderField::try_new("x-end", "yes").unwrap()]);
            let mut input: Vec<_> = wire
                .chunks(4)
                .map(|p| BodyFrame::Data(Bytes::copy_from_slice(p)))
                .collect();
            input.push(BodyFrame::Trailers(trailers.clone()));
            let forwarded = drive(&mut pipeline, input).await.unwrap();
            assert_eq!(forwarded.last(), Some(&BodyFrame::Trailers(trailers)));
            assert_eq!(data(forwarded), wire);
            assert_eq!(pipeline.output_headers(), &source);
            assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
        }
    }

    #[tokio::test]
    async fn optional_head_edit_preserves_coded_bytes_and_merges_representation_headers() {
        let encoded = encode_layer(ContentCoding::Gzip, b"unchanged").await;
        let mut source = headers("GZip");
        source.replace_all(
            HeaderField::try_new("Content-Length", encoded.len().to_string()).unwrap(),
        );
        source.push(HeaderField::try_new("Accept-Ranges", "bytes").unwrap());
        let edit = vec![
            HeaderField::try_new("ETag", "\"edited\"").unwrap(),
            HeaderField::try_new("x-added", "yes").unwrap(),
        ];
        let body = body_pipeline(source.clone(), TestPlan::OptionalHeadEdit(edit.clone())).await;
        let mut pipeline = ContentBodyPipeline::new(
            body,
            &source,
            ContentOutput::PreserveOriginal,
            ContentLimits::default(),
            ContentDecoderOptions::default(),
        )
        .unwrap();
        let mut input = encoded
            .chunks(4)
            .map(|chunk| BodyFrame::Data(Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>();
        let trailers = BodyFrame::Trailers(HeaderBlock::from_fields(vec![
            HeaderField::try_new("x-end", "yes").unwrap(),
        ]));
        input.push(trailers.clone());
        let output = drive(&mut pipeline, input).await.unwrap();
        assert_eq!(output.last(), Some(&trailers));
        assert_eq!(data(output), encoded);
        assert!(!pipeline.modifies_body());

        source.remove_all("etag");
        for field in edit {
            source.push(field);
        }
        assert_eq!(pipeline.output_headers(), &source);
        assert_eq!(pipeline.head().unwrap().headers(), &source);
    }

    #[tokio::test]
    async fn unsupported_coding_declines_optional_but_rejects_required_decoding() {
        let source_headers = headers("compress");
        let calls = Arc::new(AtomicUsize::new(0));
        let body = body_pipeline(
            source_headers.clone(),
            TestPlan::OptionalPrefix(Arc::clone(&calls)),
        )
        .await;
        let mut pipeline = ContentBodyPipeline::new(
            body,
            &source_headers,
            ContentOutput::Identity,
            ContentLimits::default(),
            ContentDecoderOptions::default(),
        )
        .unwrap();
        let input = vec![BodyFrame::Data(Bytes::from_static(b"opaque"))];
        assert_eq!(drive(&mut pipeline, input.clone()).await.unwrap(), input);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(pipeline.output_headers(), &source_headers);

        let required = body_pipeline(source_headers.clone(), TestPlan::DecodedPrefix).await;
        assert!(matches!(
            ContentBodyPipeline::new(
                required,
                &source_headers,
                ContentOutput::Identity,
                ContentLimits::default(),
                ContentDecoderOptions::default(),
            ),
            Err(ContentPipelineError::Coding(
                ContentCodingError::Unsupported(_)
            ))
        ));

        let malformed_headers = headers("gzip,,br");
        let malformed = body_pipeline(
            malformed_headers.clone(),
            TestPlan::OptionalPrefix(Arc::clone(&calls)),
        )
        .await;
        assert!(matches!(
            ContentBodyPipeline::new(
                malformed,
                &malformed_headers,
                ContentOutput::Identity,
                ContentLimits::default(),
                ContentDecoderOptions::default(),
            ),
            Err(ContentPipelineError::Coding(
                ContentCodingError::EmptyElement
            ))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn disabled_policy_is_explicit_for_coded_and_identity_bodies() {
        let coded_headers = headers("gzip");
        let required = body_pipeline(coded_headers.clone(), TestPlan::DecodedPrefix).await;
        assert!(matches!(
            ContentBodyPipeline::from_policy(required, &coded_headers, ContentPolicy::disabled()),
            Err(ContentPipelineError::DecodingDisabled)
        ));

        let calls = Arc::new(AtomicUsize::new(0));
        let optional = body_pipeline(
            coded_headers.clone(),
            TestPlan::OptionalPrefix(Arc::clone(&calls)),
        )
        .await;
        let mut optional =
            ContentBodyPipeline::from_policy(optional, &coded_headers, ContentPolicy::disabled())
                .unwrap();
        let opaque = vec![BodyFrame::Data(Bytes::from_static(b"opaque"))];
        assert_eq!(drive(&mut optional, opaque.clone()).await.unwrap(), opaque);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let identity_headers = HeaderBlock::new();
        let identity = body_pipeline(identity_headers.clone(), TestPlan::DecodedPrefix).await;
        let mut identity = ContentBodyPipeline::from_policy(
            identity,
            &identity_headers,
            ContentPolicy::disabled(),
        )
        .unwrap();
        let output = drive(
            &mut identity,
            vec![BodyFrame::Data(Bytes::from_static(b"identity"))],
        )
        .await
        .unwrap();
        assert_eq!(data(output), b"xidentity");
    }

    #[tokio::test]
    async fn inspect_to_identity_policy_removes_coding_after_decoded_hooks() {
        let source_headers = headers("gzip");
        let encoded = encode_layer(ContentCoding::Gzip, b"identity-output").await;
        let body = body_pipeline(source_headers.clone(), TestPlan::DecodedPrefix).await;
        let mut pipeline = ContentBodyPipeline::from_policy(
            body,
            &source_headers,
            ContentPolicy::inspect_to_identity(ContentLimits::default()),
        )
        .unwrap();

        assert!(
            pipeline
                .output_headers()
                .values("content-encoding")
                .next()
                .is_none()
        );
        let output = drive(&mut pipeline, vec![BodyFrame::Data(Bytes::from(encoded))])
            .await
            .unwrap();
        assert_eq!(data(output), b"xidentity-output");
    }

    #[tokio::test]
    async fn replacement_drains_corrupt_encoded_input_without_decoding_it() {
        let source_headers = headers("gzip");
        let body = body_pipeline(
            source_headers.clone(),
            TestPlan::Replace(Bytes::from_static(b"replacement")),
        )
        .await;
        assert!(!body.inspects_source_body());
        let mut pipeline = ContentBodyPipeline::new(
            body,
            &source_headers,
            ContentOutput::PreserveOriginal,
            ContentLimits::default(),
            ContentDecoderOptions::default(),
        )
        .unwrap();
        let output = drive(
            &mut pipeline,
            vec![BodyFrame::Data(Bytes::from_static(b"not-valid-gzip"))],
        )
        .await
        .unwrap();
        assert_eq!(
            decode_layer(ContentCoding::Gzip, &data(output)).await,
            b"replacement"
        );
    }

    #[tokio::test]
    async fn optional_source_inspection_does_not_prevent_a_selected_replacement() {
        let source_headers = headers("gzip");
        let encoded = encode_layer(ContentCoding::Gzip, &vec![b'a'; 4096]).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let body = body_pipeline_with_plans(
            source_headers.clone(),
            vec![
                TestPlan::OptionalMessage(NonZeroUsize::new(8192).unwrap(), Arc::clone(&calls)),
                TestPlan::Replace(Bytes::from_static(b"replacement")),
            ],
        )
        .await;
        assert!(body.inspects_source_body());
        let limits = ContentLimits::new(
            NonZeroUsize::new(8192).unwrap(),
            NonZeroUsize::new(4095).unwrap(),
            NonZeroUsize::new(8192).unwrap(),
            NonZeroUsize::new(8192).unwrap(),
            NonZeroUsize::new(1000).unwrap(),
            8192,
            NonZeroUsize::new(4).unwrap(),
        );
        let mut pipeline = ContentBodyPipeline::new(
            body,
            &source_headers,
            ContentOutput::PreserveOriginal,
            limits,
            ContentDecoderOptions::default(),
        )
        .unwrap();
        let output = drive(&mut pipeline, vec![BodyFrame::Data(Bytes::from(encoded))])
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            decode_layer(ContentCoding::Gzip, &data(output)).await,
            b"replacement"
        );
    }

    #[tokio::test]
    async fn whole_stack_limits_and_terminal_state_fail_closed() {
        let source_headers = headers("gzip");
        let encoded = encode_layer(ContentCoding::Gzip, &vec![b'a'; 4096]).await;
        let body = body_pipeline(source_headers.clone(), TestPlan::DecodedPrefix).await;
        let limits = ContentLimits::new(
            NonZeroUsize::new(encoded.len()).unwrap(),
            NonZeroUsize::new(4095).unwrap(),
            NonZeroUsize::new(8192).unwrap(),
            NonZeroUsize::new(16 * 1024 * 1024).unwrap(),
            NonZeroUsize::new(1000).unwrap(),
            8192,
            NonZeroUsize::new(4).unwrap(),
        );
        let mut pipeline = ContentBodyPipeline::new(
            body,
            &source_headers,
            ContentOutput::Identity,
            limits,
            ContentDecoderOptions::default(),
        )
        .unwrap();
        assert!(matches!(
            pipeline
                .process(BodyFrame::Data(Bytes::from(encoded)))
                .await,
            Err(ContentPipelineError::Codec(ContentCodecError::Limit(
                ContentLimitError::DecodedBytes { .. },
            )) | ContentPipelineError::Limit(ContentLimitError::DecodedBytes { .. }))
        ));
        assert_eq!(
            pipeline.finish().await.unwrap_err(),
            ContentPipelineError::AlreadyFinished
        );
    }

    #[tokio::test]
    async fn codec_work_timeout_propagates_and_terminates_the_pipeline() {
        let source_headers = headers("gzip");
        let encoded = encode_layer(ContentCoding::Gzip, &vec![b'a'; 64 * 1024]).await;
        let body = body_pipeline(source_headers.clone(), TestPlan::DecodedPrefix).await;
        let work = ContentWorkLimits::new(
            NonZeroUsize::new(1).unwrap(),
            Duration::from_nanos(1),
            Duration::from_nanos(1),
        )
        .unwrap();
        let mut pipeline = ContentBodyPipeline::new(
            body,
            &source_headers,
            ContentOutput::Identity,
            ContentLimits::default().with_work_limits(work),
            ContentDecoderOptions::default(),
        )
        .unwrap();

        assert_eq!(
            pipeline
                .process(BodyFrame::Data(Bytes::from(encoded)))
                .await,
            Err(ContentPipelineError::Codec(ContentCodecError::Timeout {
                coding: ContentCoding::Gzip
            }))
        );
        assert_eq!(
            pipeline.finish().await,
            Err(ContentPipelineError::AlreadyFinished)
        );
    }
}
