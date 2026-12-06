//! Workspace-owned rule drafts and atomic publication to the interactive controller.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{ErrorKind, Read as _, Write as _},
    net::IpAddr,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};
use transmog_capture::BreakpointPreviewEffects;
use transmog_content::{ContentCodingStack, ContentLimits};
use transmog_core::{
    HeaderBlock, HeaderField, HttpLegVersion, ResponseHead,
    intercept::{BodyPlanKind, ExchangeId, HookEffect, HookEffectAction, HookPhase},
    observe::ExchangeBoundary,
    stream::StreamProtocol,
};
pub use transmog_session::BreakpointRule;
use transmog_session::{
    BreakpointCapture, BreakpointDirection, BreakpointEvidence, BreakpointMatch, BreakpointMode,
    CompiledBreakpointRule, SessionSnapshot, SessionTerminal, breakpoint_can_add_response_body,
    breakpoint_message_skip,
};

use crate::{
    AppError, Application, BreakpointQueueStatus, ErrorCategory,
    breakpoints::{DESKTOP_BODY_LIMIT, RuleAdmission},
    traces::{RequestHeadGaps, recorded_socket_ip},
};

const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
const MAX_RULES: usize = 128;
static UTF8_BODY_HEADERS: LazyLock<HeaderBlock> = LazyLock::new(|| {
    HeaderBlock::from_fields(vec![
        HeaderField::try_new("Content-Type", "text/plain; charset=utf-8")
            .expect("static UTF-8 body type"),
    ])
});

#[cfg(test)]
mod tests;

/// Saved configuration. Reading a saved configuration does not start capture or arm a rule.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BreakpointRuleBook {
    /// Version checked on every write to protect concurrent editors.
    pub revision: u64,
    /// Explicitly authored rules in presentation order.
    pub rules: Vec<BreakpointRule>,
    /// Editing deadline for new decisions.
    pub timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pause_new_matches: Option<bool>,
}

/// Current desktop admission delivered with a completed rule change.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleAdmissionState {
    /// Whether the workspace is pausing new matches.
    pub accepting: bool,
    /// Whether another client has exclusive breakpoint control.
    pub external_controller_active: bool,
}

impl From<BreakpointQueueStatus> for RuleAdmissionState {
    fn from(queue: BreakpointQueueStatus) -> Self {
        Self {
            accepting: queue.accepting,
            external_controller_active: queue.external_controller_active,
        }
    }
}

impl Default for BreakpointRuleBook {
    fn default() -> Self {
        Self {
            revision: 0,
            rules: Vec::new(),
            timeout_ms: 120_000,
            pause_new_matches: None,
        }
    }
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCategory::InvalidInput, message.into(), false)
}

fn unavailable() -> AppError {
    AppError::new(
        ErrorCategory::Unavailable,
        "The saved breakpoint rules could not be read or written.",
        true,
    )
}

impl BreakpointRuleBook {
    fn accepting(&self) -> bool {
        self.pause_new_matches.unwrap_or(true) && self.rules.iter().any(|rule| rule.enabled)
    }

    fn next_revision(&self) -> Result<u64, AppError> {
        self.revision
            .checked_add(1)
            .ok_or_else(|| invalid("Breakpoint rule revision exhausted."))
    }

    fn validate(&self) -> Result<(), AppError> {
        if self.rules.len() > MAX_RULES || !(1_000..=300_000).contains(&self.timeout_ms) {
            return Err(invalid(
                "Choose a timeout from 1 to 300 seconds and at most 128 rules.",
            ));
        }
        let mut ids = HashSet::new();
        for rule in &self.rules {
            if !ids.insert(&rule.id) {
                return Err(invalid("Each breakpoint rule needs its own identifier."));
            }
            rule.compile().map_err(|e| invalid(e.to_string()))?;
        }
        Ok(())
    }

    fn read(path: &Path) -> Result<Self, AppError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(unavailable()),
        };
        let mut bytes = Vec::new();
        file.take((MAX_DOCUMENT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| unavailable())?;
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err(unavailable());
        }
        let book: Self = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        book.validate()?;
        Ok(book)
    }

    fn persist(&self, path: Option<&Path>, expected_revision: u64) -> Result<(), AppError> {
        let bytes = serde_json::to_vec(self).map_err(|_| unavailable())?;
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err(invalid("The saved breakpoint rules exceed 1 MiB."));
        }
        if let Some(path) = path {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            fs::create_dir_all(parent).map_err(|_| unavailable())?;
            // A second workspace window can finish its save between reading and replacing the document.
            let lock = File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path.with_extension("lock"))
                .map_err(|_| unavailable())?;
            lock.try_lock().map_err(|error| match error {
                std::fs::TryLockError::WouldBlock => AppError::new(
                    ErrorCategory::Conflict,
                    "Breakpoint rules are being saved by another editor. Try again shortly.",
                    true,
                ),
                std::fs::TryLockError::Error(_) => unavailable(),
            })?;
            Self::read(path)?.check_revision(expected_revision)?;
            let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(|_| unavailable())?;
            staged
                .write_all(&bytes)
                .and_then(|()| staged.as_file().sync_all())
                .map_err(|_| unavailable())?;
            staged.persist(path).map_err(|_| unavailable())?;
        }
        Ok(())
    }

    fn check_revision(&self, expected: u64) -> Result<(), AppError> {
        if self.revision != expected {
            return Err(AppError::new(
                ErrorCategory::Conflict,
                "Breakpoint rules changed in another editor. Review the current rule before saving.",
                true,
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Library {
    path: Option<Arc<PathBuf>>,
    book: Arc<Mutex<BreakpointRuleBook>>,
}

/// Match counts from the retained capture, with undetermined results identified separately.
#[derive(Default, Serialize)]
pub struct BreakpointPreview {
    /// Distinct requests for which an eligible stage matched.
    pub matched: usize,
    /// Requests lacking evidence needed to decide.
    pub unavailable: usize,
    /// A few matching requests to help the user review scope.
    pub examples: Vec<BreakpointExample>,
}

/// Request identity shown beside preview counts.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointExample {
    /// Captured request method, or a dash when it was unavailable.
    pub method: String,
    /// Captured request URL.
    pub url: String,
    /// The asterisk request target, when used instead of a URL path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_target: Option<&'static str>,
}

/// A complete, editable local response copied from one saved response revision.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedResponseDraft {
    /// Original response status.
    pub status: u16,
    /// Ordered fields valid for the decoded response.
    pub headers: Vec<transmog_control_model::HeaderField>,
    /// Lossless decoded body for local editing.
    pub body_base64: String,
    /// Declared media type, if available.
    pub content_type: Option<String>,
}

struct RetainedBreakpointBody {
    bytes: Vec<u8>,
    response_headers: Option<HeaderBlock>,
}

async fn retained_body(
    app: &Application,
    id: ExchangeId,
    boundary: ExchangeBoundary,
) -> Option<RetainedBreakpointBody> {
    let store = app.inspection_body_store(&format!("{:032x}", id.0))?;
    let (codings, bytes, response_headers) = tokio::task::spawn_blocking(move || {
        let lease = store.open_complete(id, boundary).ok()?;
        let metadata = lease.metadata();
        if metadata.retained_bytes > DESKTOP_BODY_LIMIT as u64 {
            return None;
        }
        let codings = metadata.content_codings.clone();
        let response_headers = store.response_head(id, boundary).map(|head| head.headers);
        let mut bytes = Vec::new();
        lease
            .take(DESKTOP_BODY_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= DESKTOP_BODY_LIMIT).then_some((codings, bytes, response_headers))
    })
    .await
    .ok()??;
    let bytes = crate::inspector::decode_content_with_limit(&codings, bytes, DESKTOP_BODY_LIMIT)
        .await
        .ok()?;
    Some(RetainedBreakpointBody {
        bytes,
        response_headers,
    })
}

async fn preview_message(
    app: &Application,
    snapshot: &SessionSnapshot,
    boundary: ExchangeBoundary,
    compiled: &CompiledBreakpointRule,
    evidence: BreakpointEvidence<'_>,
    head_match: BreakpointMatch,
    response_wire_size: Option<u64>,
) -> BreakpointMatch {
    use BreakpointMatch::Unknown;
    // Missing imported fields could hide CONNECT, HEAD, or streaming framing.
    if !evidence.request_method_known
        || (evidence.response.is_none() && !evidence.request_headers_known)
    {
        return Unknown;
    }
    let headers = evidence
        .response
        .map_or(&evidence.request.headers, |head| &head.headers);
    let wire_request = if evidence.response.is_some() {
        snapshot
            .request_heads
            .iter()
            .find(|head| head.boundary == ExchangeBoundary::UpstreamRequest)
            .map_or(evidence.request, |head| &head.head)
    } else {
        evidence.request
    };
    let test_head = evidence.request.method == "HEAD"
        && preview_can_send_test_response(snapshot, evidence.request);
    if evidence.response.is_some_and(|head| {
        breakpoint_can_add_response_body(evidence.request, head)
            || test_head && (200..=599).contains(&head.status) && head.status != 206
    }) {
        return compiled.matches(&BreakpointEvidence {
            body: Some(&[]),
            body_size_known: true,
            body_headers: Some(headers),
            ..evidence
        });
    }
    if evidence.response.is_some() && evidence.request.method.eq_ignore_ascii_case("HEAD") {
        return Unknown;
    }
    let request_wire_size = if evidence.response.is_none() {
        snapshot.metadata.client_body_length
    } else {
        None
    };
    let wire_size = request_wire_size.or(response_wire_size);
    let limit = NonZeroUsize::new(DESKTOP_BODY_LIMIT).unwrap();
    let observed_source = boundary != ExchangeBoundary::ClientResponse
        || snapshot.breakpoint_local_response.is_none();
    if breakpoint_message_skip(wire_request, evidence.response, headers, wire_size, limit).is_some()
        || observed_source
            && snapshot.bodies.iter().any(|body| {
                body.boundary == boundary && body.observed_bytes > DESKTOP_BODY_LIMIT as u64
            })
    {
        return Unknown;
    }
    if head_match != BreakpointMatch::Match {
        let recorded = if snapshot.imported {
            app.traces.breakpoint_effects(snapshot.exchange_id)
        } else {
            BreakpointPreviewEffects::default()
        };
        if body_at_breakpoint_unknown(snapshot, boundary)
            || boundary == ExchangeBoundary::ClientRequest && recorded.request_body_changed
            || !observed_source && recorded.breakpoint_response_body_changed
        {
            return Unknown;
        }
    }
    let Ok(codings) =
        ContentCodingStack::from_headers(headers, ContentLimits::default().max_coding_layers())
    else {
        return Unknown;
    };
    if codings.is_empty() {
        let completed = snapshot.sequence_loss == 0
            && matches!(snapshot.terminal, Some(SessionTerminal::Completed(_)));
        if response_wire_size == Some(0) || completed && request_wire_size == Some(0) {
            return compiled.matches(&BreakpointEvidence {
                body: Some(&[]),
                body_size_known: true,
                ..evidence
            });
        }
        if completed && head_match == BreakpointMatch::Match {
            return head_match;
        }
    }
    preview_retained_message(app, snapshot, boundary, compiled, evidence).await
}

fn preview_can_send_test_response(
    snapshot: &SessionSnapshot,
    request: &transmog_core::RequestHead,
) -> bool {
    if snapshot.imported
        || !snapshot.metadata.client_addr.ip().is_loopback()
        || snapshot.metadata.websocket_requested
    {
        return false;
    }
    match snapshot.metadata.ingress_version {
        HttpLegVersion::Http2 => true,
        HttpLegVersion::Http1 => {
            snapshot
                .performance
                .transports
                .iter()
                .any(|item| item.leg == "client" && !item.shared)
                && transmog_runtime::client_requested_http1_close(
                    request.headers.values("connection"),
                )
        }
        HttpLegVersion::Http3 => false,
    }
}

async fn preview_retained_message(
    app: &Application,
    snapshot: &SessionSnapshot,
    boundary: ExchangeBoundary,
    compiled: &CompiledBreakpointRule,
    evidence: BreakpointEvidence<'_>,
) -> BreakpointMatch {
    use BreakpointMatch::Unknown;
    let Some(body) = retained_body(app, snapshot.exchange_id, boundary).await else {
        return Unknown;
    };
    if snapshot.imported && evidence.response.is_some() {
        let normalized_response_body = boundary == ExchangeBoundary::ClientResponse
            && app.traces.response_body_utf8(snapshot.exchange_id);
        return body.response_headers.as_ref().map_or(Unknown, |headers| {
            compiled.matches(&evidence.with_retained_response_body(
                &body.bytes,
                headers,
                normalized_response_body,
            ))
        });
    }
    let normalized_request_body = boundary == ExchangeBoundary::ClientRequest
        && snapshot.imported
        && app.traces.request_body_utf8(snapshot.exchange_id);
    compiled.matches(&BreakpointEvidence {
        body: Some(&body.bytes),
        body_size_known: !normalized_request_body,
        body_headers: normalized_request_body.then_some(&*UTF8_BODY_HEADERS),
        ..evidence
    })
}

fn translated_websocket_response(
    snapshot: &SessionSnapshot,
    client_version: HttpLegVersion,
    response: PreviewResponse<'_>,
) -> bool {
    use HttpLegVersion::{Http1, Http2};
    // The response hook sees the translated upgrade between the retained
    // origin observation and any response edits observed at the client.
    response.boundary == ExchangeBoundary::UpstreamResponse
        && matches!(
            (
                client_version,
                response.head.source_version,
                response.head.status
            ),
            (Http2, Http1, 101) | (Http1, Http2, 200..=299)
        )
        && (snapshot.metadata.websocket_requested
            || snapshot
                .stream
                .as_ref()
                .is_some_and(|stream| stream.protocol == StreamProtocol::WebSocket))
}

fn from_breakpoints(effect: &HookEffect) -> bool {
    effect.interceptor.id.as_str() == transmog_session::INTERACTIVE_CONTROL_HOOK_ID
}

pub(crate) fn body_at_breakpoint_unknown(
    snapshot: &SessionSnapshot,
    boundary: ExchangeBoundary,
) -> bool {
    use ExchangeBoundary::{ClientRequest, ClientResponse, UpstreamRequest, UpstreamResponse};
    let phase = match boundary {
        ClientRequest => HookPhase::RequestBody,
        ClientResponse | UpstreamResponse => HookPhase::ResponseBody,
        UpstreamRequest => return false,
    };
    let effects = &snapshot.hook_effects;
    // The desktop registers interactive control after its other hooks. Response
    // body hooks run in reverse order; the client response is captured after them.
    let breakpoint_position = effects
        .iter()
        .find(|effect| from_breakpoints(effect))
        .map(|effect| effect.interceptor.chain_position);
    effects.iter().any(|effect| {
        if effect.phase != phase {
            return false;
        }
        if from_breakpoints(effect) {
            return boundary == ClientResponse
                && snapshot.breakpoint_local_response.is_some()
                && BreakpointPreviewEffects::from_effect(effect).breakpoint_response_body_changed;
        }
        let position = effect.interceptor.chain_position;
        let between_capture_and_pause = if boundary == UpstreamResponse {
            breakpoint_position.is_some_and(|breakpoint| position > breakpoint)
        } else {
            breakpoint_position.is_none_or(|breakpoint| position < breakpoint)
        };
        between_capture_and_pause
            && match &effect.action {
                HookEffectAction::BodyEdit(_) => effect.changed,
                HookEffectAction::BodyPlan {
                    kind: BodyPlanKind::Buffer,
                    ..
                } => !effects.iter().any(|result| {
                    result.phase == phase
                        && result.interceptor == effect.interceptor
                        && matches!(result.action, HookEffectAction::BodyEdit(_))
                        && !result.changed
                }),
                HookEffectAction::BodyPlan { .. } => true,
                _ => false,
            }
    })
}

fn message_eligibility_unknown(
    app: &Application,
    snapshot: &SessionSnapshot,
    phase: HookPhase,
) -> bool {
    // Live message admission checks heads after other head hooks. The audit
    // names affected fields, and forwarded heads can include later body edits.
    (snapshot.imported
        && app
            .traces
            .breakpoint_effects(snapshot.exchange_id)
            .admission_changed(phase))
        || snapshot
            .hook_effects
            .iter()
            .any(|effect| BreakpointPreviewEffects::from_effect(effect).admission_changed(phase))
}

#[derive(Clone, Copy)]
struct PreviewResponse<'a> {
    boundary: ExchangeBoundary,
    head: &'a ResponseHead,
    wire_body_length: Option<u64>,
    body_flattened: bool,
}

fn preview_response<'a>(
    app: &Application,
    snapshot: &'a SessionSnapshot,
) -> Option<PreviewResponse<'a>> {
    use ExchangeBoundary::{ClientResponse, UpstreamResponse};
    if let Some(response) = &snapshot.breakpoint_local_response {
        return Some(PreviewResponse {
            boundary: ClientResponse,
            head: &response.head,
            wire_body_length: response.body_length,
            body_flattened: false,
        });
    }
    let saz_response_flattened =
        snapshot.imported && app.traces.saz_response_flattened(snapshot.exchange_id);
    snapshot
        .response_heads
        .iter()
        .find(|h| h.boundary == UpstreamResponse)
        .or_else(|| {
            let client = snapshot
                .response_heads
                .iter()
                .find(|h| h.boundary == ClientResponse)?;
            // Flat imports supply their response at the client boundary. For
            // native evidence, a client response alone cannot establish which
            // response head the interactive hook could see.
            let flat_import = snapshot.imported
                && !saz_response_flattened
                && app
                    .traces
                    .source_id(&format!("{:032x}", snapshot.exchange_id.0))
                    .and_then(|id| app.traces.metadata(&id))
                    .is_some_and(|source| source.has_flat_response());
            flat_import.then_some(client)
        })
        .map(|response| PreviewResponse {
            boundary: response.boundary,
            head: &response.head,
            wire_body_length: response.ended_at_headers.then_some(0),
            body_flattened: saz_response_flattened && !response.ended_at_headers,
        })
}

fn preview_request_source(
    app: &Application,
    snapshot: &SessionSnapshot,
) -> (Option<IpAddr>, RequestHeadGaps) {
    if !snapshot.imported {
        return (
            Some(snapshot.metadata.client_addr.ip()),
            RequestHeadGaps::default(),
        );
    }
    let (recorded_ip, missing) = app.traces.breakpoint_request_evidence(snapshot.exchange_id);
    let caller = recorded_ip.or_else(|| {
        snapshot
            .performance
            .transports
            .iter()
            .filter(|transport| transport.leg == "client")
            .find_map(|transport| recorded_socket_ip(transport.peer.as_deref()?.parse().ok()?))
    });
    (caller, missing)
}

fn bypasses_breakpoints(app: &Application, snapshot: &SessionSnapshot, method: &str) -> bool {
    crate::composer_response::is_prepared_request(snapshot)
        || (method == "CONNECT"
            && crate::sessions::is_opaque_connect(
                snapshot,
                true,
                app.traces.recorded_blind_connect(snapshot.exchange_id),
            ))
        || snapshot.hook_effects.iter().any(|effect| {
            effect.phase == HookPhase::RequestHead
                && !from_breakpoints(effect)
                && matches!(
                    effect.action,
                    HookEffectAction::Respond { .. } | HookEffectAction::Abort(_)
                )
        })
        || (snapshot.imported
            && app
                .traces
                .request_ended_before_breakpoints(snapshot.exchange_id))
}

fn preview_boundaries(rule: &BreakpointRule) -> &'static [ExchangeBoundary] {
    use ExchangeBoundary::{ClientRequest, UpstreamResponse};
    match (rule.direction, rule.mode) {
        (BreakpointDirection::Request, _) | (BreakpointDirection::Both, BreakpointMode::Next) => {
            &[ClientRequest]
        }
        (BreakpointDirection::Response, _) => &[UpstreamResponse],
        (BreakpointDirection::Both, BreakpointMode::Every) => &[ClientRequest, UpstreamResponse],
    }
}

async fn preview_snapshot(
    app: &Application,
    snapshot: &SessionSnapshot,
    rule: &BreakpointRule,
    compiled: &CompiledBreakpointRule,
    process_instance: Option<&str>,
) -> (BreakpointMatch, Option<BreakpointExample>) {
    use ExchangeBoundary::{ClientRequest, UpstreamResponse};
    let Some(request) = snapshot
        .request_heads
        .iter()
        .find(|h| h.boundary == ClientRequest)
    else {
        return (BreakpointMatch::Unknown, None);
    };
    if bypasses_breakpoints(app, snapshot, &request.head.method) {
        return (BreakpointMatch::NoMatch, None);
    }
    let response = preview_response(app, snapshot);
    let http_version = snapshot
        .performance
        .protocols
        .iter()
        .find(|item| item.boundary == "client-request")
        .map(|item| item.version.as_str());
    let (client_addr, request_head_gaps) = preview_request_source(app, snapshot);
    let mut aggregate = BreakpointMatch::NoMatch;
    for &boundary in preview_boundaries(rule) {
        let response_at_stop = (boundary == UpstreamResponse).then_some(response).flatten();
        let upgrade_at_stop = response_at_stop.is_some_and(|head| {
            translated_websocket_response(snapshot, request.head.source_version, head)
        });
        let evidence = BreakpointEvidence {
            request: &request.head,
            request_method_known: !request_head_gaps.method,
            request_headers_known: !request_head_gaps.headers,
            response: response_at_stop
                .filter(|_| !upgrade_at_stop)
                .map(|response| response.head),
            caller: Some(&snapshot.metadata.client_identity),
            client_addr,
            process_instance: process_instance.filter(|_| !snapshot.imported),
            http_version,
            body: None,
            body_size_known: false,
            body_headers: None,
        };
        let mut result = compiled.matches(&evidence);
        if boundary == UpstreamResponse && response.is_none() {
            if result != BreakpointMatch::NoMatch {
                aggregate = BreakpointMatch::Unknown;
            }
            continue;
        }
        if rule.capture == BreakpointCapture::Message && compiled.could_match_with_body(&evidence) {
            let phase = if boundary == ClientRequest {
                HookPhase::RequestHead
            } else {
                HookPhase::ResponseHead
            };
            result = if upgrade_at_stop
                || response_at_stop.is_some_and(|head| head.body_flattened)
                || message_eligibility_unknown(app, snapshot, phase)
            {
                BreakpointMatch::Unknown
            } else {
                let source = response_at_stop.map_or(boundary, |head| head.boundary);
                let wire_body_length = response_at_stop.and_then(|head| head.wire_body_length);
                preview_message(
                    app,
                    snapshot,
                    source,
                    compiled,
                    evidence,
                    result,
                    wire_body_length,
                )
                .await
            };
        }
        match result {
            BreakpointMatch::Match => {
                return (
                    result,
                    Some(BreakpointExample {
                        method: if request_head_gaps.method {
                            "—".into()
                        } else {
                            request.head.method.clone()
                        },
                        url: crate::request_actions::url(&request.head),
                        request_target: (request.head.target.path == "*").then_some("*"),
                    }),
                );
            }
            BreakpointMatch::Unknown => aggregate = result,
            BreakpointMatch::NoMatch => {}
        }
    }
    (aggregate, None)
}

impl Library {
    pub(crate) fn new(path: Option<&Path>) -> Self {
        Self {
            path: path.map(|p| Arc::new(p.with_extension("breakpoints.json"))),
            book: Arc::default(),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, BreakpointRuleBook>, AppError> {
        let mut guard = self
            .book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(path) = &self.path {
            *guard = BreakpointRuleBook::read(path)?;
        }
        Ok(guard)
    }
}

impl Application {
    /// Copies a saved response into the selected paused request's draft.
    ///
    /// # Errors
    /// Rejects stale requests, unavailable revisions and over-limit or unreadable bodies.
    pub async fn breakpoint_saved_response(
        &self,
        correlation: &crate::BreakpointCorrelation,
        reference: &str,
    ) -> Result<SavedResponseDraft, AppError> {
        self.breakpoints.verify_local_response_target(correlation)?;
        let limit = self.breakpoint_queue_status().body_limit;
        let result = self
            .response_assets
            .breakpoint_draft(reference, limit)
            .await?;
        self.breakpoints.verify_local_response_target(correlation)?;
        Ok(result)
    }

    /// Previews live matching semantics against a bounded-in-time set of retained requests.
    /// # Errors
    /// Reports invalid filter structure and expressions before scanning traffic.
    pub async fn preview_breakpoint_rule(
        &self,
        rule: BreakpointRule,
    ) -> Result<BreakpointPreview, AppError> {
        let compiled = rule.compile().map_err(|e| invalid(e.to_string()))?;
        let catalog = self.service.catalog();
        let mut preview = BreakpointPreview::default();
        let Some((latest, _)) = catalog.ordered_ids(None, None, true, 1).pop() else {
            return Ok(preview);
        };
        if rule.capture == BreakpointCapture::Message
            && let Some(store) = self.body_store().cloned()
        {
            // The catalog can show completion before accepted body writes finish.
            let _ = tokio::task::spawn_blocking(move || store.flush()).await;
        }
        // Running process identities are available only on the current pause queue.
        let paused_process_instances: HashMap<_, _> = self
            .breakpoint_queue_status()
            .paused
            .into_iter()
            .filter_map(|pause| {
                let instance = pause.caller_instance?;
                let id = ExchangeId(u128::from_str_radix(&pause.exchange_id, 16).ok()?);
                Some((id, instance))
            })
            .collect();
        let mut after = None;
        loop {
            let rows = catalog.ordered_ids(after, latest.checked_add(1), false, 128);
            if rows.is_empty() {
                break;
            }
            for (number, id) in rows {
                after = Some(number);
                let Some(snapshot) = catalog.get_metadata(id) else {
                    preview.unavailable += 1;
                    continue;
                };
                let instance = paused_process_instances.get(&id).map(String::as_str);
                let (result, example) =
                    preview_snapshot(self, &snapshot, &rule, &compiled, instance).await;
                match result {
                    BreakpointMatch::Match => {
                        preview.matched += 1;
                        if preview.examples.len() < 5
                            && let Some(example) = example
                        {
                            preview.examples.push(example);
                        }
                    }
                    BreakpointMatch::Unknown => preview.unavailable += 1,
                    BreakpointMatch::NoMatch => {}
                }
            }
            tokio::task::yield_now().await;
        }
        Ok(preview)
    }
    /// Returns saved rule settings independently of controller ownership.
    /// # Errors
    /// Returns a storage error for an unreadable rule book.
    pub fn saved_breakpoint_rules(&self) -> Result<BreakpointRuleBook, AppError> {
        Ok(self.breakpoint_rules.lock()?.clone())
    }

    /// Validates a whole draft, keeps its previous revision during failure, and
    /// publishes an enabled edit for future admissions.
    /// # Errors
    /// Reports stale edits, invalid matches, storage or controller ownership errors.
    pub fn save_breakpoint_rules(
        &self,
        expected_revision: u64,
        rules: Vec<BreakpointRule>,
        timeout_ms: u64,
    ) -> Result<(BreakpointRuleBook, RuleAdmissionState), AppError> {
        let mut guard = self.breakpoint_rules.lock()?;
        let current = &*guard;
        current.check_revision(expected_revision)?;
        let next = BreakpointRuleBook {
            revision: current.next_revision()?,
            rules,
            timeout_ms,
            pause_new_matches: current.pause_new_matches,
        };
        next.validate()?;
        let path = self.breakpoint_rules.path.as_deref().map(PathBuf::as_path);
        let persist = || next.persist(path, expected_revision);
        let status = self.breakpoints.set_rules_after(
            &next.rules,
            timeout_ms,
            RuleAdmission::Save {
                requested: next.accepting(),
                first_enabled: !current.rules.iter().any(|rule| rule.enabled),
            },
            persist,
        )?;
        *guard = next.clone();
        Ok((next, status.into()))
    }

    /// Restores the workspace's saved pausing mode inside the desktop runtime.
    /// # Errors
    /// Reports unavailable storage or controller conflicts.
    pub fn restore_saved_breakpoint_rules(&self) -> Result<(), AppError> {
        let book = self.breakpoint_rules.lock()?;
        if book.accepting() && !self.breakpoint_queue_status().enabled {
            self.set_breakpoint_rules_after(&book.rules, book.timeout_ms, Some(true), || Ok(()))?;
        }
        Ok(())
    }

    /// Saves whether the desktop should pause new matches and applies that mode.
    /// Existing pauses and one-time claims keep their live state.
    /// # Errors
    /// Reports an empty selection when starting, unavailable storage, or controller conflicts.
    pub fn set_saved_breakpoint_pausing(
        &self,
        accepting: bool,
    ) -> Result<(BreakpointRuleBook, RuleAdmissionState), AppError> {
        let mut book = self.breakpoint_rules.lock()?;
        if accepting && !book.rules.iter().any(|r| r.enabled) {
            return Err(invalid("Enable a breakpoint rule first."));
        }
        let path = self.breakpoint_rules.path.as_deref().map(PathBuf::as_path);
        let pause_new_matches = (!accepting).then_some(false);
        let update = if book.pause_new_matches == pause_new_matches {
            None
        } else {
            Some(BreakpointRuleBook {
                revision: book.next_revision()?,
                pause_new_matches,
                ..book.clone()
            })
        };
        let status =
            self.set_breakpoint_rules_after(&book.rules, book.timeout_ms, Some(accepting), || {
                update
                    .as_ref()
                    .map_or(Ok(()), |next| next.persist(path, book.revision))
            })?;
        if let Some(update) = update {
            *book = update;
        }
        Ok((book.clone(), status.into()))
    }

    /// Allows an explicitly selected one-time rule to match again.
    /// # Errors
    /// Reports stale revisions, stopped controllers or unavailable rules.
    pub fn rearm_saved_breakpoint_rule(
        &self,
        id: &str,
        expected_revision: u64,
    ) -> Result<BreakpointRuleBook, AppError> {
        let book = self.breakpoint_rules.lock()?;
        book.check_revision(expected_revision)?;
        self.rearm_live_breakpoint_rule(id)?;
        Ok(book.clone())
    }

    /// Rearms a saved rule and identifies its next-match revision for the desktop.
    /// # Errors
    /// Reports stale revisions, stopped controllers or unavailable rules.
    pub fn rearm_saved_desktop_breakpoint_rule(
        &self,
        id: &str,
        expected_revision: u64,
    ) -> Result<crate::BreakpointRearm, AppError> {
        let book = self.breakpoint_rules.lock()?;
        book.check_revision(expected_revision)?;
        self.breakpoints.rearm_rule_with_ticket(id)
    }
}
