use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroUsize,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use transmog_runtime::BreakpointSentRequest;

use bytes::Bytes;
use http::{Method, uri::PathAndQuery};
use transmog_content::{
    ContentCodingStack, ContentLength, ContentLimits, ContentOutput, ContentPlan,
};
use transmog_control_model::{
    BreakpointContext, BreakpointInput, BreakpointPhase, BreakpointReason, BreakpointRequest,
    BreakpointSkipKind, ControlExchangeId, DecisionAction, EventKind,
    HeaderField as ControlHeaderField, RequestHead as ControlRequestHead,
    ResponseHead as ControlResponseHead,
};
use transmog_control_transport::{
    ControlProducer, DecisionValidator, RequestCancellation, TransportError,
};
use transmog_core::{
    BodyFrame, BodySemantics, CanonicalResponse, ClientIdentity, HeaderBlock, HttpLegVersion,
    MessageKind, RequestHead, ResponseHead, TranslationOptions, body_semantics,
    connection_nominations,
    intercept::{
        BodyEditReport, BodyHookError, BodyPlan, BoxBodyFuture, BufferedBody, BufferedBodyHandler,
        BufferedHead, ExchangeMetadata, HookAbort, HookContext, RequestBodyAction,
        RequestBodyEvent, RequestHeadAction, RequestHeadEvent, ResponseBodyAction,
        ResponseBodyEvent, ResponseHeadAction, ResponseHeadEvent,
    },
    prepare_headers,
};

use super::{
    Attachment, ControlConnector, headers_from_control, invalid_action, path_and_query,
    request_from_control, request_to_control, response_from_control, response_to_control,
};
use crate::breakpoint_rules::{
    BreakpointCapture, BreakpointDirection, BreakpointEvidence, BreakpointMatch, BreakpointMode,
    BreakpointRule, CompiledBreakpointRule, breakpoint_can_add_response_body,
    breakpoint_message_skip,
};

#[derive(Debug)]
struct LiveRule {
    authored: BreakpointRule,
    compiled: CompiledBreakpointRule,
    revision: u64,
    claim: Arc<AtomicU8>,
}

#[repr(u8)]
enum ClaimState {
    Available,
    Claimed,
    Retired,
}

impl LiveRule {
    fn reason(&self) -> BreakpointReason {
        BreakpointReason {
            id: self.authored.id.clone(),
            name: self.authored.name.clone(),
            revision: self.revision,
        }
    }

    fn claim_is_spent(&self) -> bool {
        self.claim.load(Ordering::Acquire) != ClaimState::Available as u8
    }

    fn try_claim(&self) -> bool {
        self.transition_claim(ClaimState::Available, ClaimState::Claimed)
    }

    fn release_claim(&self) {
        self.transition_claim(ClaimState::Claimed, ClaimState::Available);
    }

    fn transition_claim(&self, from: ClaimState, to: ClaimState) -> bool {
        self.claim
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[derive(Debug, Default)]
struct LiveState {
    accepting: bool,
    next_revision: u64,
    timeout: Duration,
    rules: Arc<[Arc<LiveRule>]>,
}

const RECENT_RESPONSE_FOLLOWS: usize = 128;

/// Latest state of a request explicitly released with a response pause.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponseFollowStatus {
    /// The exchange can still pause on its response.
    Waiting,
    /// The exchange ended.
    Ended,
    /// The response reached the pause but had to continue because its queue was full.
    QueueFull,
}

#[derive(Debug, Default)]
struct ResponseFollows(Mutex<VecDeque<(ControlExchangeId, ResponseFollowStatus)>>);

impl ResponseFollows {
    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, VecDeque<(ControlExchangeId, ResponseFollowStatus)>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn finish(&self, exchange_id: ControlExchangeId, outcome: ResponseFollowStatus) {
        if let Some((_, status)) = self
            .lock()
            .iter_mut()
            .find(|(id, status)| *id == exchange_id && *status == ResponseFollowStatus::Waiting)
        {
            *status = outcome;
        }
    }
}

/// Shared desktop rule admission state for one exclusive controller attachment.
#[derive(Clone, Debug, Default)]
pub struct LiveBreakpointRules {
    admission: Arc<Mutex<LiveState>>,
    response_follows: Arc<ResponseFollows>,
}

impl LiveBreakpointRules {
    fn lock(&self) -> std::sync::MutexGuard<'_, LiveState> {
        self.admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records a response follow if releasing its request succeeds.
    ///
    /// The tracker stays locked across the reply so fast responses cannot finish before the
    /// follow is registered.
    ///
    /// # Errors
    /// Returns an error from the reply.
    pub fn begin_response_follow<T, E>(
        &self,
        exchange_id: ControlExchangeId,
        reply: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let mut follows = self.response_follows.lock();
        let result = reply()?;
        if follows.len() == RECENT_RESPONSE_FOLLOWS {
            follows.pop_front();
        }
        follows.push_back((exchange_id, ResponseFollowStatus::Waiting));
        Ok(result)
    }

    /// Returns the currently tracked response follows and their latest state.
    pub fn response_follows(&self) -> Vec<(ControlExchangeId, ResponseFollowStatus)> {
        self.response_follows.lock().iter().copied().collect()
    }

    pub(super) fn end_response_follow(&self, exchange_id: ControlExchangeId) {
        self.response_follows
            .finish(exchange_id, ResponseFollowStatus::Ended);
    }

    /// Applies a prevalidated snapshot to requests admitted after this call.
    pub fn apply(
        &self,
        rules: Vec<(BreakpointRule, CompiledBreakpointRule)>,
        timeout: Duration,
        accepting: bool,
    ) {
        let mut state = self.lock();
        let previous = state
            .rules
            .iter()
            .map(|rule| (rule.authored.id.clone(), rule.clone()))
            .collect::<BTreeMap<_, _>>();
        state.rules = rules
            .into_iter()
            .map(|(authored, compiled)| {
                let old = previous.get(&authored.id);
                if let Some(old) = old.filter(|old| old.authored == authored) {
                    return old.clone();
                }
                state.next_revision = state.next_revision.saturating_add(1);
                let claim = old
                    .filter(|old| old.authored.mode == authored.mode)
                    .map_or_else(
                        || Arc::new(AtomicU8::new(ClaimState::Available as u8)),
                        |rule| rule.claim.clone(),
                    );
                Arc::new(LiveRule {
                    revision: state.next_revision,
                    authored,
                    compiled,
                    claim,
                })
            })
            .collect();
        state.timeout = timeout;
        state.accepting = accepting;
    }

    /// Returns true while automatic matching is armed.
    pub fn accepting(&self) -> bool {
        self.lock().accepting
    }

    /// Stops new automatic pauses and leaves already queued decisions intact.
    pub fn stop(&self) {
        self.lock().accepting = false;
    }

    /// Starts a new one-shot claim lifetime on a saved enabled rule.
    pub fn rearm(&self, id: &str) -> bool {
        self.rearm_with_revision(id).is_some()
    }

    /// Returns the new one-shot revision so the desktop can follow its next match.
    pub fn rearm_with_revision(&self, id: &str) -> Option<u64> {
        let mut state = self.lock();
        let index = state.rules.iter().position(|rule| {
            rule.authored.id == id
                && rule.authored.enabled
                && rule.authored.mode == BreakpointMode::Next
        })?;
        state.next_revision = state.next_revision.saturating_add(1);
        let revision = state.next_revision;
        let previous = &state.rules[index];
        let rearmed = Arc::new(LiveRule {
            revision,
            authored: previous.authored.clone(),
            compiled: previous.compiled.clone(),
            claim: Arc::new(AtomicU8::new(ClaimState::Available as u8)),
        });
        // Already admitted exchanges may still complete a claim they own.
        previous
            .claim
            .store(ClaimState::Retired as u8, Ordering::Release);
        let mut rules = state.rules.to_vec();
        rules[index] = rearmed;
        state.rules = rules.into();
        Some(revision)
    }

    /// Returns the current revision of each enabled one-shot rule.
    pub fn one_shot_revisions(&self) -> BTreeMap<String, u64> {
        self.lock()
            .rules
            .iter()
            .filter(|rule| rule.authored.enabled && rule.authored.mode == BreakpointMode::Next)
            .map(|rule| (rule.authored.id.clone(), rule.revision))
            .collect()
    }

    /// Returns the rule IDs whose current one-shot has claimed an exchange.
    pub fn spent(&self) -> Vec<String> {
        self.lock()
            .rules
            .iter()
            .filter(|rule| rule.authored.mode == BreakpointMode::Next && rule.claim_is_spent())
            .map(|rule| rule.authored.id.clone())
            .collect()
    }

    pub(super) fn admit(
        &self,
        connector: ControlConnector,
        attachment: &Attachment,
        metadata: &ExchangeMetadata,
    ) -> Option<LiveExchange> {
        let state = self.lock();
        if !state.accepting || !state.rules.iter().any(|rule| rule.authored.enabled) {
            return None;
        }
        Some(LiveExchange {
            snapshot: state.rules.clone(),
            timeout: state.timeout,
            producer: attachment.producer.clone(),
            connector,
            generation: attachment.generation,
            limit: attachment.policy.body_limit,
            metadata: metadata.clone(),
            exchange: Arc::new(Mutex::new(ExchangeRules::default())),
            response_follows: self.response_follows.clone(),
        })
    }
}

#[derive(Clone, Debug, Default)]
struct ExchangeRules {
    original_request: Option<Arc<RequestHead>>,
    process_instance: Option<Arc<str>>,
    request_http_version: Option<&'static str>,
    claimed_for_response: BTreeSet<u64>,
    pause_response: bool,
    local_response: bool,
    request_head_pause: RequestHeadPause,
    deferred_response: Option<DeferredResponseStop>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RequestHeadPause {
    #[default]
    None,
    Deferred,
    Selected,
}

impl ExchangeRules {
    fn response_body_request<'a>(&'a self, request: &'a RequestHead) -> &'a RequestHead {
        let original = self.original_request.as_deref().unwrap_or(request);
        if self.local_response || original.method.eq_ignore_ascii_case("HEAD") {
            original
        } else {
            request
        }
    }

    fn editable_empty_response(
        &self,
        request: &RequestHead,
        head: &ResponseHead,
        context: &HookContext,
    ) -> bool {
        let received = self.original_request.as_deref().unwrap_or(request);
        breakpoint_can_add_response_body(received, head)
            || (200..=599).contains(&head.status)
                && head.status != 206
                && received.method == "HEAD"
                && context
                    .extensions()
                    .get::<transmog_runtime::BreakpointTestResponseAllowed>()
                    .is_some()
    }
}

#[derive(Clone, Debug)]
pub(super) struct LiveExchange {
    snapshot: Arc<[Arc<LiveRule>]>,
    timeout: Duration,
    producer: ControlProducer,
    connector: ControlConnector,
    generation: u64,
    limit: NonZeroUsize,
    metadata: ExchangeMetadata,
    exchange: Arc<Mutex<ExchangeRules>>,
    response_follows: Arc<ResponseFollows>,
}

impl LiveExchange {
    fn lock(&self) -> std::sync::MutexGuard<'_, ExchangeRules> {
        self.exchange
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) const fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(super) async fn request_head(&self, event: RequestHeadEvent) -> RequestHeadAction {
        if self.snapshot.iter().any(|rule| {
            rule.authored.enabled && rule.authored.direction != BreakpointDirection::Request
        }) {
            self.retain_sent_request(&event.context);
        }
        let instance = event
            .context
            .extensions()
            .get::<transmog_runtime::ClientProcessInstance>()
            .map(|instance| instance.0.clone());
        let instance = match (&self.metadata.client_identity, instance) {
            (ClientIdentity::LocalProcess { pid, .. }, Some(instance)) => {
                let pid = *pid;
                tokio::task::spawn_blocking(move || {
                    (transmog_runtime::process_instance_id(pid).as_deref()
                        == Some(instance.as_ref()))
                    .then_some(instance)
                })
                .await
                .ok()
                .flatten()
            }
            _ => None,
        };
        {
            let mut state = self.lock();
            state.original_request = Some(
                event
                    .context
                    .original_request_head()
                    .unwrap_or_else(|| Arc::new(event.head.clone())),
            );
            state.process_instance = instance;
            state.request_http_version = event
                .context
                .extensions()
                .get::<transmog_runtime::ClientHttpVersion>()
                .map(|version| version.0);
        }
        let stop = self.plan(&event.head, None, &event.context, None, true);
        if !stop.message_rules.is_empty() {
            self.lock().request_head_pause = if stop.head_rules.is_empty() {
                RequestHeadPause::None
            } else {
                RequestHeadPause::Deferred
            };
            return RequestHeadAction::Continue;
        }
        if stop.head_rules.is_empty() {
            return RequestHeadAction::Continue;
        }
        self.lock().request_head_pause = RequestHeadPause::Selected;
        self.pause_request_head(
            &event.head,
            &event.context,
            &stop.head_rules,
            stop.body_unavailable_reason,
        )
        .await
    }

    fn retain_sent_request(&self, context: &HookContext) {
        let extensions = context.extensions();
        if extensions.get::<BreakpointSentRequest>().is_none() {
            extensions.insert(BreakpointSentRequest::new(
                self.connector.inner.redact_sensitive.clone(),
            ));
        }
    }

    fn follow_response(&self, context: &HookContext) {
        self.lock().pause_response = true;
        self.retain_sent_request(context);
    }

    async fn pause_request_head(
        &self,
        head: &RequestHead,
        context: &HookContext,
        rules: &[Arc<LiveRule>],
        body_unavailable_reason: Option<BreakpointSkipKind>,
    ) -> RequestHeadAction {
        let input = self.input(BreakpointPhase::RequestHead, Some(head), None, None);
        let mut stop = self.select(head, None, None, rules);
        stop.body_unavailable_reason = body_unavailable_reason;
        match self.pause(input, head, None, None, context, stop).await {
            Ok(DecisionAction::Continue) => RequestHeadAction::Continue,
            Ok(DecisionAction::ContinueAndPauseResponse) => {
                self.follow_response(context);
                RequestHeadAction::Continue
            }
            Ok(DecisionAction::ReplaceRequestHead { head: replacement }) => {
                request_from_control(replacement, head).map_or_else(
                    |reason| RequestHeadAction::Abort(HookAbort::Policy(reason)),
                    RequestHeadAction::Replace,
                )
            }
            Ok(DecisionAction::ReplaceRequestHeadAndPauseResponse { head: replacement }) => {
                self.follow_response(context);
                request_from_control(replacement, head).map_or_else(
                    |reason| RequestHeadAction::Abort(HookAbort::Policy(reason)),
                    RequestHeadAction::Replace,
                )
            }
            Ok(DecisionAction::RespondLocally {
                head: response,
                body,
            }) => self
                .local_response(response, body, head, context)
                .map_or_else(
                    |reason| RequestHeadAction::Abort(HookAbort::Policy(reason)),
                    RequestHeadAction::Respond,
                ),
            Ok(DecisionAction::Abort { reason }) | Err(reason) => {
                RequestHeadAction::Abort(HookAbort::Policy(reason))
            }
            Ok(_) => RequestHeadAction::Abort(invalid_action()),
        }
    }

    fn local_response(
        &self,
        head: ControlResponseHead,
        body: Vec<u8>,
        request: &RequestHead,
        context: &HookContext,
    ) -> Result<CanonicalResponse, String> {
        let method = self
            .lock()
            .original_request
            .as_deref()
            .unwrap_or(request)
            .method
            .clone();
        validate_local_response(&head, &body, &method)?;
        let response = CanonicalResponse::local(
            head.status,
            headers_from_control(head.headers)?,
            Bytes::from(body),
        );
        context
            .extensions()
            .insert(transmog_runtime::BreakpointLocalResponse);
        Ok(response)
    }

    pub(super) async fn response_head(&self, event: ResponseHeadEvent) -> ResponseHeadAction {
        let (follow, editable_empty) = {
            let mut state = self.lock();
            state.local_response = event.local_response;
            (
                state.pause_response,
                state.editable_empty_response(&event.request_head, &event.head, &event.context),
            )
        };
        let stop = self.plan(
            &event.request_head,
            Some(&event.head),
            &event.context,
            event.local_body_length,
            false,
        );
        if follow || !stop.message_rules.is_empty() {
            self.lock().deferred_response = Some(DeferredResponseStop {
                wire_head: event.head,
                plan: stop,
                editable_empty,
            });
            return ResponseHeadAction::Continue;
        }
        if stop.head_rules.is_empty() {
            event.context.extensions().remove::<BreakpointSentRequest>();
            return ResponseHeadAction::Continue;
        }
        self.pause_response_head(
            &event.request_head,
            &event.head,
            &event.head,
            &event.context,
            &stop.head_rules,
            None,
        )
        .await
    }

    async fn pause_empty_response(
        &self,
        event: &ResponseHeadEvent,
        wire_head: &ResponseHead,
        plan: StopPlan,
    ) -> ResponseHeadAction {
        let head = &event.head;
        let request = &event.request_head;
        let head_request = self
            .lock()
            .original_request
            .as_deref()
            .unwrap_or(request)
            .method
            .eq_ignore_ascii_case("HEAD");
        let mut stop = self.select(
            request,
            Some(wire_head),
            Some((&[], &head.headers)),
            plan.head_rules.iter().chain(&plan.message_rules),
        );
        let editable = stop.forced
            || stop
                .rules
                .iter()
                .any(|rule| rule.authored.capture == BreakpointCapture::Message);
        if editable {
            stop.body_unavailable_reason = None;
            stop.empty_response_at_headers = true;
        }
        let (phase, body) = if editable {
            (BreakpointPhase::ResponseMessage, Some([].as_slice()))
        } else {
            (BreakpointPhase::ResponseHead, None)
        };
        let input = self.input(phase, None, Some(head), body);
        let action = self
            .pause(input, request, Some(head), None, &event.context, stop)
            .await;
        let edited = match action {
            Ok(DecisionAction::Continue) => return ResponseHeadAction::Continue,
            Ok(DecisionAction::ReplaceResponseHead { head: replacement }) => {
                response_from_control(replacement, head).map(ResponseHeadAction::Replace)
            }
            Ok(DecisionAction::ReplaceResponseMessage {
                head: replacement,
                body,
            }) => replace_empty_response(head, replacement, body.unwrap_or_default(), head_request),
            Ok(DecisionAction::SendTestResponse {
                head: replacement,
                body,
            }) => {
                event
                    .context
                    .extensions()
                    .insert(transmog_runtime::BreakpointTestResponse::new(
                        replacement.status,
                        &head.headers,
                    ));
                replace_empty_response(head, Some(replacement), body, head_request)
            }
            Ok(DecisionAction::Abort { reason }) | Err(reason) => Err(reason),
            Ok(_) => return ResponseHeadAction::Abort(invalid_action()),
        };
        edited.unwrap_or_else(|reason| ResponseHeadAction::Abort(HookAbort::Policy(reason)))
    }

    pub(super) fn needs_response_head_finalization(&self) -> bool {
        self.lock().deferred_response.is_some()
    }

    pub(super) async fn response_head_finalized(
        &self,
        event: ResponseHeadEvent,
    ) -> ResponseHeadAction {
        let editable_empty = {
            let mut state = self.lock();
            state.local_response = event.local_response;
            state.editable_empty_response(&event.request_head, &event.head, &event.context)
                || (state
                    .deferred_response
                    .as_ref()
                    .is_some_and(|stop| stop.editable_empty)
                    && (200..=599).contains(&event.head.status)
                    && event.local_body_length.unwrap_or(0) == 0)
        };
        let reason = self.message_skip(
            &event.request_head,
            Some(&event.head),
            &event.context,
            event.local_body_length,
        );
        let supported_coding = response_coding_supported(&event.head.headers);
        let deferred = {
            let mut state = self.lock();
            if !editable_empty
                && reason.is_none()
                && state
                    .deferred_response
                    .as_ref()
                    .is_none_or(|stop| !stop.plan.message_rules.is_empty() || supported_coding)
            {
                return ResponseHeadAction::Continue;
            }
            state.deferred_response.take()
        };
        let Some(deferred) = deferred else {
            return ResponseHeadAction::Continue;
        };
        if editable_empty {
            return self
                .pause_empty_response(&event, &deferred.wire_head, deferred.plan)
                .await;
        }
        if let Some(reason) = reason {
            self.skip(
                BreakpointPhase::ResponseMessage,
                reason,
                &deferred.plan.message_rules,
            );
        }
        self.pause_response_head(
            &event.request_head,
            &event.head,
            &deferred.wire_head,
            &event.context,
            &deferred.plan.head_rules,
            Some(reason.unwrap_or(BreakpointSkipKind::UnsupportedBody)),
        )
        .await
    }

    async fn pause_response_head(
        &self,
        request: &RequestHead,
        head: &ResponseHead,
        wire_head: &ResponseHead,
        context: &HookContext,
        rules: &[Arc<LiveRule>],
        body_unavailable_reason: Option<BreakpointSkipKind>,
    ) -> ResponseHeadAction {
        let input = self.input(BreakpointPhase::ResponseHead, None, Some(head), None);
        let mut stop = self.select(request, Some(wire_head), None, rules);
        stop.body_unavailable_reason = body_unavailable_reason;
        match self
            .pause(input, request, Some(wire_head), None, context, stop)
            .await
        {
            Ok(DecisionAction::Continue) => ResponseHeadAction::Continue,
            Ok(DecisionAction::ReplaceResponseHead { head: replacement }) => {
                response_from_control(replacement, head).map_or_else(
                    |reason| ResponseHeadAction::Abort(HookAbort::Policy(reason)),
                    ResponseHeadAction::Replace,
                )
            }
            Ok(DecisionAction::Abort { reason }) | Err(reason) => {
                ResponseHeadAction::Abort(HookAbort::Policy(reason))
            }
            Ok(_) => ResponseHeadAction::Abort(invalid_action()),
        }
    }

    pub(super) fn request_body(&self, event: RequestBodyEvent) -> RequestBodyAction {
        let request_head_pause = self.lock().request_head_pause;
        if request_head_pause == RequestHeadPause::Selected {
            return RequestBodyAction::pass_through();
        }
        let stop = self.plan(&event.head, None, &event.context, None, false);
        // A one-time body rule can be claimed elsewhere after we defer the header stop.
        if stop.message_rules.is_empty()
            && (request_head_pause != RequestHeadPause::Deferred || stop.head_rules.is_empty())
        {
            return RequestBodyAction::pass_through();
        }
        RequestBodyAction::decoded_if_supported(self.body_plan(
            event.context,
            BufferedHead::Request(event.head.clone()),
            event.head,
            None,
            stop,
        ))
    }

    pub(super) fn response_body(&self, event: ResponseBodyEvent) -> ResponseBodyAction {
        let deferred = {
            let mut state = self.lock();
            state.local_response = event.local_response;
            state.deferred_response.take()
        };
        let Some(deferred) = deferred else {
            return ResponseBodyAction::pass_through();
        };
        ResponseBodyAction::decoded_if_supported(self.body_plan(
            event.context,
            BufferedHead::Response(event.response_head),
            event.request_head,
            Some(deferred.wire_head),
            deferred.plan,
        ))
    }

    fn body_plan(
        &self,
        context: HookContext,
        wire_head: BufferedHead,
        request: RequestHead,
        response: Option<ResponseHead>,
        stop: StopPlan,
    ) -> BodyPlan {
        BodyPlan::Buffer {
            limit: self.limit,
            handler: Box::new(LiveBodyHandler {
                live: self.clone(),
                context,
                wire_head,
                request,
                response,
                head_rules: stop.head_rules,
                message_rules: stop.message_rules,
                body_unavailable_reason: stop.body_unavailable_reason,
                report: None,
            }),
        }
    }

    fn plan(
        &self,
        request: &RequestHead,
        response: Option<&ResponseHead>,
        context: &HookContext,
        local_body_length: Option<u64>,
        report_skip: bool,
    ) -> StopPlan {
        // One admission snapshot spans both directions; a later rule save cannot
        // replace it halfway through a reused connection's exchange.
        let state = self.lock();
        let original = state.original_request.as_deref().unwrap_or(request);
        let evidence = self.evidence(original, response, &state, None);
        let mut head_rules = Vec::new();
        let mut message_rules = Vec::new();
        for rule in self.snapshot.iter().filter(|rule| rule.authored.enabled) {
            let direction = rule.authored.direction;
            if (response.is_some() && direction == BreakpointDirection::Request)
                || (response.is_none() && direction == BreakpointDirection::Response)
            {
                continue;
            }

            let paired = response.is_some()
                && direction == BreakpointDirection::Both
                && rule.authored.mode == BreakpointMode::Next;
            if paired {
                if !state.claimed_for_response.contains(&rule.revision) {
                    continue;
                }
            } else if rule.authored.mode == BreakpointMode::Next && rule.claim_is_spent() {
                continue;
            }

            match rule.authored.capture {
                BreakpointCapture::Head
                    if paired || rule.compiled.matches(&evidence) == BreakpointMatch::Match =>
                {
                    head_rules.push(rule.clone());
                }
                BreakpointCapture::Message
                    if paired || rule.compiled.could_match_with_body(&evidence) =>
                {
                    message_rules.push(rule.clone());
                }
                _ => {}
            }
        }
        drop(state);
        let body_unavailable_reason = (response.is_none() && !message_rules.is_empty())
            .then(|| self.message_skip(request, response, context, local_body_length))
            .flatten();
        if let Some(reason) = body_unavailable_reason {
            if report_skip {
                self.skip(
                    Self::message_phase(response.is_some()),
                    reason,
                    &message_rules,
                );
            }
            message_rules.clear();
        }
        StopPlan {
            head_rules,
            message_rules,
            body_unavailable_reason,
        }
    }

    fn message_skip(
        &self,
        request: &RequestHead,
        response: Option<&ResponseHead>,
        context: &HookContext,
        local_body_length: Option<u64>,
    ) -> Option<BreakpointSkipKind> {
        let state = self.lock();
        let headers = response.map_or(&request.headers, |head| &head.headers);
        let wire_size = if response.is_some() {
            local_body_length.or_else(|| {
                context
                    .extensions()
                    .get::<transmog_runtime::UpstreamResponseEndedAtHeaders>()
                    .is_some()
                    .then_some(0)
            })
        } else {
            self.metadata.client_body_length
        };
        let body_request = if response.is_some() {
            state.response_body_request(request)
        } else {
            request
        };
        if response
            .is_some_and(|response| state.editable_empty_response(request, response, context))
        {
            return None;
        }
        breakpoint_message_skip(body_request, response, headers, wire_size, self.limit)
    }

    fn evidence<'a>(
        &'a self,
        request: &'a RequestHead,
        response: Option<&'a ResponseHead>,
        state: &'a ExchangeRules,
        body: Option<(&'a [u8], &'a HeaderBlock)>,
    ) -> BreakpointEvidence<'a> {
        BreakpointEvidence {
            request,
            request_method_known: true,
            request_headers_known: true,
            response,
            body: body.map(|(bytes, _)| bytes),
            body_size_known: body.is_some(),
            body_headers: body.map(|(_, headers)| headers),
            client_addr: Some(self.metadata.client_addr.ip()),
            caller: Some(&self.metadata.client_identity),
            process_instance: state.process_instance.as_deref(),
            http_version: state.request_http_version,
        }
    }

    const fn message_phase(response: bool) -> BreakpointPhase {
        if response {
            BreakpointPhase::ResponseMessage
        } else {
            BreakpointPhase::RequestMessage
        }
    }

    fn input(
        &self,
        phase: BreakpointPhase,
        request: Option<&RequestHead>,
        response: Option<&ResponseHead>,
        body: Option<&[u8]>,
    ) -> BreakpointInput {
        BreakpointInput {
            exchange_id: ControlExchangeId(self.metadata.exchange_id.0),
            phase,
            request_head: request.map(request_to_control),
            response_head: response.map(response_to_control),
            body: body.map(<[u8]>::to_vec),
        }
    }

    fn select<'a>(
        &self,
        request: &RequestHead,
        response: Option<&ResponseHead>,
        body: Option<(&[u8], &HeaderBlock)>,
        candidates: impl IntoIterator<Item = &'a Arc<LiveRule>>,
    ) -> MatchedStop {
        let mut state = self.lock();
        let original = state.original_request.as_deref().unwrap_or(request);
        let evidence = self.evidence(original, response, &state, body);
        let mut stop = MatchedStop {
            rules: Vec::new(),
            new_claims: Vec::new(),
            forced: response.is_some() && state.pause_response,
            can_edit_response_range: false,
            empty_response_at_headers: false,
            body_unavailable_reason: None,
        };
        let mut unreadable = Vec::new();
        for rule in candidates {
            let paired = response.is_some() && state.claimed_for_response.contains(&rule.revision);
            if !paired {
                match rule.compiled.matches(&evidence) {
                    BreakpointMatch::Match => {}
                    BreakpointMatch::Unknown
                        if body.is_some()
                            && rule.authored.capture == BreakpointCapture::Message
                            && !(rule.authored.mode == BreakpointMode::Next
                                && rule.claim_is_spent())
                            && rule.compiled.could_match_with_body(&evidence) =>
                    {
                        unreadable.push(rule.clone());
                        continue;
                    }
                    _ => continue,
                }
            }
            if !paired && rule.authored.mode == BreakpointMode::Next {
                if !rule.try_claim() {
                    continue;
                }
                stop.new_claims.push(rule.clone());
            }
            stop.rules.push(rule.clone());
        }
        state.claimed_for_response.extend(
            stop.new_claims
                .iter()
                .filter(|rule| rule.authored.direction == BreakpointDirection::Both)
                .map(|rule| rule.revision),
        );
        drop(state);
        if !unreadable.is_empty() {
            stop.body_unavailable_reason = Some(BreakpointSkipKind::UnreadableBodyEvidence);
            self.skip(
                Self::message_phase(response.is_some()),
                BreakpointSkipKind::UnsupportedBody,
                &unreadable,
            );
        }
        stop
    }

    async fn pause(
        &self,
        input: BreakpointInput,
        request: &RequestHead,
        response: Option<&ResponseHead>,
        wire_headers: Option<&HeaderBlock>,
        context: &HookContext,
        stop: MatchedStop,
    ) -> Result<DecisionAction, String> {
        let sent_request =
            response.and_then(|_| context.extensions().remove::<BreakpointSentRequest>());
        if stop.rules.is_empty() && !stop.forced {
            return Ok(DecisionAction::Continue);
        }

        let mut break_context = self.summary(
            request,
            response,
            wire_headers,
            input.body.as_ref().map(Vec::len),
            stop.rules.iter().map(|rule| rule.reason()).collect(),
        );
        if input.phase == BreakpointPhase::ResponseMessage {
            break_context.allow_test_response_body = context
                .extensions()
                .get::<transmog_runtime::BreakpointTestResponseAllowed>()
                .is_some();
            if stop.empty_response_at_headers {
                // Representation headers on a contentless response describe other bytes.
                break_context.empty_response_at_headers = true;
                break_context.response_body_method = Some(break_context.method.clone());
                break_context.body_encodings.clear();
                break_context.wire_body_size = Some(0);
            }
        }
        break_context.body_unavailable_reason = stop.body_unavailable_reason;
        if let Some(snapshot) = sent_request
            && let Some(sent) = snapshot.head()
        {
            break_context.sent_request = Some(request_to_control(&sent));
            break_context.sent_request_redactions = sent
                .headers
                .iter()
                .enumerate()
                .filter(|(_, field)| field.is_redacted())
                .map(|(index, field)| (index, field.original_value_bytes()))
                .collect();
        }
        let _timing = context.measure_work("pause", "Breakpoint decision");
        let cancellation = RequestCancellation::new();
        let phase = input.phase;
        let validator: DecisionValidator = if stop.can_edit_response_range {
            validate_breakpoint_action
        } else {
            validate_breakpoint_action_without_range_edit
        };
        let result = tokio::select! {
            biased;
            result = self.producer.request_with_context(input, break_context, self.timeout, Some(validator), &cancellation) => result,
            () = context.cancellation().cancelled() => {
                cancellation.cancel();
                Err(TransportError::Cancelled)
            }
        };
        match result {
            Ok(action) => Ok(action),
            Err(TransportError::Saturated) => {
                {
                    let mut state = self.lock();
                    for rule in stop.new_claims {
                        state.claimed_for_response.remove(&rule.revision);
                        rule.release_claim();
                    }
                }
                if stop.forced {
                    self.response_follows.finish(
                        ControlExchangeId(self.metadata.exchange_id.0),
                        ResponseFollowStatus::QueueFull,
                    );
                }
                self.publish_skip(phase, BreakpointSkipKind::QueueFull, &stop.rules);
                Ok(DecisionAction::Continue)
            }
            Err(TransportError::TimedOut) => Err("Request closed when time ran out".into()),
            Err(TransportError::Cancelled) => {
                Err("Interactive decision cancelled with its exchange".into())
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn summary(
        &self,
        request: &RequestHead,
        response: Option<&ResponseHead>,
        wire_headers: Option<&HeaderBlock>,
        body_size: Option<usize>,
        matched_rules: Vec<BreakpointReason>,
    ) -> BreakpointContext {
        let target = self.metadata.original_target.as_target();
        let headers = response.map_or(&request.headers, |head| &head.headers);
        let wire_headers = wire_headers.unwrap_or(headers);
        let state = self.lock();
        let method = &state.original_request.as_deref().unwrap_or(request).method;
        let response_body_method =
            response.map(|_| state.response_body_request(request).method.clone());
        let caller = match &self.metadata.client_identity {
            ClientIdentity::LocalProcess { pid, name } => {
                Some(name.clone().unwrap_or_else(|| format!("Process {pid}")))
            }
            ClientIdentity::LocalUnknown => None,
            ClientIdentity::Remote => Some(self.metadata.client_addr.ip().to_string()),
        };
        let body_encodings: Vec<String> = wire_headers
            .iter()
            .filter(|field| field.name_eq("content-encoding"))
            .filter_map(|field| std::str::from_utf8(field.value()).ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("identity"))
            .map(str::to_owned)
            .collect();
        let wire_body_size = content_length(wire_headers).or_else(|| {
            body_encodings
                .is_empty()
                .then_some(body_size)
                .flatten()
                .map(|size| size as u64)
        });
        BreakpointContext {
            method: method.clone(),
            scheme: target.scheme.clone(),
            host: target.host.clone(),
            authority: Some(target.authority.clone()),
            port: target.port,
            effective_method: Some(request.method.clone()),
            response_body_method,
            allow_test_response_body: false,
            empty_response_at_headers: false,
            sent_request: None,
            sent_request_redactions: Vec::new(),
            redact_draft_headers: self.connector.inner.redact_sensitive.enabled(),
            path_and_query: path_and_query(&target.path, target.query.as_deref()),
            status: response.map(|head| head.status),
            caller,
            matched_rules,
            caller_instance: state.process_instance.as_ref().map(ToString::to_string),
            content_type: headers
                .iter()
                .find(|field| field.name_eq("content-type"))
                .and_then(|field| std::str::from_utf8(field.value()).ok())
                .map(str::to_owned),
            body_encodings,
            wire_body_size,
            body_unavailable_reason: None,
        }
    }

    fn skip(&self, phase: BreakpointPhase, reason: BreakpointSkipKind, rules: &[Arc<LiveRule>]) {
        if !rules.is_empty() {
            self.publish_skip(phase, reason, rules);
        }
    }

    fn publish_skip(
        &self,
        phase: BreakpointPhase,
        reason: BreakpointSkipKind,
        rules: &[Arc<LiveRule>],
    ) {
        self.connector.publish_skip(
            self.generation,
            ControlExchangeId(self.metadata.exchange_id.0),
            EventKind::BreakpointSkipped {
                phase,
                reason,
                matched_rules: rules.iter().map(|rule| rule.reason()).collect(),
            },
        );
    }
}

#[derive(Clone, Debug)]
struct DeferredResponseStop {
    wire_head: ResponseHead,
    plan: StopPlan,
    editable_empty: bool,
}

#[derive(Clone, Debug)]
struct StopPlan {
    head_rules: Vec<Arc<LiveRule>>,
    message_rules: Vec<Arc<LiveRule>>,
    body_unavailable_reason: Option<BreakpointSkipKind>,
}

struct MatchedStop {
    rules: Vec<Arc<LiveRule>>,
    new_claims: Vec<Arc<LiveRule>>,
    forced: bool,
    can_edit_response_range: bool,
    empty_response_at_headers: bool,
    body_unavailable_reason: Option<BreakpointSkipKind>,
}

fn content_length(headers: &HeaderBlock) -> Option<u64> {
    headers
        .iter()
        .find(|field| field.name_eq("content-length"))
        .and_then(|field| std::str::from_utf8(field.value()).ok())
        .and_then(|value| value.trim().parse().ok())
}

fn response_coding_supported(headers: &HeaderBlock) -> bool {
    ContentCodingStack::from_headers(headers, ContentLimits::default().max_coding_layers()).is_ok()
}

struct LiveBodyHandler {
    live: LiveExchange,
    context: HookContext,
    wire_head: BufferedHead,
    request: RequestHead,
    response: Option<ResponseHead>,
    head_rules: Vec<Arc<LiveRule>>,
    message_rules: Vec<Arc<LiveRule>>,
    body_unavailable_reason: Option<BreakpointSkipKind>,
    report: Option<BodyEditReport>,
}

impl BufferedBodyHandler for LiveBodyHandler {
    fn report(&self) -> Option<BodyEditReport> {
        self.report.clone()
    }

    fn edits_head(&self) -> bool {
        true
    }

    fn edits_request_line(&self) -> bool {
        self.response.is_none()
    }

    fn interactive_decision_timeout(&self) -> Option<Duration> {
        Some(self.live.timeout)
    }

    fn skip_on_overflow(&self) -> bool {
        true
    }

    fn skipped_on_overflow(&mut self) {
        self.body_unavailable_reason = Some(BreakpointSkipKind::BodyTooLarge);
        if self.response.is_some() && !self.has_head_fallback() {
            self.context.extensions().remove::<BreakpointSentRequest>();
        }
        self.live.skip(
            LiveExchange::message_phase(self.response.is_some()),
            BreakpointSkipKind::BodyTooLarge,
            &self.message_rules,
        );
    }

    fn skipped_unsupported_encoding(&mut self) {
        self.body_unavailable_reason = Some(BreakpointSkipKind::UnsupportedBody);
        if self.response.is_some() && !self.has_head_fallback() {
            self.context.extensions().remove::<BreakpointSentRequest>();
        }
        self.live.skip(
            LiveExchange::message_phase(self.response.is_some()),
            BreakpointSkipKind::UnsupportedBody,
            &self.message_rules,
        );
    }

    fn has_head_fallback(&self) -> bool {
        !self.head_rules.is_empty() || self.response.is_some() && self.live.lock().pause_response
    }

    fn on_skipped_body(
        &mut self,
        head: BufferedBody,
    ) -> BoxBodyFuture<'_, Result<BufferedBody, BodyHookError>> {
        Box::pin(async move {
            match head.head() {
                Some(BufferedHead::Request(request)) => {
                    match self
                        .live
                        .pause_request_head(
                            request,
                            &self.context,
                            &self.head_rules,
                            self.body_unavailable_reason,
                        )
                        .await
                    {
                        RequestHeadAction::Continue => Ok(head),
                        RequestHeadAction::Replace(edited) => {
                            Ok(head.with_head(BufferedHead::Request(edited)))
                        }
                        RequestHeadAction::Respond(response) => {
                            Ok(head.with_local_response(response))
                        }
                        RequestHeadAction::Abort(reason) => Err(BodyHookError::Abort(reason)),
                        _ => Err(BodyHookError::Abort(invalid_action())),
                    }
                }
                Some(BufferedHead::Response(response)) => {
                    match self
                        .live
                        .pause_response_head(
                            &self.request,
                            response,
                            self.response.as_ref().unwrap_or(response),
                            &self.context,
                            &self.head_rules,
                            self.body_unavailable_reason,
                        )
                        .await
                    {
                        ResponseHeadAction::Continue => Ok(head),
                        ResponseHeadAction::Replace(edited) => {
                            Ok(head.with_head(BufferedHead::Response(edited)))
                        }
                        ResponseHeadAction::Abort(reason) => Err(BodyHookError::Abort(reason)),
                        ResponseHeadAction::Respond { .. } => {
                            Err(BodyHookError::Abort(invalid_action()))
                        }
                    }
                }
                None => Err(BodyHookError::Abort(invalid_action())),
            }
        })
    }

    fn on_body(
        &mut self,
        body: BufferedBody,
    ) -> BoxBodyFuture<'_, Result<BufferedBody, BodyHookError>> {
        Box::pin(async move {
            let request = match body.head() {
                Some(BufferedHead::Request(head)) => head,
                _ => &self.request,
            };
            let response = match body.head() {
                Some(BufferedHead::Response(head)) => Some(head),
                _ => self.response.as_ref(),
            };
            let (action, uses_wire_head) = self.pause_buffered(&body, request, response).await?;
            let action = as_buffered_action(action);
            if matches!(
                &action,
                DecisionAction::ContinueAndPauseResponse
                    | DecisionAction::ReplaceRequestMessageAndPauseResponse { .. }
            ) {
                self.live.follow_response(&self.context);
            }
            match action {
                DecisionAction::Continue | DecisionAction::ContinueAndPauseResponse => Ok(body),
                DecisionAction::ReplaceRequestMessageAndPauseResponse {
                    head,
                    body: replacement,
                }
                | DecisionAction::ReplaceRequestMessage {
                    head,
                    body: replacement,
                } => {
                    let head = head
                        .map(|head| request_from_control(head, request))
                        .transpose()
                        .map_err(aborted)?;
                    edit_body(
                        &body,
                        self.live.limit,
                        head.map(BufferedHead::Request),
                        replacement,
                        uses_wire_head,
                        body.trailers(),
                    )
                }
                DecisionAction::ReplaceResponseMessage {
                    head,
                    body: replacement,
                } => {
                    let (edited, report) = self.replace_buffered_response(
                        &body,
                        response,
                        head,
                        replacement,
                        uses_wire_head,
                        false,
                    )?;
                    if report.is_some() {
                        self.report = report;
                    }
                    Ok(edited)
                }
                DecisionAction::SendTestResponse {
                    head,
                    body: replacement,
                } => {
                    let test_response = transmog_runtime::BreakpointTestResponse::new(
                        head.status,
                        self.wire_head.headers(),
                    );
                    let (edited, report) = self.replace_buffered_response(
                        &body,
                        response,
                        Some(head),
                        Some(replacement),
                        uses_wire_head,
                        true,
                    )?;
                    if report.is_some() {
                        self.report = report;
                    }
                    self.context.extensions().insert(test_response);
                    Ok(edited)
                }
                DecisionAction::RespondLocally {
                    head,
                    body: replacement,
                } => {
                    let response = self
                        .live
                        .local_response(head, replacement, request, &self.context)
                        .map_err(aborted)?;
                    Ok(body.with_local_response(response))
                }
                DecisionAction::Abort { reason } => Err(aborted(reason)),
                _ => Err(BodyHookError::Abort(invalid_action())),
            }
        })
    }
}

impl LiveBodyHandler {
    fn response_for_edit<'a>(
        &'a self,
        response: Option<&'a ResponseHead>,
        uses_wire_head: bool,
    ) -> Result<&'a ResponseHead, BodyHookError> {
        match &self.wire_head {
            BufferedHead::Response(head) if uses_wire_head => Some(head),
            _ => response,
        }
        .ok_or_else(|| BodyHookError::Abort(invalid_action()))
    }

    fn replace_buffered_response(
        &self,
        body: &BufferedBody,
        response: Option<&ResponseHead>,
        head: Option<ControlResponseHead>,
        replacement: Option<Vec<u8>>,
        uses_wire_head: bool,
        test_response: bool,
    ) -> Result<(BufferedBody, Option<BodyEditReport>), BodyHookError> {
        let current = self.response_for_edit(response, uses_wire_head)?;
        let changed_length = replacement
            .as_deref()
            .filter(|bytes| *bytes != body.data().as_ref())
            .map(<[u8]>::len);
        let mut head = head
            .map(|head| response_from_control(head, current))
            .transpose()
            .map_err(aborted)?;
        if test_response || changed_length.is_some() {
            let edited = head.get_or_insert_with(|| current.clone());
            edited.headers = without_inherited_validators(&edited.headers, &current.headers);
        }
        let report = changed_length.map(|length| body_edit_report(body.data().len(), length));
        let edited = edit_body(
            body,
            self.live.limit,
            head.map(BufferedHead::Response),
            replacement,
            uses_wire_head,
            if test_response { None } else { body.trailers() },
        )?;
        Ok((edited, report))
    }

    async fn pause_buffered(
        &self,
        body: &BufferedBody,
        request: &RequestHead,
        response: Option<&ResponseHead>,
    ) -> Result<(DecisionAction, bool), BodyHookError> {
        let wire_response = self.response.as_ref();
        let wire_headers = wire_response.map_or(&self.request.headers, |head| &head.headers);
        let message_headers = response.map_or(&request.headers, |head| &head.headers);
        // Decoded heads omit framing and representation metadata. Match
        // the original response evidence used to admit this body plan.
        let mut stop = self.live.select(
            request,
            wire_response,
            Some((body.data().as_ref(), message_headers)),
            self.head_rules.iter().chain(&self.message_rules),
        );
        stop.can_edit_response_range = body.is_sole_optional_editor()
            && self
                .wire_head
                .headers()
                .values("content-encoding")
                .all(|value| {
                    value
                        .split(|byte| *byte == b',')
                        .all(|coding| coding.trim_ascii().eq_ignore_ascii_case(b"identity"))
                });
        let captures_body = stop.forced
            || stop
                .rules
                .iter()
                .any(|rule| rule.authored.capture == BreakpointCapture::Message);
        stop.body_unavailable_reason = if captures_body {
            None
        } else {
            stop.body_unavailable_reason
                .or(self.body_unavailable_reason)
        };
        let phase = match (response.is_some(), captures_body) {
            (false, false) => BreakpointPhase::RequestHead,
            (true, false) => BreakpointPhase::ResponseHead,
            (is_response, true) => LiveExchange::message_phase(is_response),
        };
        // A sole followed response editor can forward the original representation and
        // honor edits to its headers, even though the body shown here is decoded.
        let uses_wire_head = !captures_body || stop.forced && body.is_sole_optional_editor();
        let (request_input, response_input) = if uses_wire_head {
            match &self.wire_head {
                BufferedHead::Request(head) => (Some(head), None),
                BufferedHead::Response(head) => (None, Some(head)),
            }
        } else {
            (response.is_none().then_some(request), response)
        };
        let input = self.live.input(
            phase,
            request_input,
            response_input,
            captures_body.then_some(body.data().as_ref()),
        );
        self.live
            .pause(
                input,
                request,
                if captures_body {
                    response
                } else {
                    wire_response
                },
                Some(wire_headers),
                &self.context,
                stop,
            )
            .await
            .map(|action| (action, uses_wire_head))
            .map_err(aborted)
    }
}

fn as_buffered_action(action: DecisionAction) -> DecisionAction {
    match action {
        DecisionAction::ReplaceRequestHead { head } => DecisionAction::ReplaceRequestMessage {
            head: Some(head),
            body: None,
        },
        DecisionAction::ReplaceRequestHeadAndPauseResponse { head } => {
            DecisionAction::ReplaceRequestMessageAndPauseResponse {
                head: Some(head),
                body: None,
            }
        }
        DecisionAction::ReplaceResponseHead { head } => DecisionAction::ReplaceResponseMessage {
            head: Some(head),
            body: None,
        },
        action => action,
    }
}

fn edit_body(
    body: &BufferedBody,
    limit: NonZeroUsize,
    head: Option<BufferedHead>,
    replacement: Option<Vec<u8>>,
    wire_head_edit: bool,
    trailers: Option<&HeaderBlock>,
) -> Result<BufferedBody, BodyHookError> {
    let data = replacement.map_or_else(|| body.data().clone(), Bytes::from);
    let edited = BufferedBody::try_new(limit.get(), data, trailers.cloned())?;
    let wire_head_edit = wire_head_edit && head.is_some();
    Ok(match head.or_else(|| body.head().cloned()) {
        Some(head) if wire_head_edit => edited.with_wire_head(head),
        Some(head) => edited.with_head(head),
        None => edited,
    })
}

fn without_inherited_validators(edited: &HeaderBlock, original: &HeaderBlock) -> HeaderBlock {
    HeaderBlock::from_fields(
        edited
            .iter()
            .filter(|field| {
                !["etag", "last-modified"].iter().any(|name| {
                    field.name_eq(name) && original.values(name).any(|value| value == field.value())
                })
            })
            .cloned()
            .collect(),
    )
}

fn body_edit_report(before: usize, after: usize) -> BodyEditReport {
    BodyEditReport {
        outcome: "applied".into(),
        matches: None,
        replacements: 1,
        before_bytes: Some(before),
        after_bytes: Some(after),
        before_sha256: None,
        after_sha256: None,
    }
}

fn replace_empty_response(
    original: &ResponseHead,
    replacement: Option<ControlResponseHead>,
    body: Vec<u8>,
    head_request: bool,
) -> Result<ResponseHeadAction, String> {
    let mut head = replacement
        .map(|head| response_from_control(head, original))
        .transpose()?
        .unwrap_or_else(|| original.clone());
    if body.is_empty()
        && (head_request || body_semantics("GET", head.status) == BodySemantics::Forbidden)
    {
        return Ok(ResponseHeadAction::Replace(head));
    }

    // A 304 can describe a cached representation, including its original
    // coding and length. Newly authored bytes have neither of those properties.
    head.headers = without_inherited_validators(&head.headers, &original.headers);
    for name in ["content-encoding", "transfer-encoding", "trailer"] {
        head.headers.remove_all(name);
    }
    let content = ContentPlan::for_body_pipeline(
        &head.headers,
        ContentOutput::Identity,
        ContentLimits::default(),
        true,
    )
    .map_err(|error| error.to_string())?;
    head.headers = content.headers_after_message_edit(
        &head.headers,
        ContentLength::Known(body.len() as u64),
        false,
    );
    let body_edit = (!body.is_empty()).then(|| body_edit_report(0, body.len()));
    Ok(ResponseHeadAction::Respond {
        response: CanonicalResponse {
            head,
            body: (!body.is_empty())
                .then(|| BodyFrame::Data(Bytes::from(body)))
                .into_iter()
                .collect(),
        },
        body_edit,
        preserve_origin: true,
    })
}

fn aborted(reason: String) -> BodyHookError {
    BodyHookError::Abort(HookAbort::Policy(reason))
}

fn validate_local_response(
    head: &ControlResponseHead,
    body: &[u8],
    request_method: &str,
) -> Result<(), String> {
    validate_status(head.status)?;
    if head.status == 206 {
        return Err("A 206 needs a complete response pause to verify the final byte range. Choose a different status for this local response".into());
    }
    if !body.is_empty() && body_semantics(request_method, head.status) == BodySemantics::Forbidden {
        return Err("This response needs an empty body".into());
    }
    if head.headers.iter().any(|field| managed_header(&field.name)) {
        return Err("Remove framing and content encoding headers from the local response".into());
    }
    validate_headers(&head.headers, &[], MessageKind::Response)
}

const MANAGED_HEADERS: &[&str] = &["content-length", "transfer-encoding", "content-encoding"];

fn managed_header(name: &str) -> bool {
    MANAGED_HEADERS
        .iter()
        .any(|field| name.eq_ignore_ascii_case(field))
}

fn validate_status(status: u16) -> Result<(), String> {
    if (200..=599).contains(&status) {
        Ok(())
    } else {
        Err("Enter a final HTTP status from 200 to 599".into())
    }
}

fn validate_headers(
    headers: &[ControlHeaderField],
    original: &[ControlHeaderField],
    kind: MessageKind,
) -> Result<(), String> {
    if headers.len() > 1024
        || headers
            .iter()
            .map(|field| field.name.len().saturating_add(field.value.len()))
            .try_fold(0_usize, usize::checked_add)
            .is_none_or(|size| size > 256 * 1024)
    {
        return Err("The edited headers exceed the 256 KiB or 1024-field limit".into());
    }
    let source = headers_from_control(headers.to_vec())?;
    let original_connection = headers_from_control(
        original
            .iter()
            .filter(|field| field.name.eq_ignore_ascii_case("connection"))
            .cloned()
            .collect(),
    )?;
    let nominations = connection_nominations(&source).map_err(|error| error.to_string())?;
    let original_nominations = connection_nominations(&original_connection).unwrap_or_default();
    let added = |name: &str| {
        nominations.contains(name.as_bytes()) && !original_nominations.contains(name.as_bytes())
    };
    if MANAGED_HEADERS.iter().any(|name| added(name)) {
        return Err("Connection cannot remove framing or content encoding headers".into());
    }
    if kind == MessageKind::Request && added("host") {
        return Err("Connection cannot remove the Host header".into());
    }
    prepare_headers(
        &source,
        TranslationOptions {
            destination: HttpLegVersion::Http1,
            kind,
            body_modified: false,
            force_identity_encoding: false,
        },
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn validate_managed_headers(
    old: &[ControlHeaderField],
    new: &[ControlHeaderField],
) -> Result<(), String> {
    let unchanged = old
        .iter()
        .filter(|header| managed_header(&header.name))
        .eq(new.iter().filter(|header| managed_header(&header.name)));
    if unchanged {
        Ok(())
    } else {
        Err("Framing and content encoding headers are managed by the proxy".into())
    }
}

fn validate_request_edit(
    head: &ControlRequestHead,
    original: &ControlRequestHead,
) -> Result<(), String> {
    if head.scheme != original.scheme || head.authority != original.authority {
        return Err("The request scheme and authority are read-only".into());
    }
    Method::from_bytes(head.method.as_bytes())
        .map_err(|_| "Enter a valid HTTP method".to_owned())?;
    if !head.method.eq_ignore_ascii_case(&original.method)
        && head.method.eq_ignore_ascii_case("CONNECT")
    {
        return Err("A paused HTTP exchange cannot be changed into a CONNECT tunnel".into());
    }
    let path = head
        .path_and_query
        .parse::<PathAndQuery>()
        .map_err(|_| "Enter a valid path and query".to_owned())?;
    let valid_target = !head.path_and_query.contains('#')
        && (path.path().starts_with('/') || head.method == "OPTIONS" && head.path_and_query == "*");
    if !valid_target {
        return Err("Enter an origin-form path and query beginning with /".into());
    }
    let is_host = |field: &&ControlHeaderField| field.name.eq_ignore_ascii_case("host");
    if !original
        .headers
        .iter()
        .filter(is_host)
        .eq(head.headers.iter().filter(is_host))
    {
        return Err("The Host header is read-only".into());
    }
    validate_managed_headers(&original.headers, &head.headers)?;
    validate_headers(&head.headers, &original.headers, MessageKind::Request)
}

fn validate_response_edit(
    head: &ControlResponseHead,
    original: &ControlResponseHead,
    body: Option<&[u8]>,
    request_method: &str,
) -> Result<(), String> {
    if head.status != original.status {
        validate_status(head.status)?;
    }
    if body.is_some_and(|body| !body.is_empty())
        && body_semantics(request_method, head.status) == BodySemantics::Forbidden
    {
        return Err("This status requires an empty body".into());
    }
    validate_managed_headers(&original.headers, &head.headers)?;
    validate_headers(&head.headers, &original.headers, MessageKind::Response)
}

fn validate_test_response(
    request: &BreakpointRequest,
    head: &ControlResponseHead,
    body: &[u8],
) -> Result<(), String> {
    if !request.context.allow_test_response_body {
        return Err("This connection cannot isolate a test response body".into());
    }
    validate_status(head.status)?;
    if body.is_empty()
        || head.status == 206
        || (request.context.method != "HEAD" && !matches!(head.status, 204 | 205 | 304))
    {
        return Err("A test response needs a body and a normally bodyless final response".into());
    }
    let original = request
        .response_head
        .as_ref()
        .ok_or("Response head is unavailable")?;
    validate_managed_headers(&original.headers, &head.headers)?;
    validate_headers(&head.headers, &original.headers, MessageKind::Response)
}

fn response_header_values<'a>(
    head: &'a ControlResponseHead,
    name: &'a str,
) -> impl Iterator<Item = &'a [u8]> {
    head.headers
        .iter()
        .filter(move |field| field.name.eq_ignore_ascii_case(name))
        .map(|field| field.value.as_slice())
}

fn multipart_range_response(head: &ControlResponseHead) -> bool {
    response_header_values(head, "content-type").any(|value| {
        value
            .split(|byte| *byte == b';')
            .next()
            .is_some_and(|media| {
                media
                    .trim_ascii()
                    .eq_ignore_ascii_case(b"multipart/byteranges")
            })
    })
}

fn range_length(value: &[u8]) -> Option<u64> {
    fn decimal(value: &str) -> Option<u64> {
        value
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| value.parse().ok())
            .flatten()
    }

    let value = std::str::from_utf8(value.trim_ascii()).ok()?;
    let (unit, range) = value.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (bounds, total) = range.split_once('/')?;
    let (first, last) = bounds.split_once('-')?;
    let first = decimal(first)?;
    let last = decimal(last)?;
    if total != "*" && decimal(total)? <= last {
        return None;
    }
    last.checked_sub(first)?.checked_add(1)
}

fn validate_partial_response(
    head: &ControlResponseHead,
    original_with_unchanged_body: Option<&ControlResponseHead>,
    body_length: Option<u64>,
) -> Result<(), String> {
    if head.status != 206 {
        return Ok(());
    }
    let connection = headers_from_control(
        head.headers
            .iter()
            .filter(|field| field.name.eq_ignore_ascii_case("connection"))
            .cloned()
            .collect(),
    )?;
    let nominations = connection_nominations(&connection).map_err(|error| error.to_string())?;
    let original = original_with_unchanged_body.filter(|head| head.status == 206);
    let mut fields = response_header_values(head, "content-range");
    let authored = fields.next();
    let multipart = multipart_range_response(head);
    if multipart {
        if authored.is_none()
            && !nominations.contains(b"content-type".as_slice())
            && original.is_some_and(|original| {
                response_header_values(original, "content-type")
                    .eq(response_header_values(head, "content-type"))
            })
        {
            return Ok(());
        }
    } else if nominations.contains(b"content-range".as_slice()) {
        return Err("Content-Range must reach the client for a single-part 206 response".into());
    } else if original.is_some_and(|original| {
        !multipart_range_response(original)
            && response_header_values(original, "content-range")
                .eq(response_header_values(head, "content-range"))
    }) {
        return Ok(());
    }
    let Some(body_length) = body_length else {
        return Err("A new or changed byte range needs a complete response pause with verifiable final bytes. Choose a different HTTP status for this edit".into());
    };
    if multipart {
        return Err("New or edited multipart byte ranges cannot be verified. Use a single Content-Range or choose a different HTTP status".into());
    }
    if fields.next().is_none() && authored.and_then(range_length) == Some(body_length) {
        return Ok(());
    }
    Err(
        "A single-part 206 response needs one Content-Range that matches the edited body length"
            .into(),
    )
}

/// Validates one operator edit before consuming its decision.
///
/// # Errors
/// Rejects actions unavailable at this phase, invalid HTTP fields, and body edits
/// above the negotiated limit.
pub fn validate_breakpoint_action(
    request: &BreakpointRequest,
    action: &DecisionAction,
    body_limit: usize,
) -> Result<(), String> {
    validate_action_with_range(request, action, body_limit, true)
}

fn validate_breakpoint_action_without_range_edit(
    request: &BreakpointRequest,
    action: &DecisionAction,
    body_limit: usize,
) -> Result<(), String> {
    validate_action_with_range(request, action, body_limit, false)
}

fn validate_action_with_range(
    request: &BreakpointRequest,
    action: &DecisionAction,
    body_limit: usize,
    can_edit_range: bool,
) -> Result<(), String> {
    use BreakpointPhase as Phase;
    if action
        .body_edit()
        .is_some_and(|body| body.len() > body_limit)
    {
        return Err(format!(
            "The edited body exceeds the {body_limit}-byte limit"
        ));
    }
    match (request.phase, action) {
        (_, DecisionAction::Continue | DecisionAction::Abort { .. })
        | (Phase::RequestHead | Phase::RequestMessage, DecisionAction::ContinueAndPauseResponse)
        | (Phase::RequestBody | Phase::ResponseBody, DecisionAction::ReplaceBody { .. })
        | (
            Phase::RequestMessage,
            DecisionAction::ReplaceRequestMessage { head: None, .. }
            | DecisionAction::ReplaceRequestMessageAndPauseResponse { head: None, .. },
        ) => Ok(()),
        (
            Phase::RequestHead,
            DecisionAction::ReplaceRequestHead { head }
            | DecisionAction::ReplaceRequestHeadAndPauseResponse { head },
        )
        | (
            Phase::RequestMessage,
            DecisionAction::ReplaceRequestMessage {
                head: Some(head), ..
            }
            | DecisionAction::ReplaceRequestMessageAndPauseResponse {
                head: Some(head), ..
            },
        ) => validate_request_edit(
            head,
            request
                .request_head
                .as_ref()
                .ok_or("Request head is unavailable")?,
        ),
        (Phase::ResponseHead, DecisionAction::ReplaceResponseHead { head }) => {
            validate_response_edit(
                head,
                request
                    .response_head
                    .as_ref()
                    .ok_or("Response head is unavailable")?,
                action.body_edit().or(request.body.as_deref()),
                &request.context.method,
            )
        }
        (Phase::ResponseMessage, DecisionAction::ReplaceResponseMessage { head, body }) => {
            let original = request
                .response_head
                .as_ref()
                .ok_or("Response head is unavailable")?;
            validate_response_edit(
                head.as_ref().unwrap_or(original),
                original,
                body.as_deref().or(request.body.as_deref()),
                request
                    .context
                    .response_body_method
                    .as_deref()
                    .unwrap_or(&request.context.method),
            )
        }
        (Phase::ResponseMessage, DecisionAction::SendTestResponse { head, body }) => {
            return validate_test_response(request, head, body);
        }
        (
            Phase::RequestHead | Phase::RequestMessage,
            DecisionAction::RespondLocally { head, body },
        ) => validate_local_response(head, body, &request.context.method),
        _ => Err("This breakpoint action is unavailable at the selected phase".into()),
    }?;
    match (request.phase, action) {
        (Phase::ResponseHead, DecisionAction::ReplaceResponseHead { head }) => {
            let original = request
                .response_head
                .as_ref()
                .ok_or("Response head is unavailable")?;
            // A later response-body hook may still change the representation.
            validate_partial_response(head, Some(original), None)
        }
        (Phase::ResponseMessage, DecisionAction::ReplaceResponseMessage { head, body }) => {
            let original = request
                .response_head
                .as_ref()
                .ok_or("Response head is unavailable")?;
            let original_body = request
                .body
                .as_deref()
                .ok_or("Response body is unavailable")?;
            let edited_body = body.as_deref().unwrap_or(original_body);
            validate_partial_response(
                head.as_ref().unwrap_or(original),
                (edited_body == original_body).then_some(original),
                can_edit_range.then_some(edited_body.len() as u64),
            )
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        AttachedController, ControlPhase, ControlPolicy, INTERACTIVE_CONTROL_HOOK_ID,
    };
    use super::*;
    use transmog_control_model::{DecisionCommand, Handshake};
    use transmog_control_transport::{ReplyError, TransportConfig};
    use transmog_core::{
        BodyFrame,
        intercept::{
            BodyPipelineLimits, BoxHookFuture, ExchangeInterceptor, HookInitError, HookLimits,
            InterceptorChainFactory, InterceptorFactory, InterceptorRegistration,
            InterceptorRequirement, RequestHeadOutcome, ResponseHeadOutcome,
        },
    };

    fn bounded_request() -> (RequestHead, ExchangeMetadata) {
        use transmog_core::{
            ConnectionId, HeaderField, SessionId, SessionMetadata, StreamId, Target,
        };

        let request = RequestHead {
            method: "POST".into(),
            target: Target {
                scheme: "https".into(),
                authority: "example.test".into(),
                host: "example.test".into(),
                port: 443,
                path: "/checkout".into(),
                query: None,
            },
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("Content-Length", "8").unwrap(),
            ]),
            source_version: HttpLegVersion::Http2,
        };
        let metadata = ExchangeMetadata::from_session(
            &SessionMetadata {
                session_id: SessionId(1),
                downstream_connection_id: ConnectionId(1),
                stream_id: StreamId(1),
                client_addr: "127.0.0.1:1000".parse().unwrap(),
                client_identity: ClientIdentity::default(),
                proxy_addr: "127.0.0.1:2000".parse().unwrap(),
                ingress_version: request.source_version,
                egress_version: None,
            },
            request.target.clone(),
        );
        (request, metadata)
    }

    fn attach(
        authored: serde_json::Value,
        capacity: NonZeroUsize,
    ) -> (ControlConnector, AttachedController, LiveBreakpointRules) {
        let connector = ControlConnector::new("build").unwrap();
        let policy = ControlPolicy {
            phases: BTreeSet::from([
                ControlPhase::RequestHead,
                ControlPhase::RequestBody,
                ControlPhase::ResponseHead,
                ControlPhase::ResponseBody,
            ]),
            ..ControlPolicy::default()
        };
        let mut handshake = Handshake::v0("build", policy.body_limit.get());
        handshake.capabilities = policy.capabilities();
        let authored: Vec<BreakpointRule> = serde_json::from_value(authored).unwrap();
        let rules = LiveBreakpointRules::default();
        rules.apply(
            authored
                .into_iter()
                .map(|rule| {
                    let compiled = rule.compile().unwrap();
                    (rule, compiled)
                })
                .collect(),
            Duration::from_secs(3),
            true,
        );
        let controller = connector
            .connect_rules(
                &handshake,
                TransportConfig {
                    decision_capacity: capacity,
                    ..TransportConfig::default()
                },
                policy,
                rules.clone(),
            )
            .unwrap();
        (connector, controller, rules)
    }

    #[derive(Clone, Copy)]
    struct RewriteMethod(&'static str);

    impl InterceptorFactory for RewriteMethod {
        fn create(
            &self,
            _: &ExchangeMetadata,
        ) -> Result<Arc<dyn ExchangeInterceptor>, HookInitError> {
            Ok(Arc::new(*self))
        }
    }

    impl ExchangeInterceptor for RewriteMethod {
        fn on_request_head(
            &self,
            mut event: RequestHeadEvent,
        ) -> BoxHookFuture<'_, RequestHeadAction> {
            event.head.method = self.0.into();
            Box::pin(async move { RequestHeadAction::Replace(event.head) })
        }
    }

    #[derive(Clone, Copy)]
    struct RewriteResponseStatus(u16);

    impl InterceptorFactory for RewriteResponseStatus {
        fn create(
            &self,
            _: &ExchangeMetadata,
        ) -> Result<Arc<dyn ExchangeInterceptor>, HookInitError> {
            Ok(Arc::new(*self))
        }
    }

    impl ExchangeInterceptor for RewriteResponseStatus {
        fn on_response_head(
            &self,
            mut event: ResponseHeadEvent,
        ) -> BoxHookFuture<'_, ResponseHeadAction> {
            event.head.status = self.0;
            Box::pin(async move { ResponseHeadAction::Replace(event.head) })
        }
    }

    #[tokio::test]
    async fn deferred_rule_pauses_at_the_final_head_when_a_script_makes_it_bodyless() {
        check_deferred_empty_response(200, 304, ("GET", "GET")).await;
    }

    #[tokio::test]
    async fn deferred_rule_pauses_at_the_final_head_when_a_script_gives_a_304_another_status() {
        check_deferred_empty_response(304, 200, ("GET", "GET")).await;
    }

    #[tokio::test]
    async fn authoring_an_empty_response_uses_the_received_method_when_the_request_was_rewritten() {
        check_deferred_empty_response(304, 304, ("GET", "HEAD")).await;
        check_deferred_empty_response(200, 200, ("HEAD", "GET")).await;
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Exercise the full request and response hook chain with a real decision."
    )]
    async fn check_deferred_empty_response(
        original_status: u16,
        rewritten_status: u16,
        (received_method, sent_method): (&'static str, &'static str),
    ) {
        let (connector, mut controller, _) = attach(
            serde_json::json!([
                {"id":"response","name":"Successful response","enabled":true,"mode":"every",
                 "direction":"response","capture":"message",
                 "filter":{"mode":"all","conditions":[{"field":"status","op":"is","value":original_status.to_string()}]}}
            ]),
            NonZeroUsize::MIN,
        );
        let factory = InterceptorChainFactory::new(
            vec![
                InterceptorRegistration::named(
                    "rewrite-method",
                    "Rewrite method",
                    Arc::new(RewriteMethod(sent_method)),
                    InterceptorRequirement::Required,
                ),
                InterceptorRegistration::named(
                    "rewrite-status",
                    "Rewrite status",
                    Arc::new(RewriteResponseStatus(rewritten_status)),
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
        let (mut request, metadata) = bounded_request();
        request.method = received_method.into();
        let mut chain = factory.create_exchange(metadata).unwrap();
        if received_method == "HEAD" {
            chain
                .context()
                .extensions()
                .insert(transmog_runtime::BreakpointTestResponseAllowed);
        }
        let RequestHeadOutcome::Continue { head: request, .. } =
            chain.request_head(request).await.unwrap()
        else {
            panic!("the response rule must allow the request to continue");
        };
        let original =
            CanonicalResponse::local(original_status, HeaderBlock::new(), Bytes::new()).head;
        let (outcome, ()) = tokio::join!(
            chain.response_head(&request, original, None, false),
            async {
                let pending =
                    tokio::time::timeout(Duration::from_secs(2), controller.recv_decision())
                        .await
                        .unwrap()
                        .unwrap();
                let pause = pending.request();
                assert_eq!(pause.phase, BreakpointPhase::ResponseMessage);
                assert_eq!(pause.body.as_deref(), Some([].as_slice()));
                assert_eq!(pause.context.status, Some(rewritten_status));
                assert!(pause.context.empty_response_at_headers);
                assert_eq!(pause.context.wire_body_size, Some(0));
                assert_eq!(
                    pause.context.response_body_method.as_deref(),
                    Some(received_method)
                );
                let mut head = pause.response_head.clone().unwrap();
                head.status = 200;
                head.headers.push(ControlHeaderField {
                    name: "ETag".into(),
                    value: b"\"new\"".to_vec(),
                });
                let body = b"replacement".to_vec();
                let action = if received_method == "HEAD" {
                    DecisionAction::SendTestResponse { head, body }
                } else {
                    DecisionAction::ReplaceResponseMessage {
                        head: Some(head),
                        body: Some(body),
                    }
                };
                pending
                    .reply(DecisionCommand {
                        exchange_id: pause.exchange_id,
                        decision_id: pause.decision_id,
                        action,
                    })
                    .unwrap();
            },
        );
        let ResponseHeadOutcome::Continue {
            head,
            replacement_body,
            body_replaced,
            local_response,
        } = outcome.unwrap()
        else {
            panic!("the edited response must continue");
        };
        assert!(body_replaced);
        assert!(!local_response);
        assert_eq!(head.status, 200);
        assert_eq!(
            head.headers.values("etag").next(),
            Some(b"\"new\"".as_slice())
        );
        assert_eq!(
            replacement_body.unwrap(),
            [BodyFrame::Data(Bytes::from_static(b"replacement"))]
        );
        assert!(chain.hook_effects().iter().any(|effect| {
            effect.interceptor.id.as_str() == INTERACTIVE_CONTROL_HOOK_ID
                && effect.changed
                && matches!(
                    effect.action,
                    transmog_core::intercept::HookEffectAction::ReplaceResponseHead(_)
                )
        }));
    }

    #[tokio::test]
    async fn local_response_follows_the_client_method_before_earlier_request_rewrites() {
        for (capture, phase) in [
            ("head", BreakpointPhase::RequestHead),
            ("message", BreakpointPhase::RequestMessage),
        ] {
            for (received, rewritten) in [("HEAD", "GET"), ("GET", "HEAD")] {
                let (connector, mut controller, _) = attach(
                    serde_json::json!([
                        {"id":"reply","name":"Local response","enabled":true,"mode":"every",
                         "direction":"request","capture":capture,"filter":{"mode":"all"}}
                    ]),
                    NonZeroUsize::MIN,
                );
                let factory = InterceptorChainFactory::new(
                    vec![
                        InterceptorRegistration::named(
                            "rewrite-method",
                            "Rewrite method",
                            Arc::new(RewriteMethod(rewritten)),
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
                let (mut request, mut metadata) = bounded_request();
                request.method = received.into();
                request.headers = HeaderBlock::new();
                metadata.client_body_length = Some(0);
                let mut chain = factory.create_exchange(metadata).unwrap();
                let (response, ()) = tokio::join!(
                    async {
                        match chain.request_head(request).await.unwrap() {
                            RequestHeadOutcome::Respond { response, .. } => response,
                            RequestHeadOutcome::Continue { head, .. } => {
                                let mut pipeline = chain
                                    .request_body_pipeline(&head, BodyPipelineLimits::default())
                                    .await
                                    .unwrap();
                                pipeline.finish().await.unwrap();
                                chain.context().take_buffered_local_response().unwrap()
                            }
                            outcome => panic!("expected a local response, got {outcome:?}"),
                        }
                    },
                    async {
                        let pending = tokio::time::timeout(
                            Duration::from_secs(2),
                            controller.recv_decision(),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                        let request = pending.request();
                        assert_eq!(request.phase, phase);
                        assert_eq!(request.context.method, received);
                        assert_eq!(request.context.effective_method.as_deref(), Some(rewritten));
                        let reply = |body: &[u8]| {
                            pending.reply(DecisionCommand {
                                exchange_id: request.exchange_id,
                                decision_id: request.decision_id,
                                action: DecisionAction::RespondLocally {
                                    head: ControlResponseHead {
                                        status: 200,
                                        headers: Vec::new(),
                                    },
                                    body: body.to_vec(),
                                },
                            })
                        };
                        if received == "HEAD" {
                            assert!(matches!(reply(b"local"), Err(ReplyError::InvalidAction(_))));
                            reply(b"").unwrap();
                        } else {
                            reply(b"local").unwrap();
                        }
                    },
                );
                assert_eq!(response.head.status, 200);
                if received == "HEAD" {
                    assert_eq!(response.body, [BodyFrame::Data(Bytes::new())]);
                } else {
                    assert_eq!(
                        response.body,
                        [BodyFrame::Data(Bytes::from_static(b"local"))]
                    );
                }
            }
        }
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "Compare complete hook flows for both response origins."
    )]
    async fn response_pause_uses_the_client_method_for_local_bodies_after_request_rewrites() {
        for (local_response, buffered) in [(false, false), (true, true), (true, false)] {
            let (connector, mut controller, _) = attach(
                serde_json::json!([
                    {"id":"headers","name":"Response headers","enabled":true,"mode":"every",
                     "direction":"response","capture":"head","filter":{"mode":"all"}},
                    {"id":"message","name":"Complete response","enabled":true,"mode":"every",
                     "direction":"response","capture":"message","filter":{"mode":"all"}}
                ]),
                NonZeroUsize::MIN,
            );
            let factory = InterceptorChainFactory::new(
                vec![
                    InterceptorRegistration::named(
                        "rewrite-method",
                        "Rewrite method",
                        Arc::new(RewriteMethod("HEAD")),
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
            let (mut request, metadata) = bounded_request();
            request.method = "GET".into();
            request.headers = HeaderBlock::new();
            let mut chain = factory.create_exchange(metadata).unwrap();
            let RequestHeadOutcome::Continue { head: request, .. } =
                chain.request_head(request).await.unwrap()
            else {
                panic!("response-only rules must allow the request to continue");
            };
            let bytes = Bytes::from_static(b"local");
            let mut headers = HeaderBlock::new();
            if local_response && !buffered {
                headers.push(transmog_core::HeaderField::try_new("Content-Length", "5").unwrap());
            }
            let response = CanonicalResponse::local(200, headers, bytes.clone());
            tokio::join!(
                async {
                    let ResponseHeadOutcome::Continue {
                        head,
                        replacement_body,
                        ..
                    } = chain
                        .response_head(
                            &request,
                            response.head,
                            buffered.then_some(response.body),
                            local_response,
                        )
                        .await
                        .unwrap()
                    else {
                        panic!("the response must continue after the pause");
                    };
                    if local_response {
                        assert_eq!(replacement_body.is_some(), buffered);
                        let mut pipeline = chain
                            .response_body_pipeline(
                                &request,
                                &head,
                                local_response,
                                BodyPipelineLimits::default(),
                            )
                            .await
                            .unwrap();
                        let expected = [BodyFrame::Data(bytes)];
                        for frame in replacement_body.unwrap_or_else(|| expected.to_vec()) {
                            assert_eq!(
                                pipeline.process(frame).await.unwrap(),
                                Vec::<BodyFrame>::new()
                            );
                        }
                        assert_eq!(pipeline.finish().await.unwrap(), expected);
                    }
                },
                async {
                    let pending =
                        tokio::time::timeout(Duration::from_secs(2), controller.recv_decision())
                            .await
                            .unwrap()
                            .unwrap();
                    let pause = pending.request();
                    assert_eq!(pause.context.effective_method.as_deref(), Some("HEAD"));
                    if local_response {
                        assert_eq!(pause.phase, BreakpointPhase::ResponseMessage);
                        assert_eq!(pause.context.response_body_method.as_deref(), Some("GET"));
                        assert_eq!(pause.body.as_deref(), Some(&b"local"[..]));
                        assert_eq!(pause.context.body_unavailable_reason, None);
                    } else {
                        assert_eq!(pause.phase, BreakpointPhase::ResponseHead);
                        assert_eq!(pause.context.response_body_method.as_deref(), Some("HEAD"));
                        assert!(pause.body.is_none());
                        assert_eq!(
                            pause.context.body_unavailable_reason,
                            Some(BreakpointSkipKind::StreamingBody)
                        );
                    }
                    pending
                        .reply(DecisionCommand {
                            exchange_id: pause.exchange_id,
                            decision_id: pause.decision_id,
                            action: DecisionAction::Continue,
                        })
                        .unwrap();
                },
            );
        }
    }

    #[tokio::test]
    async fn request_host_changes_are_rejected_without_consuming_either_pause() {
        let (connector, mut controller, _) = attach(serde_json::json!([]), NonZeroUsize::MIN);
        let producer = connector.current().unwrap().producer;
        let (request, metadata) = bounded_request();
        let cancellation = RequestCancellation::new();
        let host = ControlHeaderField {
            name: "hOsT".into(),
            value: b"example.test".to_vec(),
        };
        for phase in [
            BreakpointPhase::RequestHead,
            BreakpointPhase::RequestMessage,
        ] {
            for original_has_host in [false, true] {
                let mut original = request_to_control(&request);
                if original_has_host {
                    original.headers.push(host.clone());
                }
                let expected_headers = original.headers.clone();
                let input = BreakpointInput {
                    exchange_id: ControlExchangeId(metadata.exchange_id.0),
                    phase,
                    request_head: Some(original.clone()),
                    response_head: None,
                    body: (phase == BreakpointPhase::RequestMessage).then(|| b"original".to_vec()),
                };
                let (action, ()) = tokio::join!(
                    producer.request_with_context(
                        input,
                        BreakpointContext::default(),
                        Duration::from_secs(2),
                        Some(validate_breakpoint_action),
                        &cancellation,
                    ),
                    async {
                        let pending = tokio::time::timeout(
                            Duration::from_secs(2),
                            controller.recv_decision(),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                        let submit = |head| {
                            pending.reply(DecisionCommand {
                                exchange_id: pending.request().exchange_id,
                                decision_id: pending.request().decision_id,
                                action: if phase == BreakpointPhase::RequestHead {
                                    DecisionAction::ReplaceRequestHead { head }
                                } else {
                                    DecisionAction::ReplaceRequestMessage {
                                        head: Some(head),
                                        body: None,
                                    }
                                },
                            })
                        };
                        let mut edited = original.clone();
                        if original_has_host {
                            assert_eq!(edited.headers.pop(), Some(host.clone()));
                            assert!(
                                matches!(submit(edited.clone()), Err(ReplyError::InvalidAction(reason)) if reason.contains("Host"))
                            );
                        }
                        edited.headers.push(ControlHeaderField {
                            name: "HOST".into(),
                            value: b"edited.test".to_vec(),
                        });
                        assert!(
                            matches!(submit(edited), Err(ReplyError::InvalidAction(reason)) if reason.contains("Host"))
                        );
                        let mut nominated = original.clone();
                        nominated.headers.push(ControlHeaderField {
                            name: "connection".into(),
                            value: b"keep-alive, HOST".to_vec(),
                        });
                        assert!(
                            matches!(submit(nominated), Err(ReplyError::InvalidAction(reason)) if reason.contains("Host"))
                        );
                        assert!(pending.is_pending());
                        submit(original).unwrap();
                    },
                );
                match action.unwrap() {
                    DecisionAction::ReplaceRequestHead { head }
                    | DecisionAction::ReplaceRequestMessage {
                        head: Some(head), ..
                    } => assert_eq!(head.headers, expected_headers),
                    other => panic!("expected the unchanged request header block, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn request_host_protection_leaves_response_headers_editable() {
        let original = ControlResponseHead {
            status: 200,
            headers: Vec::new(),
        };
        let mut edited = original.clone();
        edited.headers.push(ControlHeaderField {
            name: "host".into(),
            value: b"response.test".to_vec(),
        });
        assert_eq!(
            validate_response_edit(&edited, &original, None, "GET"),
            Ok(())
        );
    }

    #[tokio::test]
    async fn connection_cannot_hide_managed_headers_before_consuming_a_response_pause() {
        let (connector, mut controller, _) = attach(serde_json::json!([]), NonZeroUsize::MIN);
        let producer = connector.current().unwrap().producer;
        let (_, metadata) = bounded_request();
        let cancellation = RequestCancellation::new();
        let connection = |value: &[u8]| ControlHeaderField {
            name: "connection".into(),
            value: value.to_vec(),
        };
        for phase in [
            BreakpointPhase::ResponseHead,
            BreakpointPhase::ResponseMessage,
        ] {
            let original = ControlResponseHead {
                status: 200,
                headers: [connection(b"Content-Length")]
                    .into_iter()
                    .chain(
                        (phase == BreakpointPhase::ResponseHead).then(|| ControlHeaderField {
                            name: "content-encoding".into(),
                            value: b"gzip".to_vec(),
                        }),
                    )
                    .collect(),
            };
            let input = BreakpointInput {
                exchange_id: ControlExchangeId(metadata.exchange_id.0),
                phase,
                request_head: None,
                response_head: Some(original.clone()),
                body: (phase == BreakpointPhase::ResponseMessage).then(|| b"payload".to_vec()),
            };
            let action = |value: &[u8]| {
                let mut head = original.clone();
                head.headers[0] = connection(value);
                if phase == BreakpointPhase::ResponseHead {
                    DecisionAction::ReplaceResponseHead { head }
                } else {
                    DecisionAction::ReplaceResponseMessage {
                        head: Some(head),
                        body: None,
                    }
                }
            };
            let allowed = action(b"content-length, close, x-hop-only");
            let (received, ()) = tokio::join!(
                producer.request_with_context(
                    input,
                    BreakpointContext::default(),
                    Duration::from_secs(2),
                    Some(validate_breakpoint_action),
                    &cancellation,
                ),
                async {
                    let pending = controller.recv_decision().await.unwrap();
                    let submit = |action| {
                        pending.reply(DecisionCommand {
                            exchange_id: pending.request().exchange_id,
                            decision_id: pending.request().decision_id,
                            action,
                        })
                    };
                    for value in [
                        b"Content-Length, cOnTeNt-EnCoDiNg".as_slice(),
                        b"Content-Length, Transfer-Encoding".as_slice(),
                    ] {
                        assert!(matches!(
                            submit(action(value)),
                            Err(ReplyError::InvalidAction(_))
                        ));
                        assert!(pending.is_pending());
                    }
                    submit(allowed.clone()).unwrap();
                },
            );
            assert_eq!(received.unwrap(), allowed);
        }
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "checks partial decisions across request and response pauses"
    )]
    async fn new_partial_responses_require_a_verifiable_range_before_consuming_the_pause() {
        let (connector, mut controller, _) = attach(serde_json::json!([]), NonZeroUsize::MIN);
        let producer = connector.current().unwrap().producer;
        let (request, metadata) = bounded_request();
        let cancellation = RequestCancellation::new();
        let field = |name: &str, value: &[u8]| ControlHeaderField {
            name: name.into(),
            value: value.to_vec(),
        };
        for (phase, known_length) in [
            (BreakpointPhase::RequestHead, false),
            (BreakpointPhase::RequestMessage, false),
            (BreakpointPhase::ResponseHead, true),
            (BreakpointPhase::ResponseHead, false),
            (BreakpointPhase::ResponseMessage, false),
        ] {
            let local = matches!(
                phase,
                BreakpointPhase::RequestHead | BreakpointPhase::RequestMessage
            );
            let headers = (phase == BreakpointPhase::ResponseHead && known_length)
                .then(|| field("content-length", b"3"))
                .into_iter()
                .collect::<Vec<_>>();
            let input = BreakpointInput {
                exchange_id: ControlExchangeId(metadata.exchange_id.0),
                phase,
                request_head: local.then(|| request_to_control(&request)),
                response_head: (!local).then(|| ControlResponseHead {
                    status: 200,
                    headers: headers.clone(),
                }),
                body: matches!(
                    phase,
                    BreakpointPhase::RequestMessage | BreakpointPhase::ResponseMessage
                )
                .then(|| b"old".to_vec()),
            };
            let action = |extra_headers: &[ControlHeaderField]| {
                let mut headers = headers.clone();
                headers.extend_from_slice(extra_headers);
                let head = ControlResponseHead {
                    status: 206,
                    headers,
                };
                match phase {
                    BreakpointPhase::RequestHead | BreakpointPhase::RequestMessage => {
                        DecisionAction::RespondLocally {
                            head,
                            body: b"new".to_vec(),
                        }
                    }
                    BreakpointPhase::ResponseHead => DecisionAction::ReplaceResponseHead { head },
                    _ => DecisionAction::ReplaceResponseMessage {
                        head: Some(head),
                        body: Some(b"new".to_vec()),
                    },
                }
            };
            let range = field("content-range", b"bytes 3-5/10");
            let valid_range = action(std::slice::from_ref(&range));
            let corrected = match phase {
                BreakpointPhase::ResponseMessage => valid_range.clone(),
                BreakpointPhase::RequestHead | BreakpointPhase::RequestMessage => {
                    DecisionAction::RespondLocally {
                        head: ControlResponseHead {
                            status: 200,
                            headers: Vec::new(),
                        },
                        body: b"new".to_vec(),
                    }
                }
                _ => DecisionAction::Continue,
            };
            let (received, ()) = tokio::join!(
                producer.request_with_context(
                    input,
                    BreakpointContext {
                        method: "GET".into(),
                        ..BreakpointContext::default()
                    },
                    Duration::from_secs(2),
                    Some(validate_breakpoint_action),
                    &cancellation,
                ),
                async {
                    let pending = controller.recv_decision().await.unwrap();
                    let submit = |action| {
                        pending.reply(DecisionCommand {
                            exchange_id: pending.request().exchange_id,
                            decision_id: pending.request().decision_id,
                            action,
                        })
                    };
                    for invalid in [
                        action(&[]),
                        action(&[field("content-range", b"bytes 3-6/10")]),
                        action(&[field("content-type", b"multipart/byteranges")]),
                        action(&[range.clone(), field("connection", b"invalid field")]),
                    ] {
                        assert!(matches!(submit(invalid), Err(ReplyError::InvalidAction(_))));
                        assert!(pending.is_pending());
                    }
                    if phase == BreakpointPhase::ResponseMessage {
                        let hidden_range = action(&[
                            range.clone(),
                            field("connection", "\u{00a0}cOnTeNt-RaNgE".as_bytes()),
                        ]);
                        assert!(
                            matches!(submit(hidden_range), Err(ReplyError::InvalidAction(reason)) if reason.contains("Content-Range must reach"))
                        );
                        assert!(pending.is_pending());
                    } else {
                        assert!(
                            matches!(submit(valid_range), Err(ReplyError::InvalidAction(reason)) if reason.contains("complete response pause"))
                        );
                        assert!(pending.is_pending());
                    }
                    submit(corrected.clone()).unwrap();
                },
            );
            assert_eq!(received.unwrap(), corrected);
        }
    }

    #[test]
    fn head_only_edits_keep_an_existing_single_part_range() {
        let original = ControlResponseHead {
            status: 206,
            headers: vec![ControlHeaderField {
                name: "content-range".into(),
                value: b"bytes 3-5/10".to_vec(),
            }],
        };
        let mut edited = original.clone();
        edited.headers.push(ControlHeaderField {
            name: "cache-control".into(),
            value: b"private".to_vec(),
        });
        assert!(validate_partial_response(&edited, Some(&original), None).is_ok());

        edited.headers[0].value = b"bytes 5-7/10".to_vec();
        assert!(validate_partial_response(&edited, Some(&original), None).is_err());
    }

    #[test]
    fn an_existing_multipart_partial_response_keeps_its_original_framing() {
        let original = ControlResponseHead {
            status: 206,
            headers: vec![ControlHeaderField {
                name: "content-type".into(),
                value: b"multipart/byteranges; boundary=original".to_vec(),
            }],
        };
        assert!(validate_partial_response(&original, Some(&original), None).is_ok());
        assert!(validate_partial_response(&original, None, Some(20)).is_err());

        let mut edited = original.clone();
        edited.headers.push(ControlHeaderField {
            name: "connection".into(),
            value: "\u{00a0}cOnTeNt-TyPe".as_bytes().to_vec(),
        });
        assert!(validate_partial_response(&edited, Some(&original), None).is_err());

        let mut edited = original.clone();
        edited.headers[0].value = b"multipart/byteranges; boundary=edited".to_vec();
        assert!(validate_partial_response(&edited, Some(&original), None).is_err());
    }

    #[tokio::test]
    async fn websocket_upgrade_skips_the_request_body_and_preserves_the_head_stop() {
        let (connector, mut controller, rules) = attach(
            serde_json::json!([
                {"id":"headers","name":"Request headers","enabled":true,"mode":"every",
                 "direction":"request","capture":"head","filter":{"mode":"all"}},
                {"id":"message","name":"Next complete request","enabled":true,"mode":"next",
                 "direction":"request","capture":"message","filter":{"mode":"all"}}
            ]),
            NonZeroUsize::MIN,
        );
        let factory = InterceptorChainFactory::new(
            vec![InterceptorRegistration::named(
                INTERACTIVE_CONTROL_HOOK_ID,
                "Interactive controller",
                connector.interceptor_factory(),
                InterceptorRequirement::Required,
            )],
            HookLimits::default(),
        );
        let (mut request, mut metadata) = bounded_request();
        request.method = "GET".into();
        request.source_version = HttpLegVersion::Http1;
        request.headers = HeaderBlock::from_fields(vec![
            transmog_core::HeaderField::try_new("Connection", "Upgrade").unwrap(),
            transmog_core::HeaderField::try_new("Upgrade", "WebSocket").unwrap(),
        ]);
        metadata.ingress_version = request.source_version;
        metadata.client_body_length = Some(0);
        metadata.websocket_requested = true;
        let mut chain = factory.create_exchange(metadata).unwrap();

        let (result, ()) = tokio::join!(chain.request_head(request), async {
            tokio::time::timeout(Duration::from_secs(2), async {
                let skip = controller.recv_event().await.unwrap();
                let EventKind::BreakpointSkipped {
                    phase: BreakpointPhase::RequestMessage,
                    reason: BreakpointSkipKind::StreamingBody,
                    matched_rules,
                } = skip.kind
                else {
                    panic!("expected the complete message to be skipped");
                };
                assert_eq!(matched_rules.len(), 1);
                assert_eq!(matched_rules[0].id, "message");

                let pending = controller.recv_decision().await.unwrap();
                let request = pending.request();
                assert_eq!(request.phase, BreakpointPhase::RequestHead);
                assert_eq!(request.exchange_id, skip.exchange_id);
                assert!(request.body.is_none());
                assert_eq!(
                    request.context.body_unavailable_reason,
                    Some(BreakpointSkipKind::StreamingBody)
                );
                assert_eq!(request.context.matched_rules.len(), 1);
                assert_eq!(request.context.matched_rules[0].id, "headers");
                pending
                    .reply(DecisionCommand {
                        exchange_id: request.exchange_id,
                        decision_id: request.decision_id,
                        action: DecisionAction::Continue,
                    })
                    .unwrap();
            })
            .await
            .unwrap();
        });
        assert!(matches!(
            result.unwrap(),
            RequestHeadOutcome::Continue { .. }
        ));
        assert_eq!(rules.spent(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn deferred_request_head_keeps_its_phase_when_message_rule_cannot_pause() {
        for condition in ["original", "different"] {
            let raced = condition == "original";
            let (connector, mut controller, rules) = attach(
                serde_json::json!([
                    {"id":"headers","name":"Every request head","enabled":true,"mode":"every",
                     "direction":"request","capture":"head","filter":{"mode":"all"}},
                    {"id":"body","name":"Next complete request","enabled":true,"mode":"next",
                     "direction":"request","capture":"message","filter":{"mode":"all", "conditions":[
                        {"field":"body-text", "op":"is", "value":condition}
                     ]}}
                ]),
                NonZeroUsize::MIN,
            );
            check_deferred_request_head(&connector, &mut controller, &rules, raced).await;
        }
    }

    async fn check_deferred_request_head(
        connector: &ControlConnector,
        controller: &mut AttachedController,
        rules: &LiveBreakpointRules,
        raced: bool,
    ) {
        let factory = InterceptorChainFactory::new(
            vec![InterceptorRegistration::named(
                INTERACTIVE_CONTROL_HOOK_ID,
                "Interactive controller",
                connector.interceptor_factory(),
                InterceptorRequirement::Required,
            )],
            HookLimits::default(),
        );
        let (request, metadata) = bounded_request();
        let mut chain = factory.create_exchange(metadata).unwrap();
        let RequestHeadOutcome::Continue { head, .. } = chain.request_head(request).await.unwrap()
        else {
            panic!("the request should defer its head stop");
        };
        if raced {
            assert!(rules.lock().rules[1].try_claim());
        }

        let mut pipeline = chain
            .request_body_pipeline(&head, BodyPipelineLimits::default())
            .await
            .unwrap();
        let original = Bytes::from_static(b"original");
        assert_eq!(
            pipeline
                .process(BodyFrame::Data(original.clone()))
                .await
                .unwrap(),
            Vec::<BodyFrame>::new(),
        );
        let (frames, ()) = tokio::join!(pipeline.finish(), async {
            let pending = tokio::time::timeout(Duration::from_secs(2), controller.recv_decision())
                .await
                .unwrap()
                .unwrap();
            let request = pending.request();
            assert_eq!(request.phase, BreakpointPhase::RequestHead);
            assert!(request.body.is_none());
            assert_eq!(request.context.matched_rules.len(), 1);
            assert_eq!(request.context.matched_rules[0].id, "headers");
            let mut head = request.request_head.clone().unwrap();
            head.path_and_query = "/edited".into();
            pending
                .reply(DecisionCommand {
                    exchange_id: request.exchange_id,
                    decision_id: request.decision_id,
                    action: DecisionAction::ReplaceRequestHeadAndPauseResponse { head },
                })
                .unwrap();
        });
        assert_eq!(frames.unwrap(), [BodyFrame::Data(original)]);
        let Some(BufferedHead::Request(head)) = pipeline.head() else {
            panic!("the request head must be retained");
        };
        assert_eq!(head.target.path, "/edited");
        assert_eq!(rules.spent().is_empty(), !raced);
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "Compare the skip event, headers pause and forwarded bytes in the same exchange."
    )]
    async fn unreadable_body_reports_only_rules_that_could_match_with_readable_evidence() {
        let (connector, mut controller, rules) = attach(
            serde_json::json!([
                {"id":"headers","name":"Request headers","enabled":true,"mode":"every",
                 "direction":"request","capture":"head","filter":{"mode":"all"}},
                {"id":"text","name":"Body text exclusion","enabled":true,"mode":"next",
                 "direction":"request","capture":"message","filter":{"mode":"all", "conditions":[
                    {"field":"body-text", "op":"is", "value":"original", "negate":true}
                 ]}},
                {"id":"graphql","name":"GraphQL operation","enabled":true,"mode":"every",
                 "direction":"request","capture":"message","filter":{"mode":"all", "conditions":[
                    {"field":"graphql-operation", "op":"is", "value":"Checkout"}
                 ]}},
                {"id":"caller","name":"Caller or different size","enabled":true,"mode":"every",
                 "direction":"request","capture":"message","filter":{"mode":"any", "conditions":[
                    {"field":"executable", "op":"is", "value":"checkout.exe"},
                    {"field":"body-size", "op":"is", "value":"9"}
                 ]}},
                {"id":"header","name":"Header or different size","enabled":true,"mode":"every",
                 "direction":"request","capture":"message","filter":{"mode":"any", "conditions":[
                    {"field":"request-header", "op":"is", "name":"x-opaque", "value":"match"},
                    {"field":"body-size", "op":"is", "value":"9"}
                 ]}},
                {"id":"size","name":"Unreadable text and different size","enabled":true,"mode":"every",
                 "direction":"request","capture":"message","filter":{"mode":"all", "conditions":[
                    {"field":"body-text", "op":"is", "value":"original"},
                    {"field":"body-size", "op":"is", "value":"9"}
                 ]}}
            ]),
            NonZeroUsize::MIN,
        );
        let factory = InterceptorChainFactory::new(
            vec![InterceptorRegistration::named(
                INTERACTIVE_CONTROL_HOOK_ID,
                "Interactive controller",
                connector.interceptor_factory(),
                InterceptorRequirement::Required,
            )],
            HookLimits::default(),
        );
        let (mut request, metadata) = bounded_request();
        let exchange_id = ControlExchangeId(metadata.exchange_id.0);
        request.headers.push(
            transmog_core::HeaderField::try_new("Content-Type", "text/plain; charset=x-unknown")
                .unwrap(),
        );
        request
            .headers
            .push(transmog_core::HeaderField::try_new("X-Opaque", &b"\xff"[..]).unwrap());
        let mut chain = factory.create_exchange(metadata).unwrap();
        let RequestHeadOutcome::Continue { head, .. } = chain.request_head(request).await.unwrap()
        else {
            panic!("the request should reach body inspection");
        };
        let mut pipeline = chain
            .request_body_pipeline(&head, BodyPipelineLimits::default())
            .await
            .unwrap();
        let data = BodyFrame::Data(Bytes::from_static(b"original"));
        assert_eq!(
            pipeline.process(data.clone()).await.unwrap(),
            Vec::<BodyFrame>::new(),
        );
        let (forwarded, ()) = tokio::join!(pipeline.finish(), async {
            let pending = tokio::time::timeout(Duration::from_secs(2), controller.recv_decision())
                .await
                .unwrap()
                .unwrap();
            let request = pending.request();
            assert_eq!(request.phase, BreakpointPhase::RequestHead);
            assert_eq!(request.exchange_id, exchange_id);
            assert!(request.body.is_none());
            assert_eq!(
                request.context.body_unavailable_reason,
                Some(BreakpointSkipKind::UnreadableBodyEvidence),
            );
            assert_eq!(request.context.matched_rules.len(), 1);
            assert_eq!(request.context.matched_rules[0].id, "headers");
            pending
                .reply(DecisionCommand {
                    exchange_id,
                    decision_id: request.decision_id,
                    action: DecisionAction::Continue,
                })
                .unwrap();
        });
        assert_eq!(forwarded.unwrap(), [data]);

        let skip = tokio::time::timeout(Duration::from_secs(2), controller.recv_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(skip.exchange_id, exchange_id);
        let EventKind::BreakpointSkipped {
            phase: BreakpointPhase::RequestMessage,
            reason: BreakpointSkipKind::UnsupportedBody,
            matched_rules,
        } = skip.kind
        else {
            panic!("expected unreadable body to be reported");
        };
        assert_eq!(
            matched_rules
                .iter()
                .map(|reason| reason.id.as_str())
                .collect::<Vec<_>>(),
            ["text", "graphql"],
        );
        assert_eq!(rules.spent(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn request_only_nonmatches_do_not_retain_a_sent_request() {
        let (connector, _controller, rules) = attach(
            serde_json::json!([
                {"id":"request","name":"Unrelated path","enabled":true,"mode":"every",
                 "direction":"request","capture":"head","filter":{"mode":"all","conditions":[
                    {"field":"path","op":"is","value":"/unrelated"}
                 ]}}
            ]),
            NonZeroUsize::MIN,
        );
        let (request, metadata) = bounded_request();
        let live = rules
            .admit(connector.clone(), &connector.current().unwrap(), &metadata)
            .unwrap();
        let context = HookContext::new(metadata, Duration::from_secs(3));
        assert!(matches!(
            live.request_head(RequestHeadEvent {
                context: context.clone(),
                head: request,
            })
            .await,
            RequestHeadAction::Continue
        ));
        assert!(
            context
                .extensions()
                .get::<BreakpointSentRequest>()
                .is_none()
        );
    }

    #[tokio::test]
    async fn saturated_queue_reports_exact_matches_and_ruleless_follow_up() {
        let (connector, mut controller, rules) = attach(
            serde_json::json!([
                {"id":"headers","name":"Next request head","enabled":true,"mode":"next",
                 "direction":"request","capture":"head","filter":{"mode":"all"}},
                {"id":"body","name":"Matching body only","enabled":true,"mode":"next",
                 "direction":"request","capture":"message","filter":{"mode":"all", "conditions":[
                    {"field":"body-text", "op":"is", "value":"different"}
                 ]}},
                {"id":"response","name":"Matching response only","enabled":true,"mode":"next",
                 "direction":"response","capture":"message","filter":{"mode":"all", "conditions":[
                    {"field":"body-text", "op":"is", "value":"different"}
                 ]}}
            ]),
            NonZeroUsize::MIN,
        );
        let (request, metadata) = bounded_request();
        let attachment = connector.current().unwrap();
        let live = rules.admit(connector, &attachment, &metadata).unwrap();
        let context = HookContext::new(metadata, Duration::from_secs(3));
        let cancellation = RequestCancellation::new();
        let input = live.input(BreakpointPhase::RequestHead, Some(&request), None, None);
        let occupied = attachment.producer.request(input, &cancellation);
        let (result, ()) = tokio::join!(occupied, async {
            let pending = tokio::time::timeout(Duration::from_secs(2), controller.recv_decision())
                .await
                .unwrap()
                .unwrap();
            let [header_rule, message_rule, response_rule] = live.snapshot.as_ref() else {
                panic!("expected the three authored rules");
            };
            let mut handler = LiveBodyHandler {
                live: live.clone(),
                context: context.clone(),
                wire_head: BufferedHead::Request(request.clone()),
                request: request.clone(),
                response: None,
                head_rules: vec![header_rule.clone()],
                message_rules: vec![message_rule.clone()],
                body_unavailable_reason: None,
                report: None,
            };
            let original = BufferedBody::try_new(8, Bytes::from_static(b"original"), None)
                .unwrap()
                .with_head(BufferedHead::Request(request.clone()));
            assert_eq!(handler.on_body(original.clone()).await.unwrap(), original);
            assert_eq!(rules.spent(), Vec::<String>::new());
            assert_queue_full(&mut controller, BreakpointPhase::RequestHead, &["headers"]).await;

            let exchange_id = ControlExchangeId(live.metadata.exchange_id.0);
            rules
                .begin_response_follow(exchange_id, || Ok::<_, ()>(()))
                .unwrap();
            live.follow_response(&context);
            let response = ResponseHead {
                status: 200,
                headers: HeaderBlock::new(),
                source_version: HttpLegVersion::Http2,
            };
            let original = original.with_head(BufferedHead::Response(response.clone()));
            handler.wire_head = BufferedHead::Response(response.clone());
            handler.response = Some(response);
            handler.head_rules.clear();
            handler.message_rules = vec![response_rule.clone()];
            assert_eq!(handler.on_body(original.clone()).await.unwrap(), original);
            rules.end_response_follow(exchange_id);
            assert_eq!(
                rules.response_follows(),
                [(exchange_id, ResponseFollowStatus::QueueFull)]
            );
            assert!(
                context
                    .extensions()
                    .get::<BreakpointSentRequest>()
                    .is_none()
            );
            assert_queue_full(&mut controller, BreakpointPhase::ResponseMessage, &[]).await;

            pending
                .reply(DecisionCommand {
                    exchange_id: pending.request().exchange_id,
                    decision_id: pending.request().decision_id,
                    action: DecisionAction::Continue,
                })
                .unwrap();
        });
        assert_eq!(result.unwrap(), DecisionAction::Continue);
    }

    async fn assert_queue_full(
        controller: &mut AttachedController,
        expected_phase: BreakpointPhase,
        rule_ids: &[&str],
    ) {
        let event = tokio::time::timeout(Duration::from_secs(2), controller.recv_event())
            .await
            .unwrap()
            .unwrap();
        let EventKind::BreakpointSkipped {
            phase,
            reason: BreakpointSkipKind::QueueFull,
            matched_rules,
        } = event.kind
        else {
            panic!("expected the queue-full outcome");
        };
        assert_eq!(phase, expected_phase);
        assert_eq!(
            matched_rules
                .iter()
                .map(|rule| rule.id.as_str())
                .collect::<Vec<_>>(),
            rule_ids
        );
    }

    #[test]
    fn rearming_keeps_admission_stopped_and_a_released_claim_stays_retired() {
        let authored: BreakpointRule = serde_json::from_value(serde_json::json!({
            "id": "next", "name": "Next request", "enabled": true, "mode": "next",
            "direction": "request", "capture": "head", "filter": { "mode": "all" }
        }))
        .unwrap();
        let live = LiveBreakpointRules::default();
        live.apply(
            vec![(authored.clone(), authored.compile().unwrap())],
            Duration::from_secs(30),
            true,
        );
        let original = live.lock().rules[0].clone();
        assert!(original.try_claim());
        assert_eq!(live.spent(), ["next"]);
        live.stop();
        assert!(!live.rearm("unavailable"));
        assert!(live.rearm("next"));
        let revision = live.one_shot_revisions()["next"];
        assert!(!live.accepting());
        assert_eq!(live.spent(), Vec::<String>::new());

        // The full queue releases an old exchange's provisional claim after rearm.
        original.release_claim();
        assert!(!original.try_claim());
        let rearmed = live.lock().rules[0].clone();
        assert_eq!(revision, rearmed.revision);
        assert_eq!(live.one_shot_revisions().get("next"), Some(&revision));
        assert_ne!(original.revision, rearmed.revision);
        assert!(rearmed.try_claim());
        rearmed.release_claim();
        assert!(rearmed.try_claim());
    }
}
