use std::{
    collections::BTreeSet,
    num::NonZeroUsize,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use http::{Method, StatusCode, uri::PathAndQuery};
use thiserror::Error;
use transmog_control_model::{
    Boundary, BreakpointInput, BreakpointPhase, Capability, ControlEvent, ControlExchangeId,
    DecisionAction, EventKind, Handshake, HeaderField as ControlHeaderField,
    RequestHead as ControlRequestHead, ResponseHead as ControlResponseHead,
};
use transmog_control_transport::{
    ControlController, ControlProducer, ControllerMessage, HandshakeError, NegotiatedSession,
    PendingDecision, RequestCancellation, TransportConfig, connect,
};
use transmog_core::{
    HeaderBlock, HeaderField, RequestHead, ResponseHead,
    intercept::{
        BodyHookError, BodyPlan, BoxBodyFuture, BoxHookFuture, BufferedBody, BufferedBodyHandler,
        ExchangeFailureKind, ExchangeInterceptor, ExchangeMetadata, HookAbort, HookEffectAction,
        HookInitError, InterceptorFactory, RequestBodyAction, RequestBodyEvent, RequestHeadAction,
        RequestHeadEvent, ResponseBodyAction, ResponseBodyEvent, ResponseHeadAction,
        ResponseHeadEvent,
    },
    observe::{ExchangeBoundary, ObserverEvent, ObserverEventKind},
};

mod live;
pub use live::{LiveBreakpointRules, ResponseFollowStatus, validate_breakpoint_action};

pub use transmog_capture::INTERACTIVE_CONTROL_HOOK_ID;

/// One explicitly enabled interactive breakpoint phase.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ControlPhase {
    /// Request head before routing.
    RequestHead,
    /// Complete decoded request body.
    RequestBody,
    /// Response head before downstream commitment.
    ResponseHead,
    /// Complete decoded response body.
    ResponseBody,
}

/// Breakpoint phases installed for one attached controller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlPolicy {
    /// Exact original-target hosts. Empty retains the caller's explicit unrestricted policy.
    pub hosts: BTreeSet<String>,
    /// Exact phase set in which the controller may affect traffic.
    pub phases: BTreeSet<ControlPhase>,
    /// Complete-body buffer and edit bound for either direction.
    pub body_limit: NonZeroUsize,
}

impl Default for ControlPolicy {
    fn default() -> Self {
        Self {
            hosts: BTreeSet::new(),
            phases: BTreeSet::from([ControlPhase::RequestHead, ControlPhase::ResponseHead]),
            body_limit: NonZeroUsize::new(4 * 1024 * 1024).expect("constant is nonzero"),
        }
    }
}

impl ControlPolicy {
    fn capabilities(&self) -> BTreeSet<Capability> {
        let mut capabilities = BTreeSet::from([Capability::HookEffects]);
        for phase in &self.phases {
            capabilities.insert(match phase {
                ControlPhase::RequestHead => Capability::RequestHead,
                ControlPhase::RequestBody => Capability::RequestBody,
                ControlPhase::ResponseHead => Capability::ResponseHead,
                ControlPhase::ResponseBody => Capability::ResponseBody,
            });
        }
        capabilities
    }

    fn enables(&self, phase: ControlPhase) -> bool {
        self.phases.contains(&phase)
    }
}

/// Monotonic controller publication counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ControlStats {
    /// Lifecycle events accepted by the current controller queue.
    pub events_published: u64,
    /// Lifecycle events dropped because no controller was attached or its queue failed.
    pub events_dropped: u64,
}

/// Failure attaching a same-build controller.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ControlConnectionError {
    /// Another controller lease remains attached.
    #[error("an interactive controller is already attached")]
    AlreadyAttached,
    /// Same-build transport negotiation failed.
    #[error(transparent)]
    Handshake(#[from] HandshakeError),
    /// The peer did not negotiate one of the configured breakpoint capabilities.
    #[error("controller did not negotiate required capability {0:?}")]
    MissingCapability(Capability),
    /// Peers negotiated an invalid zero body-edit bound.
    #[error("controller negotiated an invalid zero body-edit bound")]
    InvalidBodyLimit,
}

#[derive(Clone, Debug)]
struct Attachment {
    generation: u64,
    producer: ControlProducer,
    policy: ControlPolicy,
    live: Option<LiveBreakpointRules>,
    next_event: u64,
}

#[derive(Debug, Default)]
struct ConnectorState {
    attachment: Option<Attachment>,
    next_generation: u64,
}

#[derive(Debug)]
struct ConnectorInner {
    build_id: Arc<str>,
    redact_sensitive: Arc<transmog_runtime::SensitiveHeaderRedaction>,
    state: Mutex<ConnectorState>,
    published: AtomicU64,
    dropped: AtomicU64,
}

/// Same-process control endpoint manager and Hooks v2 adapter source.
#[derive(Clone, Debug)]
pub struct ControlConnector {
    inner: Arc<ConnectorInner>,
}

/// The kind of controller currently holding the exclusive breakpoint lease.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControllerKind {
    /// A direct client without desktop rules.
    Direct,
    /// The desktop's saved rule controller.
    LiveRules,
}

impl ControlConnector {
    /// Creates a same-build connector with an opaque nonempty build identity.
    ///
    /// # Errors
    ///
    /// Returns [`ControlConnectionError::Handshake`] when `build_id` is empty.
    pub fn new(build_id: impl Into<Arc<str>>) -> Result<Self, ControlConnectionError> {
        Self::with_redaction_policy(build_id, Arc::default())
    }

    pub(crate) fn with_redaction_policy(
        build_id: impl Into<Arc<str>>,
        redact_sensitive: Arc<transmog_runtime::SensitiveHeaderRedaction>,
    ) -> Result<Self, ControlConnectionError> {
        let build_id = build_id.into();
        Handshake::v0(build_id.to_string(), 1)
            .validate()
            .map_err(|error| {
                ControlConnectionError::Handshake(HandshakeError::InvalidProducer(error))
            })?;
        Ok(Self {
            inner: Arc::new(ConnectorInner {
                build_id,
                redact_sensitive,
                state: Mutex::new(ConnectorState::default()),
                published: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
            }),
        })
    }

    /// Negotiates and exclusively attaches one controller.
    ///
    /// # Errors
    ///
    /// Returns a typed exclusivity, handshake, or capability error.
    pub fn connect(
        &self,
        peer: &Handshake,
        transport: TransportConfig,
        policy: ControlPolicy,
    ) -> Result<AttachedController, ControlConnectionError> {
        self.attach(peer, transport, policy, None)
    }

    /// Attaches an interactive desktop lease with mutable admission snapshots.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::connect`].
    pub fn connect_rules(
        &self,
        peer: &Handshake,
        transport: TransportConfig,
        policy: ControlPolicy,
        rules: LiveBreakpointRules,
    ) -> Result<AttachedController, ControlConnectionError> {
        self.attach(peer, transport, policy, Some(rules))
    }

    fn attach(
        &self,
        peer: &Handshake,
        transport: TransportConfig,
        mut policy: ControlPolicy,
        live: Option<LiveBreakpointRules>,
    ) -> Result<AttachedController, ControlConnectionError> {
        let mut state = self.lock_state();
        if state.attachment.is_some() {
            return Err(ControlConnectionError::AlreadyAttached);
        }
        let mut local = Handshake::v0(self.inner.build_id.to_string(), policy.body_limit.get());
        local.capabilities = policy.capabilities();
        let (producer, controller) = connect(&local, peer, transport)?;
        for capability in policy.capabilities() {
            if !producer.negotiated().capabilities.contains(&capability) {
                return Err(ControlConnectionError::MissingCapability(capability));
            }
        }
        policy.body_limit = NonZeroUsize::new(producer.negotiated().max_body_edit_bytes)
            .ok_or(ControlConnectionError::InvalidBodyLimit)?;
        state.next_generation = state.next_generation.saturating_add(1);
        let generation = state.next_generation;
        state.attachment = Some(Attachment {
            generation,
            producer,
            policy,
            live,
            next_event: 0,
        });
        Ok(AttachedController {
            controller,
            connector: self.clone(),
            generation,
        })
    }

    /// Returns current event publication counters.
    pub fn stats(&self) -> ControlStats {
        ControlStats {
            events_published: self.inner.published.load(Ordering::Relaxed),
            events_dropped: self.inner.dropped.load(Ordering::Relaxed),
        }
    }

    /// Identifies the current lease holder, including during controller teardown.
    pub fn controller_kind(&self) -> Option<ControllerKind> {
        self.lock_state().attachment.as_ref().map(|attachment| {
            if attachment.live.is_some() {
                ControllerKind::LiveRules
            } else {
                ControllerKind::Direct
            }
        })
    }

    /// Creates a dynamic interceptor factory for registration under
    /// [`INTERACTIVE_CONTROL_HOOK_ID`].
    pub fn interceptor_factory(&self) -> Arc<dyn InterceptorFactory> {
        Arc::new(ControlInterceptorFactory {
            connector: self.clone(),
        })
    }

    pub(crate) fn publish(&self, event: &ObserverEvent) {
        let Some(kind) = event_kind(&event.kind) else {
            return;
        };
        let (producer, sequence) = {
            let mut state = self.lock_state();
            let Some(attachment) = state.attachment.as_mut() else {
                self.inner.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            };
            if matches!(&kind, EventKind::Completed | EventKind::Failed { .. })
                && let Some(live) = &attachment.live
            {
                live.end_response_follow(ControlExchangeId(event.exchange_id.0));
            }
            attachment.next_event = attachment.next_event.saturating_add(1);
            (attachment.producer.clone(), attachment.next_event)
        };
        if producer
            .publish(ControlEvent {
                sequence,
                exchange_id: ControlExchangeId(event.exchange_id.0),
                kind,
            })
            .is_ok()
        {
            self.inner.published.fetch_add(1, Ordering::Relaxed);
        } else {
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn current(&self) -> Option<Attachment> {
        self.lock_state().attachment.clone()
    }

    fn publish_skip(&self, generation: u64, exchange_id: ControlExchangeId, kind: EventKind) {
        let mut state = self.lock_state();
        if let Some(attachment) = state
            .attachment
            .as_mut()
            .filter(|value| value.generation == generation)
        {
            attachment.next_event = attachment.next_event.saturating_add(1);
            let _ = attachment.producer.publish(ControlEvent {
                sequence: attachment.next_event,
                exchange_id,
                kind,
            });
        }
    }

    fn detach(&self, generation: u64) {
        let mut state = self.lock_state();
        if state
            .attachment
            .as_ref()
            .is_some_and(|attachment| attachment.generation == generation)
        {
            state.attachment = None;
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ConnectorState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Exclusive controller lease. Dropping it permits a later attachment.
#[derive(Debug)]
pub struct AttachedController {
    controller: ControlController,
    connector: ControlConnector,
    generation: u64,
}

impl AttachedController {
    /// Returns immutable negotiated properties.
    pub fn negotiated(&self) -> &NegotiatedSession {
        self.controller.negotiated()
    }

    /// Receives one bounded lifecycle event.
    pub async fn recv_event(&mut self) -> Option<ControlEvent> {
        self.controller.recv_event().await
    }

    /// Receives one pending phase-typed breakpoint decision.
    pub async fn recv_decision(&mut self) -> Option<PendingDecision> {
        self.controller.recv_decision().await
    }

    /// Receives the next lifecycle event or pending decision without starving either queue.
    pub async fn recv(&mut self) -> Option<ControllerMessage> {
        self.controller.recv().await
    }
}

impl Drop for AttachedController {
    fn drop(&mut self) {
        self.connector.detach(self.generation);
    }
}

#[derive(Clone, Debug)]
struct ControlInterceptorFactory {
    connector: ControlConnector,
}

impl InterceptorFactory for ControlInterceptorFactory {
    fn create(
        &self,
        metadata: &ExchangeMetadata,
    ) -> Result<Arc<dyn ExchangeInterceptor>, HookInitError> {
        let current = self.connector.current();
        let live = current.as_ref().and_then(|attachment| {
            attachment
                .live
                .as_ref()
                .and_then(|rules| rules.admit(self.connector.clone(), attachment, metadata))
        });
        Ok(Arc::new(ControlInterceptor {
            live,
            attachment: current
                .filter(|attachment| {
                    attachment.live.is_none()
                        && (attachment.policy.hosts.is_empty()
                            || attachment.policy.hosts.iter().any(|host| {
                                host.eq_ignore_ascii_case(
                                    &metadata.original_target.as_target().host,
                                )
                            }))
                })
                .map(|attachment| (attachment.producer, attachment.policy)),
        }))
    }
}

#[derive(Clone, Debug)]
struct ControlInterceptor {
    attachment: Option<(ControlProducer, ControlPolicy)>,
    live: Option<live::LiveExchange>,
}

impl ExchangeInterceptor for ControlInterceptor {
    fn retains_original_request_head(&self) -> bool {
        self.live.is_some()
    }

    fn interactive_decision_timeout(&self) -> Option<std::time::Duration> {
        self.live.as_ref().map(live::LiveExchange::timeout)
    }

    fn on_request_head(&self, event: RequestHeadEvent) -> BoxHookFuture<'_, RequestHeadAction> {
        if let Some(live) = &self.live {
            return Box::pin(live.request_head(event));
        }
        let Some((producer, policy)) = self.attachment.clone() else {
            return Box::pin(async { RequestHeadAction::Continue });
        };
        if !policy.enables(ControlPhase::RequestHead) {
            return Box::pin(async { RequestHeadAction::Continue });
        }
        Box::pin(async move {
            let input = BreakpointInput {
                exchange_id: ControlExchangeId(event.context.metadata().exchange_id.0),
                phase: BreakpointPhase::RequestHead,
                request_head: Some(request_to_control(&event.head)),
                response_head: None,
                body: None,
            };
            match request_decision(&producer, input, &event.context).await {
                Ok(DecisionAction::Continue) => RequestHeadAction::Continue,
                Ok(DecisionAction::ReplaceRequestHead { head }) => {
                    match request_from_control(head, &event.head) {
                        Ok(head) => RequestHeadAction::Replace(head),
                        Err(reason) => RequestHeadAction::Abort(HookAbort::Policy(reason)),
                    }
                }
                Ok(DecisionAction::Abort { reason }) => {
                    RequestHeadAction::Abort(HookAbort::Policy(reason))
                }
                Ok(_) => RequestHeadAction::Abort(invalid_action()),
                Err(reason) => RequestHeadAction::Abort(HookAbort::Policy(reason)),
            }
        })
    }

    fn on_request_body(&self, event: RequestBodyEvent) -> BoxHookFuture<'_, RequestBodyAction> {
        if let Some(live) = &self.live {
            return Box::pin(async move { live.request_body(event) });
        }
        let Some((producer, policy)) = self.attachment.clone() else {
            return Box::pin(async { RequestBodyAction::pass_through() });
        };
        if !policy.enables(ControlPhase::RequestBody) {
            return Box::pin(async { RequestBodyAction::pass_through() });
        }
        Box::pin(async move {
            RequestBodyAction::decoded(BodyPlan::Buffer {
                limit: policy.body_limit,
                handler: Box::new(ControlBodyHandler {
                    producer,
                    exchange_id: event.context.metadata().exchange_id.0,
                    phase: BreakpointPhase::RequestBody,
                    cancellation: event.context.cancellation().clone(),
                    limit: policy.body_limit,
                }),
            })
        })
    }

    fn on_response_head(&self, event: ResponseHeadEvent) -> BoxHookFuture<'_, ResponseHeadAction> {
        if let Some(live) = &self.live {
            return Box::pin(live.response_head(event));
        }
        let Some((producer, policy)) = self.attachment.clone() else {
            return Box::pin(async { ResponseHeadAction::Continue });
        };
        if !policy.enables(ControlPhase::ResponseHead) {
            return Box::pin(async { ResponseHeadAction::Continue });
        }
        Box::pin(async move {
            let input = BreakpointInput {
                exchange_id: ControlExchangeId(event.context.metadata().exchange_id.0),
                phase: BreakpointPhase::ResponseHead,
                request_head: None,
                response_head: Some(response_to_control(&event.head)),
                body: None,
            };
            match request_decision(&producer, input, &event.context).await {
                Ok(DecisionAction::Continue) => ResponseHeadAction::Continue,
                Ok(DecisionAction::ReplaceResponseHead { head }) => {
                    match response_from_control(head, &event.head) {
                        Ok(head) => ResponseHeadAction::Replace(head),
                        Err(reason) => ResponseHeadAction::Abort(HookAbort::Policy(reason)),
                    }
                }
                Ok(DecisionAction::Abort { reason }) => {
                    ResponseHeadAction::Abort(HookAbort::Policy(reason))
                }
                Ok(_) => ResponseHeadAction::Abort(invalid_action()),
                Err(reason) => ResponseHeadAction::Abort(HookAbort::Policy(reason)),
            }
        })
    }

    fn needs_response_head_finalization(&self) -> bool {
        self.live
            .as_ref()
            .is_some_and(live::LiveExchange::needs_response_head_finalization)
    }

    fn on_response_head_finalized(
        &self,
        event: ResponseHeadEvent,
    ) -> BoxHookFuture<'_, ResponseHeadAction> {
        if let Some(live) = &self.live {
            return Box::pin(live.response_head_finalized(event));
        }
        Box::pin(async { ResponseHeadAction::Continue })
    }

    fn on_response_body(&self, event: ResponseBodyEvent) -> BoxHookFuture<'_, ResponseBodyAction> {
        if let Some(live) = &self.live {
            return Box::pin(async move { live.response_body(event) });
        }
        let Some((producer, policy)) = self.attachment.clone() else {
            return Box::pin(async { ResponseBodyAction::pass_through() });
        };
        if !policy.enables(ControlPhase::ResponseBody) {
            return Box::pin(async { ResponseBodyAction::pass_through() });
        }
        Box::pin(async move {
            ResponseBodyAction::decoded(BodyPlan::Buffer {
                limit: policy.body_limit,
                handler: Box::new(ControlBodyHandler {
                    producer,
                    exchange_id: event.context.metadata().exchange_id.0,
                    phase: BreakpointPhase::ResponseBody,
                    cancellation: event.context.cancellation().clone(),
                    limit: policy.body_limit,
                }),
            })
        })
    }
}

struct ControlBodyHandler {
    producer: ControlProducer,
    exchange_id: u128,
    phase: BreakpointPhase,
    cancellation: transmog_core::intercept::ExchangeCancellation,
    limit: NonZeroUsize,
}

impl BufferedBodyHandler for ControlBodyHandler {
    fn on_body(
        &mut self,
        body: BufferedBody,
    ) -> BoxBodyFuture<'_, Result<BufferedBody, BodyHookError>> {
        Box::pin(async move {
            let cancellation = RequestCancellation::new();
            let input = BreakpointInput {
                exchange_id: ControlExchangeId(self.exchange_id),
                phase: self.phase,
                request_head: None,
                response_head: None,
                body: Some(body.data().to_vec()),
            };
            let result = tokio::select! {
                result = self.producer.request(input, &cancellation) => result,
                () = self.cancellation.cancelled() => {
                    cancellation.cancel();
                    return Err(BodyHookError::Abort(HookAbort::Policy(
                        "interactive controller decision cancelled".into(),
                    )));
                }
            };
            match result {
                Ok(DecisionAction::Continue) => Ok(body),
                Ok(DecisionAction::ReplaceBody { body: replacement }) => BufferedBody::try_new(
                    self.limit.get(),
                    Bytes::from(replacement),
                    body.trailers().cloned(),
                )
                .map_err(BodyHookError::Limit),
                Ok(DecisionAction::Abort { reason }) => {
                    Err(BodyHookError::Abort(HookAbort::Policy(reason)))
                }
                Ok(_) => Err(BodyHookError::Abort(invalid_action())),
                Err(_) => Err(BodyHookError::Abort(HookAbort::Policy(
                    "interactive controller unavailable".into(),
                ))),
            }
        })
    }
}

async fn request_decision(
    producer: &ControlProducer,
    input: BreakpointInput,
    context: &transmog_core::intercept::HookContext,
) -> Result<DecisionAction, String> {
    let _timing = context.measure_work("pause", "Breakpoint decision");
    let cancellation = RequestCancellation::new();
    tokio::select! {
        result = producer.request(input, &cancellation) => result.map_err(|_| {
            "interactive controller unavailable".to_owned()
        }),
        () = context.cancellation().cancelled() => {
            cancellation.cancel();
            Err("interactive controller decision cancelled".to_owned())
        }
    }
}

fn request_to_control(head: &RequestHead) -> ControlRequestHead {
    ControlRequestHead {
        method: head.method.clone(),
        scheme: head.target.scheme.clone(),
        authority: head.target.authority.clone(),
        path_and_query: path_and_query(&head.target.path, head.target.query.as_deref()),
        headers: headers_to_control(&head.headers),
    }
}

fn response_to_control(head: &ResponseHead) -> ControlResponseHead {
    ControlResponseHead {
        status: head.status,
        headers: headers_to_control(&head.headers),
    }
}

fn headers_to_control(headers: &HeaderBlock) -> Vec<ControlHeaderField> {
    headers
        .iter()
        .map(|field| ControlHeaderField {
            name: String::from_utf8_lossy(field.name()).into_owned(),
            value: field.value().to_vec(),
        })
        .collect()
}

fn request_from_control(
    replacement: ControlRequestHead,
    current: &RequestHead,
) -> Result<RequestHead, String> {
    if !replacement
        .scheme
        .eq_ignore_ascii_case(&current.target.scheme)
        || !replacement
            .authority
            .eq_ignore_ascii_case(&current.target.authority)
    {
        return Err("request-head edits cannot change scheme or authority".into());
    }
    Method::from_bytes(replacement.method.as_bytes())
        .map_err(|_| "controller returned an invalid HTTP method".to_owned())?;
    let path = replacement
        .path_and_query
        .parse::<PathAndQuery>()
        .map_err(|_| "controller returned an invalid path and query".to_owned())?;
    let mut target = current.target.clone();
    path.path().clone_into(&mut target.path);
    target.query = path.query().map(str::to_owned);
    Ok(RequestHead {
        method: replacement.method,
        target,
        headers: headers_from_control(replacement.headers)?,
        source_version: current.source_version,
    })
}

fn response_from_control(
    replacement: ControlResponseHead,
    current: &ResponseHead,
) -> Result<ResponseHead, String> {
    StatusCode::from_u16(replacement.status)
        .map_err(|_| "controller returned an invalid HTTP status".to_owned())?;
    Ok(ResponseHead {
        status: replacement.status,
        headers: headers_from_control(replacement.headers)?,
        source_version: current.source_version,
    })
}

fn headers_from_control(headers: Vec<ControlHeaderField>) -> Result<HeaderBlock, String> {
    headers
        .into_iter()
        .map(|field| {
            HeaderField::try_new(field.name, field.value)
                .map_err(|_| "controller returned an invalid HTTP header".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()
        .map(HeaderBlock::from_fields)
}

fn path_and_query(path: &str, query: Option<&str>) -> String {
    query.map_or_else(|| path.to_owned(), |query| format!("{path}?{query}"))
}

fn invalid_action() -> HookAbort {
    HookAbort::Policy("controller returned an action invalid for this phase".into())
}

fn event_kind(kind: &ObserverEventKind) -> Option<EventKind> {
    match kind {
        ObserverEventKind::ExchangeStarted { .. } => Some(EventKind::ExchangeStarted),
        ObserverEventKind::RequestHeadObserved { boundary, .. }
        | ObserverEventKind::ResponseHeadObserved { boundary, .. } => {
            Some(EventKind::HeadObserved {
                boundary: boundary_to_control(*boundary),
            })
        }
        ObserverEventKind::BodyChunk(chunk) => Some(EventKind::BodyObserved {
            boundary: boundary_to_control(chunk.boundary),
            byte_count: chunk.byte_count,
        }),
        ObserverEventKind::HookEffect(effect) => Some(EventKind::HookEffect {
            hook_id: effect.interceptor.id.as_str().to_owned(),
            action: hook_action_name(&effect.action).to_owned(),
        }),
        ObserverEventKind::Completed(_) => Some(EventKind::Completed),
        ObserverEventKind::Failed(failure) => Some(EventKind::Failed {
            category: failure_kind_name(&failure.kind).to_owned(),
        }),
        ObserverEventKind::StreamMessage(_)
        | ObserverEventKind::StreamState(_)
        | ObserverEventKind::Performance(_)
        | ObserverEventKind::BreakpointLocalResponse(_)
        | ObserverEventKind::HookInitializationSkipped(_)
        | ObserverEventKind::RequestHeadFinalized(_)
        | ObserverEventKind::BodyTrailers(_)
        | ObserverEventKind::BodyCompleted { .. }
        | ObserverEventKind::RouteSelected { .. }
        | ObserverEventKind::RouteAttempt(_)
        | ObserverEventKind::ResponseHeadFinalized(_) => None,
    }
}

const fn hook_action_name(action: &HookEffectAction) -> &'static str {
    match action {
        HookEffectAction::ReplaceRequestHead(_) => "replace-request-head",
        HookEffectAction::Reroute { .. } => "reroute",
        HookEffectAction::ReplaceResponseHead(_) => "replace-response-head",
        HookEffectAction::Respond { .. } => "respond",
        HookEffectAction::Abort(_) => "abort",
        HookEffectAction::BodyPlan { .. } => "body-plan",
        HookEffectAction::BodyEdit(_) => "body-edit",
        HookEffectAction::ScriptReport(_) => "script-report",
    }
}

const fn failure_kind_name(kind: &ExchangeFailureKind) -> &'static str {
    match kind {
        ExchangeFailureKind::HookInitialization => "hook-initialization",
        ExchangeFailureKind::HookTimedOut => "hook-timed-out",
        ExchangeFailureKind::HookPanicked => "hook-panicked",
        ExchangeFailureKind::HookAborted(_) => "hook-aborted",
        ExchangeFailureKind::Cancelled => "cancelled",
        ExchangeFailureKind::Body => "body",
        ExchangeFailureKind::RequestTranslation => "request-translation",
        ExchangeFailureKind::ResponseTranslation => "response-translation",
        ExchangeFailureKind::Route => "route",
        ExchangeFailureKind::Upstream => "upstream",
        ExchangeFailureKind::Shutdown => "shutdown",
    }
}

const fn boundary_to_control(boundary: ExchangeBoundary) -> Boundary {
    match boundary {
        ExchangeBoundary::ClientRequest => Boundary::ClientRequest,
        ExchangeBoundary::UpstreamRequest => Boundary::UpstreamRequest,
        ExchangeBoundary::UpstreamResponse => Boundary::UpstreamResponse,
        ExchangeBoundary::ClientResponse => Boundary::ClientResponse,
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use transmog_control_model::DecisionCommand;
    use transmog_core::{
        BodyFrame, ConnectionId, HttpLegVersion, SessionId, SessionMetadata, StreamId, Target,
        intercept::{
            BodyPipelineLimits, HookContext, HookLimits, InterceptorChainFactory,
            InterceptorRegistration, InterceptorRequirement, RequestHeadOutcome,
            ResponseHeadOutcome,
        },
    };

    use super::*;

    fn handshake(policy: &ControlPolicy) -> Handshake {
        let mut handshake = Handshake::v0("build", policy.body_limit.get());
        handshake.capabilities = policy.capabilities();
        handshake
    }

    fn config() -> TransportConfig {
        TransportConfig {
            event_capacity: NonZeroUsize::new(4).unwrap(),
            decision_capacity: NonZeroUsize::new(4).unwrap(),
            decision_timeout: Duration::from_secs(1),
        }
    }

    fn head() -> RequestHead {
        RequestHead {
            method: "GET".into(),
            target: Target {
                scheme: "https".into(),
                authority: "example.test".into(),
                host: "example.test".into(),
                port: 443,
                path: "/before".into(),
                query: None,
            },
            headers: HeaderBlock::new(),
            source_version: HttpLegVersion::Http2,
        }
    }

    fn context() -> HookContext {
        context_for(7)
    }

    fn context_for(id: u128) -> HookContext {
        HookContext::new(
            ExchangeMetadata::from_session(
                &SessionMetadata {
                    session_id: SessionId(id),
                    downstream_connection_id: ConnectionId(8),
                    stream_id: StreamId(9),
                    client_addr: "127.0.0.1:1000".parse::<SocketAddr>().unwrap(),
                    client_identity: transmog_core::ClientIdentity::default(),
                    proxy_addr: "127.0.0.1:2000".parse::<SocketAddr>().unwrap(),
                    ingress_version: HttpLegVersion::Http2,
                    egress_version: None,
                },
                head().target,
            ),
            Duration::from_secs(2),
        )
    }

    fn command(pending: &PendingDecision, action: DecisionAction) -> DecisionCommand {
        DecisionCommand {
            decision_id: pending.request().decision_id,
            exchange_id: pending.request().exchange_id,
            action,
        }
    }

    fn authored_rules() -> Vec<crate::BreakpointRule> {
        serde_json::from_value(serde_json::json!([
            {"id":"once","name":"Request and its response","enabled":true,"mode":"next","direction":"both","capture":"head",
            "filter":{"mode":"all","conditions":[{"field":"path","op":"is","value":"/before"}]}},
            {"id":"every","name":"Matching response","enabled":true,"mode":"every","direction":"response","capture":"head",
            "filter":{"mode":"all","conditions":[{"field":"path","op":"is","value":"/before"},{"field":"status","op":"is","value":"500"}]}}
        ])).unwrap()
    }

    fn apply(rules: &LiveBreakpointRules, authored: Vec<crate::BreakpointRule>) {
        rules.apply(
            authored
                .into_iter()
                .map(|rule| {
                    let compiled = rule.compile().unwrap();
                    (rule, compiled)
                })
                .collect(),
            Duration::from_secs(2),
            true,
        );
    }

    fn error_response(context: HookContext) -> ResponseHeadEvent {
        ResponseHeadEvent {
            context,
            request_head: head(),
            head: ResponseHead {
                status: 500,
                headers: HeaderBlock::new(),
                source_version: HttpLegVersion::Http2,
            },
            local_response: false,
            local_body_length: None,
        }
    }

    async fn next_pause(controller: &mut AttachedController) -> PendingDecision {
        tokio::time::timeout(Duration::from_secs(1), controller.recv_decision())
            .await
            .expect("expected a breakpoint before the wait expired")
            .expect("expected the controller to stay attached")
    }

    async fn assert_request_continues(
        interceptor: &dyn ExchangeInterceptor,
        context: &HookContext,
    ) {
        let action = interceptor
            .on_request_head(RequestHeadEvent {
                context: context.clone(),
                head: head(),
            })
            .await;
        assert!(matches!(action, RequestHeadAction::Continue));
    }

    fn assert_invalid_edit_leaves_pause(pause: &PendingDecision) {
        let mut invalid = pause.request().request_head.clone().unwrap();
        invalid.path_and_query = "/before#fragment".into();
        assert!(
            pause
                .reply(command(
                    pause,
                    DecisionAction::ReplaceRequestHead { head: invalid }
                ))
                .is_err()
        );
        assert!(pause.is_pending());
    }

    #[tokio::test]
    async fn one_shot_claims_one_transaction_and_response_keeps_admitted_rule_revisions() {
        let connector = ControlConnector::new("build").unwrap();
        let policy = ControlPolicy::default();
        let rules = LiveBreakpointRules::default();
        let authored = authored_rules();
        apply(&rules, authored.clone());
        let transport = TransportConfig {
            decision_capacity: NonZeroUsize::new(8).unwrap(),
            ..config()
        };
        let mut controller = connector
            .connect_rules(&handshake(&policy), transport, policy, rules.clone())
            .unwrap();
        let factory = connector.interceptor_factory();
        let mut tasks = tokio::task::JoinSet::new();
        let (head_done_tx, mut head_done) = tokio::sync::mpsc::channel(8);
        let release_responses = Arc::new(tokio::sync::Barrier::new(9));
        for id in 1..=8 {
            let context = context_for(id);
            let interceptor = factory.create(context.metadata()).unwrap();
            let done = head_done_tx.clone();
            let release_responses = release_responses.clone();
            tasks.spawn(async move {
                assert_request_continues(&*interceptor, &context).await;
                done.send(()).await.unwrap();
                release_responses.wait().await;
                interceptor.on_response_head(error_response(context)).await
            });
        }
        let pause = next_pause(&mut controller).await;
        let winner = pause.request().exchange_id;
        assert_eq!(pause.request().context.matched_rules.len(), 1);
        assert_eq!(pause.request().context.matched_rules[0].id, "once");
        let once_revision = pause.request().context.matched_rules[0].revision;
        assert_invalid_edit_leaves_pause(&pause);
        pause
            .reply(command(&pause, DecisionAction::Continue))
            .unwrap();
        for _ in 0..8 {
            tokio::time::timeout(Duration::from_secs(1), head_done.recv())
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(rules.spent(), ["once"]);

        let mut changed = authored;
        changed[1].name = "New responses".into();
        changed[1].filter.conditions[1].value = Some("503".into());
        apply(&rules, changed);
        let context = context_for(50);
        let new = factory.create(context.metadata()).unwrap();
        assert_request_continues(&*new, &context).await;
        assert!(
            context
                .extensions()
                .get::<transmog_runtime::BreakpointSentRequest>()
                .is_some()
        );
        assert!(matches!(
            new.on_response_head(error_response(context.clone())).await,
            ResponseHeadAction::Continue
        ));
        assert!(
            context
                .extensions()
                .get::<transmog_runtime::BreakpointSentRequest>()
                .is_none()
        );

        release_responses.wait().await;
        let mut saw_winner = false;
        for _ in 0..8 {
            let pause = next_pause(&mut controller).await;
            assert_eq!(pause.request().phase, BreakpointPhase::ResponseHead);
            let reasons = &pause.request().context.matched_rules;
            assert!(
                reasons
                    .iter()
                    .any(|reason| reason.id == "every" && reason.name == "Matching response")
            );
            if pause.request().exchange_id == winner {
                assert_eq!(reasons.len(), 2);
                assert!(
                    reasons
                        .iter()
                        .any(|reason| reason.id == "once" && reason.revision == once_revision)
                );
                saw_winner = true;
            } else {
                assert_eq!(reasons.len(), 1);
            }
            pause
                .reply(command(&pause, DecisionAction::Continue))
                .unwrap();
        }
        assert!(saw_winner);
        while let Some(result) = tasks.join_next().await {
            assert!(matches!(result.unwrap(), ResponseHeadAction::Continue));
        }
    }

    #[tokio::test]
    async fn stopping_admission_keeps_the_claimed_response_and_releases_new_traffic() {
        let connector = ControlConnector::new("build").unwrap();
        let policy = ControlPolicy::default();
        let rules = LiveBreakpointRules::default();
        apply(&rules, authored_rules());
        let mut controller = connector
            .connect_rules(&handshake(&policy), config(), policy, rules.clone())
            .unwrap();
        let factory = connector.interceptor_factory();
        let context = context_for(11);
        let interceptor = factory.create(context.metadata()).unwrap();
        let task = tokio::spawn(async move {
            assert!(matches!(
                interceptor
                    .on_request_head(RequestHeadEvent {
                        context: context.clone(),
                        head: head()
                    })
                    .await,
                RequestHeadAction::Continue
            ));
            interceptor
                .on_response_head(ResponseHeadEvent {
                    context,
                    request_head: head(),
                    head: ResponseHead {
                        status: 500,
                        headers: HeaderBlock::new(),
                        source_version: HttpLegVersion::Http2,
                    },
                    local_response: false,
                    local_body_length: None,
                })
                .await
        });
        let request = tokio::time::timeout(Duration::from_secs(1), controller.recv_decision())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.request().phase, BreakpointPhase::RequestHead);
        rules.stop();
        let new_context = context_for(12);
        let new = factory.create(new_context.metadata()).unwrap();
        assert!(matches!(
            new.on_request_head(RequestHeadEvent {
                context: new_context.clone(),
                head: head()
            })
            .await,
            RequestHeadAction::Continue
        ));
        request
            .reply(command(&request, DecisionAction::Continue))
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(1), controller.recv_decision())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.request().phase, BreakpointPhase::ResponseHead);
        assert_eq!(
            response.request().exchange_id,
            request.request().exchange_id
        );
        assert_eq!(
            response
                .request()
                .context
                .matched_rules
                .iter()
                .map(|rule| rule.id.as_str())
                .collect::<Vec<_>>(),
            ["once", "every"]
        );
        response
            .reply(command(&response, DecisionAction::Continue))
            .unwrap();
        assert!(matches!(task.await.unwrap(), ResponseHeadAction::Continue));
        assert!(matches!(
            tokio::time::timeout(
                Duration::from_millis(500),
                new.on_response_head(error_response(new_context))
            )
            .await,
            Ok(ResponseHeadAction::Continue)
        ));
        assert!(!rules.accepting());
    }

    #[tokio::test]
    async fn a_response_made_streaming_by_another_hook_still_pauses_at_headers() {
        struct EventStreamHeaders;

        impl InterceptorFactory for EventStreamHeaders {
            fn create(
                &self,
                _: &ExchangeMetadata,
            ) -> Result<Arc<dyn ExchangeInterceptor>, HookInitError> {
                Ok(Arc::new(Self))
            }
        }

        impl ExchangeInterceptor for EventStreamHeaders {
            fn on_response_head(
                &self,
                event: ResponseHeadEvent,
            ) -> BoxHookFuture<'_, ResponseHeadAction> {
                Box::pin(async move {
                    let mut head = event.head;
                    head.headers.replace_all(
                        transmog_core::HeaderField::try_new("content-type", "text/event-stream")
                            .unwrap(),
                    );
                    ResponseHeadAction::Replace(head)
                })
            }
        }

        let connector = ControlConnector::new("build").unwrap();
        let policy = ControlPolicy::default();
        let rules = LiveBreakpointRules::default();
        let authored = serde_json::from_value(serde_json::json!([
            {"id":"headers","name":"Response headers","enabled":true,"mode":"every","direction":"response","capture":"head","filter":{"mode":"all"}},
            {"id":"message","name":"Complete response","enabled":true,"mode":"every","direction":"response","capture":"message","filter":{"mode":"all"}}
        ])).unwrap();
        apply(&rules, authored);
        let mut controller = connector
            .connect_rules(&handshake(&policy), config(), policy, rules)
            .unwrap();
        let factory = InterceptorChainFactory::new(
            vec![
                InterceptorRegistration::named(
                    "event-stream-test",
                    "Event stream test",
                    Arc::new(EventStreamHeaders),
                    InterceptorRequirement::Required,
                ),
                InterceptorRegistration::named(
                    INTERACTIVE_CONTROL_HOOK_ID,
                    "Interactive controller",
                    connector.interceptor_factory(),
                    InterceptorRequirement::Required,
                ),
            ],
            HookLimits::default(),
        );
        let context = context_for(18);
        let mut chain = factory
            .create_exchange(context.metadata().as_ref().clone())
            .unwrap();
        let mut response = error_response(context).head;
        response
            .headers
            .push(transmog_core::HeaderField::try_new("content-length", "7").unwrap());
        chain.request_head(head()).await.unwrap();
        let task =
            tokio::spawn(async move { chain.response_head(&head(), response, None, false).await });

        let pause = next_pause(&mut controller).await;
        let request = pause.request();
        assert_eq!(request.phase, BreakpointPhase::ResponseHead);
        assert_eq!(request.context.matched_rules.len(), 1);
        assert_eq!(request.context.matched_rules[0].id, "headers");
        assert!(request.response_head.as_ref().unwrap().headers.iter().any(|header|
            header.name == "content-type" && header.value == b"text/event-stream"
        ));
        pause
            .reply(command(&pause, DecisionAction::Continue))
            .unwrap();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            ResponseHeadOutcome::Continue { .. }
        ));
    }

    #[tokio::test]
    async fn scoped_pause_leaves_the_shared_callback_permit_for_unrelated_requests() {
        let connector = ControlConnector::new("build").unwrap();
        let policy = ControlPolicy::default();
        let rules = LiveBreakpointRules::default();
        apply(&rules, authored_rules());
        let mut controller = connector
            .connect_rules(&handshake(&policy), config(), policy, rules)
            .unwrap();
        let factory = InterceptorChainFactory::new(
            vec![InterceptorRegistration::named(
                INTERACTIVE_CONTROL_HOOK_ID,
                "Interactive controller",
                connector.interceptor_factory(),
                InterceptorRequirement::Required,
            )],
            HookLimits {
                max_paused_exchanges: NonZeroUsize::MIN,
                ..HookLimits::default()
            },
        );
        let mut matching = factory
            .create_exchange(context_for(21).metadata().as_ref().clone())
            .unwrap();
        let paused = tokio::spawn(async move { matching.request_head(head()).await });
        let request = tokio::time::timeout(Duration::from_secs(1), controller.recv_decision())
            .await
            .unwrap()
            .unwrap();
        let mut unrelated = factory
            .create_exchange(context_for(22).metadata().as_ref().clone())
            .unwrap();
        let mut unrelated_head = head();
        unrelated_head.target.path = "/other".into();
        assert!(matches!(
            tokio::time::timeout(
                Duration::from_millis(500),
                unrelated.request_head(unrelated_head)
            )
            .await,
            Ok(Ok(RequestHeadOutcome::Continue { .. }))
        ));
        assert!(request.is_pending());
        request
            .reply(command(&request, DecisionAction::Continue))
            .unwrap();
        assert!(matches!(
            paused.await.unwrap().unwrap(),
            RequestHeadOutcome::Continue { .. }
        ));
    }

    #[tokio::test]
    async fn request_head_edit_preserves_authority_and_is_phase_typed() {
        let connector = ControlConnector::new("build").unwrap();
        let policy = ControlPolicy::default();
        let mut controller = connector
            .connect(&handshake(&policy), config(), policy)
            .unwrap();
        let interceptor = connector
            .interceptor_factory()
            .create(context().metadata())
            .unwrap();
        let controller_task = tokio::spawn(async move {
            let pending = controller.recv_decision().await.unwrap();
            let mut replacement = pending.request().request_head.clone().unwrap();
            replacement.path_and_query = "/after?q=1".into();
            pending
                .reply(command(
                    &pending,
                    DecisionAction::ReplaceRequestHead { head: replacement },
                ))
                .unwrap();
        });
        let action = interceptor
            .on_request_head(RequestHeadEvent {
                context: context(),
                head: head(),
            })
            .await;
        let RequestHeadAction::Replace(replacement) = action else {
            panic!("expected request replacement");
        };
        assert_eq!(replacement.target.authority, "example.test");
        assert_eq!(replacement.target.path, "/after");
        assert_eq!(replacement.target.query.as_deref(), Some("q=1"));
        controller_task.await.unwrap();
    }

    #[tokio::test]
    async fn authority_change_and_wrong_phase_action_fail_closed() {
        for wrong_phase in [false, true] {
            let connector = ControlConnector::new("build").unwrap();
            let policy = ControlPolicy::default();
            let mut controller = connector
                .connect(&handshake(&policy), config(), policy)
                .unwrap();
            let interceptor = connector
                .interceptor_factory()
                .create(context().metadata())
                .unwrap();
            let controller_task = tokio::spawn(async move {
                let pending = controller.recv_decision().await.unwrap();
                let action = if wrong_phase {
                    DecisionAction::ReplaceBody { body: vec![1] }
                } else {
                    let mut replacement = pending.request().request_head.clone().unwrap();
                    replacement.authority = "attacker.test".into();
                    DecisionAction::ReplaceRequestHead { head: replacement }
                };
                pending.reply(command(&pending, action)).unwrap();
            });
            assert!(matches!(
                interceptor
                    .on_request_head(RequestHeadEvent {
                        context: context(),
                        head: head(),
                    })
                    .await,
                RequestHeadAction::Abort(HookAbort::Policy(_))
            ));
            controller_task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn body_replacement_is_bounded_decoded_and_audited() {
        let connector = ControlConnector::new("build").unwrap();
        let policy = ControlPolicy {
            phases: BTreeSet::from([ControlPhase::RequestBody]),
            body_limit: NonZeroUsize::new(16).unwrap(),
            hosts: BTreeSet::new(),
        };
        let mut controller = connector
            .connect(&handshake(&policy), config(), policy)
            .unwrap();
        let factory = InterceptorChainFactory::new(
            vec![InterceptorRegistration::named(
                INTERACTIVE_CONTROL_HOOK_ID,
                "Interactive controller",
                connector.interceptor_factory(),
                InterceptorRequirement::Required,
            )],
            HookLimits::default(),
        );
        let mut chain = factory
            .create_exchange(context().metadata().as_ref().clone())
            .unwrap();
        let request = match chain.request_head(head()).await.unwrap() {
            RequestHeadOutcome::Continue { head, .. } => head,
            other => panic!("unexpected request action: {other:?}"),
        };
        let mut pipeline = chain
            .request_body_pipeline(&request, BodyPipelineLimits::default())
            .await
            .unwrap();
        let controller_task = tokio::spawn(async move {
            let pending = controller.recv_decision().await.unwrap();
            assert_eq!(pending.request().phase, BreakpointPhase::RequestBody);
            assert_eq!(
                pending.request().body.as_deref(),
                Some(b"before".as_slice())
            );
            pending
                .reply(command(
                    &pending,
                    DecisionAction::ReplaceBody {
                        body: b"after".to_vec(),
                    },
                ))
                .unwrap();
        });
        assert_eq!(
            pipeline
                .process(BodyFrame::Data(Bytes::from_static(b"before")))
                .await
                .unwrap(),
            [] as [transmog_core::BodyFrame; 0]
        );
        assert_eq!(
            pipeline.finish().await.unwrap(),
            vec![BodyFrame::Data(Bytes::from_static(b"after"))]
        );
        controller_task.await.unwrap();
        let effects = chain.hook_effects();
        assert_eq!(effects.len(), 1);
        assert_eq!(
            effects[0].interceptor.id.as_str(),
            INTERACTIVE_CONTROL_HOOK_ID
        );
    }

    #[test]
    fn attachment_is_exclusive_and_capabilities_are_required() {
        let connector = ControlConnector::new("build").unwrap();
        let policy = ControlPolicy::default();
        let controller = connector
            .connect(&handshake(&policy), config(), policy.clone())
            .unwrap();
        assert!(matches!(
            connector.connect(&handshake(&policy), config(), policy.clone()),
            Err(ControlConnectionError::AlreadyAttached)
        ));
        drop(controller);
        let peer = Handshake::v0("build", policy.body_limit.get());
        assert!(matches!(
            connector.connect(&peer, config(), policy),
            Err(ControlConnectionError::MissingCapability(_))
        ));
    }

    #[tokio::test]
    async fn host_scoped_control_never_enqueues_unrelated_request_heads() {
        let connector = ControlConnector::new("build").unwrap();
        let policy = ControlPolicy {
            hosts: BTreeSet::from(["unrelated.test".into()]),
            ..ControlPolicy::default()
        };
        let mut controller = connector
            .connect(&handshake(&policy), config(), policy)
            .unwrap();
        let interceptor = connector
            .interceptor_factory()
            .create(context().metadata())
            .unwrap();
        assert!(matches!(
            interceptor
                .on_request_head(RequestHeadEvent {
                    context: context(),
                    head: head()
                })
                .await,
            RequestHeadAction::Continue
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), controller.recv_decision())
                .await
                .is_err()
        );
    }
}
