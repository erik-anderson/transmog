use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use transmog_control_model::{
    BreakpointPhase, BreakpointReason, BreakpointSkipKind, Capability, ControlExchangeId,
    DecisionAction, DecisionCommand, EventKind, Handshake,
};
use transmog_control_transport::TransportConfig;
use transmog_core::{SENSITIVE_HEADER_NAMES, intercept::ExchangeId};
use transmog_session::{
    ApplicationSessionService, AttachedController, BreakpointRule, ControlConnectionError,
    ControlPhase, ControlPolicy, ControllerKind, ControllerMessage, DecisionEnd,
    LiveBreakpointRules, PendingDecision, ResponseFollowStatus, ServiceStatus,
    validate_breakpoint_action,
};

use crate::{AppError, ErrorCategory};

const MAX_BODY_EDIT_BYTES: usize = 16 * 1024 * 1024;
const MAX_PENDING_DECISIONS: usize = 256;
const RECENT_BREAKPOINT_EVENTS: usize = 128;
pub(crate) const DESKTOP_BODY_LIMIT: usize = 4 * 1024 * 1024;

#[cfg(test)]
mod live_tests;

/// Breakpoint phase enabled by the product.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointPhaseInput {
    /// Request head before routing.
    RequestHead,
    /// Complete decoded request body.
    RequestBody,
    /// Complete decoded request and its uncommitted head.
    RequestMessage,
    /// Response head before downstream commitment.
    ResponseHead,
    /// Complete decoded response body.
    ResponseBody,
    /// Complete decoded response and its uncommitted head.
    ResponseMessage,
}

/// Finite interactive controller settings.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointSettings {
    /// Exact original-target hosts; empty preserves the desktop's unrestricted breakpoint choice.
    #[serde(default)]
    pub hosts: BTreeSet<String>,
    /// Explicitly enabled phases.
    pub phases: BTreeSet<BreakpointPhaseInput>,
    /// Maximum complete body edit size.
    pub body_limit: usize,
    /// Maximum simultaneous queued decisions.
    pub max_pending: usize,
    /// Per-decision fail-closed deadline in milliseconds.
    pub timeout_ms: u64,
}

impl Default for BreakpointSettings {
    fn default() -> Self {
        Self {
            hosts: BTreeSet::new(),
            phases: BTreeSet::from([
                BreakpointPhaseInput::RequestHead,
                BreakpointPhaseInput::ResponseHead,
            ]),
            body_limit: 4 * 1024 * 1024,
            max_pending: 64,
            timeout_ms: 30_000,
        }
    }
}

/// One paused exchange with bounded editable input.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PausedExchange {
    /// Controller-local single-use decision identifier.
    pub decision_id: u64,
    /// Opaque exchange identifier.
    pub exchange_id: String,
    /// Exact hook phase.
    pub phase: BreakpointPhaseInput,
    /// Editable request head, when applicable.
    pub request_head: Option<transmog_control_model::RequestHead>,
    /// Editable response head, when applicable.
    pub response_head: Option<transmog_control_model::ResponseHead>,
    /// Complete decoded body as hexadecimal, when applicable.
    pub body_hex: Option<String>,
    /// Stable Hooks v2 attribution recorded for any modification.
    pub hook_id: &'static str,
    /// Producer deadline as a Unix timestamp in milliseconds for display.
    pub expires_at_unix_ms: u64,
}

/// Current breakpoint-controller state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointStatus {
    /// Opaque ownership generation; changes with every new controller attachment.
    pub controller_id: Option<String>,
    /// Whether the exclusive controller worker is attached.
    pub enabled: bool,
    /// Bounded decisions awaiting replies.
    pub paused: Vec<PausedExchange>,
}

/// One correlated operator action.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointDecision {
    /// Controller-local decision identifier.
    pub decision_id: u64,
    /// Opaque exchange identifier from [`PausedExchange`].
    pub exchange_id: String,
    /// Continue, replace, or abort action.
    pub action: DecisionAction,
}

/// Stable desktop queue information that excludes editable message bytes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PausedSummary {
    /// Controller-local decision identifier.
    pub decision_id: u64,
    /// Opaque exchange identity.
    pub exchange_id: String,
    /// Exact decision phase.
    pub phase: BreakpointPhaseInput,
    /// Original request method.
    pub method: String,
    /// Original request scheme.
    pub scheme: String,
    /// Original destination host.
    pub host: String,
    /// Original target authority, including any retained explicit default port.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
    /// Original destination port.
    pub port: u16,
    /// Original request path and query.
    pub path_and_query: String,
    /// Response status, when known.
    pub status: Option<u16>,
    /// Resolved caller label or client IP.
    pub caller: Option<String>,
    /// Resolved running process identity, when available.
    pub caller_instance: Option<String>,
    /// Fixed wall-clock projection of the producer deadline.
    pub expires_at_unix_ms: u64,
    /// Rule revisions associated with the pause or skip.
    pub matched_rules: Vec<BreakpointReason>,
}

/// Editable content loaded for one selected pause.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointDetail {
    #[serde(flatten)]
    /// Small information already available in the queue.
    pub summary: PausedSummary,
    /// Editable head for a request pause.
    pub request_head: Option<transmog_control_model::RequestHead>,
    /// Editable head for a response pause.
    pub response_head: Option<transmog_control_model::ResponseHead>,
    /// Request head observed at the upstream boundary, independent of the editable response.
    pub sent_request: Option<transmog_control_model::RequestHead>,
    /// Request method that governs body semantics for this response pause.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_body_method: Option<String>,
    /// Whether this connection can deliver an explicitly authored test response body.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_test_response_body: bool,
    /// Whether the complete response editor started from headers without a body.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub empty_response_at_headers: bool,
    /// Original value lengths by position for redacted request headers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sent_request_redactions: Vec<(usize, Option<usize>)>,
    /// Header names masked when inspecting this draft outside its live editor.
    pub draft_redacted_header_names: &'static [&'static str],
    /// Complete decoded body bytes as hexadecimal.
    pub body_hex: Option<String>,
    /// Hook identity used for effect attribution.
    pub hook_id: &'static str,
    /// Declared content type, when readable.
    pub content_type: Option<String>,
    /// Complete decoded body size.
    pub body_size: Option<usize>,
    /// Content codings declared for the source body.
    pub body_encodings: Vec<String>,
    /// Declared size of the source body, when known.
    pub wire_body_size: Option<u64>,
    /// Why this pause fell back to headers, when complete-message editing was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_unavailable_reason: Option<BreakpointSkipKind>,
}

/// Complete correlation for any operation on a paused desktop exchange.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BreakpointCorrelation {
    /// Opaque controller admission identity.
    pub controller_id: String,
    /// Controller-local decision identifier.
    pub decision_id: u64,
    /// Opaque exchange identity.
    pub exchange_id: String,
    /// Exact decision phase.
    pub phase: BreakpointPhaseInput,
}

/// Resolution or terminal condition of a queued decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointOutcomeKind {
    /// The original message was released.
    Continued,
    /// A message edit was accepted.
    Edited,
    /// The operator closed the exchange.
    Aborted,
    /// The transport enforced the decision deadline.
    TimedOut,
    /// The pending exchange closed before the decision.
    ClientDisconnected,
    /// The lease stopped owning this decision.
    ControllerDetached,
    /// The operator supplied a local reply.
    RespondedLocally,
}

/// Terminal record for one paused exchange.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointOutcome {
    /// Opaque controller admission identity.
    pub controller_id: Option<String>,
    /// Controller-local decision identifier.
    pub decision_id: u64,
    /// Opaque exchange identity.
    pub exchange_id: String,
    /// Exact decision phase.
    pub phase: BreakpointPhaseInput,
    /// Observed outcome.
    pub kind: BreakpointOutcomeKind,
}

/// Evidence that an eligible pause was skipped.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointSkip {
    /// Opaque exchange identity.
    pub exchange_id: String,
    /// Exact decision phase.
    pub phase: BreakpointPhaseInput,
    /// Observed outcome.
    pub kind: BreakpointSkipKind,
    /// Rule revisions associated with the pause or skip.
    pub matched_rules: Vec<BreakpointReason>,
}

/// Identifies the new live claim created by rearming one saved rule.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointRearm {
    /// Opaque controller admission identity.
    pub controller_id: String,
    /// Live rule revision included in the next matching pause.
    pub rule_revision: u64,
}

/// Current desktop breakpoint queue and recent decisions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointQueueStatus {
    /// Opaque controller admission identity.
    pub controller_id: Option<String>,
    /// Whether an interactive controller is attached.
    pub enabled: bool,
    /// Whether new automatic pauses are armed.
    pub accepting: bool,
    /// Whether another client currently has exclusive control of breakpoints.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub external_controller_active: bool,
    /// Bound on complete editable body bytes.
    pub body_limit: usize,
    /// Current decisions without editable payloads.
    pub paused: Vec<PausedSummary>,
    /// Recent decisions and observed terminal outcomes.
    pub outcomes: Vec<BreakpointOutcome>,
    /// Recent reasons a candidate pause was skipped.
    pub skips: Vec<BreakpointSkip>,
    /// One-shot rules that already claimed an exchange.
    pub spent_rule_ids: Vec<String>,
    /// Live revisions of the currently enabled one-shot rules.
    pub armed_rule_revisions: BTreeMap<String, u64>,
    /// Rearmed revisions whose pause has already ended.
    pub resolved_rule_revisions: BTreeMap<String, u64>,
    /// Tracked exchanges that ended after the operator requested a response pause.
    pub ended_response_follows: Vec<String>,
    /// Tracked responses that continued when the breakpoint queue was full.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_response_follows: Vec<String>,
    /// Whether the specifically requested follow still has capture or controller evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_follow_available: Option<bool>,
    /// Additional header names to mask in a newly released request snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_request_redacted_header_names: Option<&'static [&'static str]>,
}

#[derive(Clone, Copy)]
pub(crate) enum RuleAdmission {
    Preserve,
    Set(bool),
    Save {
        requested: bool,
        first_enabled: bool,
    },
}

enum ControllerAttachError {
    Occupied,
    Other(AppError),
}

impl From<AppError> for ControllerAttachError {
    fn from(error: AppError) -> Self {
        Self::Other(error)
    }
}

impl From<ControllerAttachError> for AppError {
    fn from(error: ControllerAttachError) -> Self {
        match error {
            ControllerAttachError::Occupied => attachment_conflict(),
            ControllerAttachError::Other(error) => error,
        }
    }
}

struct RearmedRule {
    revision: u64,
    resolved: bool,
}

struct State {
    controller_id: Option<String>,
    enabled: bool,
    pending: BTreeMap<u64, PendingDecision>,
    worker: Option<JoinHandle<()>>,
    live: Option<LiveBreakpointRules>,
    outcomes: VecDeque<BreakpointOutcome>,
    skips: VecDeque<BreakpointSkip>,
    rearmed_rules: BTreeMap<String, RearmedRule>,
}

#[derive(Clone)]
pub(crate) struct BreakpointManager {
    service: ApplicationSessionService,
    build_id: Arc<str>,
    state: Arc<Mutex<State>>,
}

impl BreakpointManager {
    pub(crate) fn new(service: ApplicationSessionService, build_id: Arc<str>) -> Self {
        Self {
            service,
            build_id,
            state: Arc::new(Mutex::new(State {
                controller_id: None,
                enabled: false,
                pending: BTreeMap::new(),
                worker: None,
                live: None,
                outcomes: VecDeque::new(),
                skips: VecDeque::new(),
                rearmed_rules: BTreeMap::new(),
            })),
        }
    }

    pub(crate) fn enable(
        &self,
        settings: &BreakpointSettings,
    ) -> Result<BreakpointStatus, AppError> {
        validate_settings(settings)?;
        let mut admission = self.lock();
        refresh(&mut admission);
        if admission.enabled {
            return Err(attachment_conflict());
        }
        let (controller, controller_id, runtime) = self.connect(settings, None)?;
        self.install(&mut admission, controller, controller_id, &runtime);
        Ok(status(&admission))
    }

    fn connect(
        &self,
        settings: &BreakpointSettings,
        live: Option<LiveBreakpointRules>,
    ) -> Result<(AttachedController, String, tokio::runtime::Handle), ControllerAttachError> {
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "A breakpoint controller identity could not be created",
                true,
            )
        })?;
        let controller_id = format!("{:032x}", u128::from_le_bytes(nonce));
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "interactive breakpoint controller requires an async runtime",
                false,
            )
        })?;
        let phases = settings
            .phases
            .iter()
            .copied()
            .map(control_phase)
            .collect::<BTreeSet<_>>();
        let mut peer = Handshake::v0(self.build_id.to_string(), settings.body_limit);
        peer.capabilities = settings
            .phases
            .iter()
            .copied()
            .map(capability)
            .chain(std::iter::once(Capability::HookEffects))
            .collect();
        let transport = TransportConfig {
            event_capacity: NonZeroUsize::new(256).expect("constant is nonzero"),
            decision_capacity: NonZeroUsize::new(settings.max_pending)
                .expect("validated as nonzero"),
            decision_timeout: Duration::from_millis(settings.timeout_ms),
        };
        let policy = ControlPolicy {
            hosts: settings.hosts.clone(),
            phases,
            body_limit: NonZeroUsize::new(settings.body_limit).expect("validated as nonzero"),
        };
        let connector = self.service.controller();
        let controller = if let Some(live) = live {
            connector.connect_rules(&peer, transport, policy, live)
        } else {
            connector.connect(&peer, transport, policy)
        }
        .map_err(|error| match error {
            ControlConnectionError::AlreadyAttached => ControllerAttachError::Occupied,
            _ => AppError::new(ErrorCategory::Conflict, error.to_string(), false).into(),
        })?;
        Ok((controller, controller_id, runtime))
    }

    fn install(
        &self,
        admission: &mut State,
        controller: AttachedController,
        controller_id: String,
        runtime: &tokio::runtime::Handle,
    ) {
        let state = Arc::clone(&self.state);
        admission.enabled = true;
        admission.controller_id = Some(controller_id.clone());
        let worker = runtime.spawn(async move {
            let mut controller = controller;
            while let Some(message) = controller.recv().await {
                let mut state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.controller_id.as_deref() != Some(&controller_id) {
                    break;
                }
                match message {
                    ControllerMessage::Decision(decision) => {
                        refresh(&mut state);
                        let id = decision.request().decision_id.0;
                        if state.pending.len() < MAX_PENDING_DECISIONS {
                            state.pending.insert(id, *decision);
                        }
                    }
                    ControllerMessage::Event(event) => {
                        if let EventKind::BreakpointSkipped {
                            phase,
                            reason,
                            matched_rules,
                        } = event.kind
                        {
                            let skip = BreakpointSkip {
                                exchange_id: format!("{:032x}", event.exchange_id.0),
                                phase: phase_input(phase),
                                kind: reason,
                                matched_rules,
                            };
                            if state.skips.back() != Some(&skip) {
                                remember(&mut state.skips, skip);
                            }
                        }
                    }
                }
            }
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.controller_id.as_deref() == Some(&controller_id) {
                detach(&mut state);
            }
        });
        admission.worker = Some(worker);
    }

    pub(crate) fn set_rules_after(
        &self,
        rules: &[BreakpointRule],
        timeout_ms: u64,
        admission: RuleAdmission,
        persist: impl FnOnce() -> Result<(), AppError>,
    ) -> Result<BreakpointQueueStatus, AppError> {
        if rules.len() > 128 || !(100..=300_000).contains(&timeout_ms) {
            return Err(invalid_input(
                "Use at most 128 rules and a deadline between 100 and 300000 milliseconds",
            ));
        }
        let mut ids = BTreeSet::new();
        let compiled = rules
            .iter()
            .map(|rule| {
                if !ids.insert(&rule.id) {
                    return Err(invalid_input("Breakpoint rule IDs must be unique"));
                }
                rule.compile()
                    .map(|compiled| (rule.clone(), compiled))
                    .map_err(|error| invalid_input(error.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut state = self.lock();
        refresh(&mut state);
        let has_active = rules.iter().any(|rule| rule.enabled);
        let accepting = has_active
            && match admission {
                RuleAdmission::Preserve => state
                    .live
                    .as_ref()
                    .is_none_or(LiveBreakpointRules::accepting),
                RuleAdmission::Set(accepting) => accepting,
                RuleAdmission::Save {
                    requested,
                    first_enabled,
                } => {
                    requested
                        && (state
                            .live
                            .as_ref()
                            .is_some_and(LiveBreakpointRules::accepting)
                            || first_enabled && (!state.enabled || state.live.is_some()))
                }
            };
        if let Some(live) = &state.live {
            persist()?;
            live.apply(compiled, Duration::from_millis(timeout_ms), accepting);
            let revisions = live.one_shot_revisions();
            state
                .rearmed_rules
                .retain(|id, rule| revisions.get(id) == Some(&rule.revision));
        } else if accepting {
            if state.enabled {
                return Err(attachment_conflict());
            }
            let settings = BreakpointSettings {
                phases: BTreeSet::from([
                    BreakpointPhaseInput::RequestHead,
                    BreakpointPhaseInput::RequestBody,
                    BreakpointPhaseInput::ResponseHead,
                    BreakpointPhaseInput::ResponseBody,
                ]),
                body_limit: DESKTOP_BODY_LIMIT,
                timeout_ms,
                ..BreakpointSettings::default()
            };
            let live = LiveBreakpointRules::default();
            let (controller, generation, runtime) =
                match self.connect(&settings, Some(live.clone())) {
                    Ok(attached) => attached,
                    Err(ControllerAttachError::Occupied)
                        if matches!(admission, RuleAdmission::Save { .. }) =>
                    {
                        persist()?;
                        return Ok(self.snapshot_queue(&state, None));
                    }
                    Err(error) => return Err(error.into()),
                };
            persist()?;
            live.apply(compiled, Duration::from_millis(timeout_ms), true);
            state.live = Some(live);
            self.install(&mut state, controller, generation, &runtime);
        } else {
            persist()?;
        }
        Ok(self.snapshot_queue(&state, None))
    }

    pub(crate) fn stop_pausing(&self) -> BreakpointQueueStatus {
        let mut state = self.lock();
        refresh(&mut state);
        if let Some(live) = &state.live {
            live.stop();
        }
        self.snapshot_queue(&state, None)
    }

    pub(crate) fn rearm_rule(&self, id: &str) -> Result<BreakpointQueueStatus, AppError> {
        let mut state = self.lock();
        Self::rearm_rule_locked(&mut state, id)?;
        Ok(self.snapshot_queue(&state, None))
    }

    pub(crate) fn rearm_rule_with_ticket(&self, id: &str) -> Result<BreakpointRearm, AppError> {
        let mut state = self.lock();
        Self::rearm_rule_locked(&mut state, id)
    }

    fn rearm_rule_locked(state: &mut State, id: &str) -> Result<BreakpointRearm, AppError> {
        refresh(state);
        let unavailable = || invalid_input("Select an enabled one-shot breakpoint rule");
        let controller_id = state.controller_id.clone().ok_or_else(unavailable)?;
        let rule_revision = state
            .live
            .as_ref()
            .and_then(|live| live.rearm_with_revision(id))
            .ok_or_else(unavailable)?;
        state.rearmed_rules.insert(
            id.to_owned(),
            RearmedRule {
                revision: rule_revision,
                resolved: false,
            },
        );
        Ok(BreakpointRearm {
            controller_id,
            rule_revision,
        })
    }

    pub(crate) fn queue_status(&self) -> BreakpointQueueStatus {
        let mut state = self.lock();
        refresh(&mut state);
        self.snapshot_queue(&state, None)
    }

    fn snapshot_queue(
        &self,
        state: &State,
        requested_follow: Option<ControlExchangeId>,
    ) -> BreakpointQueueStatus {
        queue_status_for_follow(
            state,
            requested_follow,
            self.service.controller().controller_kind(),
        )
    }

    pub(crate) fn queue_status_following(&self, exchange_id: &str) -> BreakpointQueueStatus {
        let mut state = self.lock();
        refresh(&mut state);
        let Ok(id) = parse_exchange_id(exchange_id) else {
            let mut status = self.snapshot_queue(&state, None);
            status.response_follow_available = Some(false);
            return status;
        };
        let mut status = self.snapshot_queue(&state, Some(ControlExchangeId(id)));
        drop(state);
        let tracked = status.response_follow_available == Some(true);
        let exchange_id = format!("{id:032x}");
        if status.ended_response_follows.contains(&exchange_id)
            || status.skipped_response_follows.contains(&exchange_id)
        {
            return status;
        }
        let ended = if tracked {
            matches!(
                self.service.status(),
                ServiceStatus::Stopped | ServiceStatus::Failed { .. }
            )
        } else {
            // Retained Traffic can provide terminal evidence after follow history expires.
            let session = self.service.catalog().get_metadata(ExchangeId(id));
            status.response_follow_available = Some(session.is_some());
            session.is_some_and(|session| session.terminal.is_some())
        };
        if ended {
            status.ended_response_follows.push(exchange_id);
        }
        status
    }

    pub(crate) fn verify_local_response_target(
        &self,
        correlation: &BreakpointCorrelation,
    ) -> Result<(), AppError> {
        let mut state = self.lock();
        refresh(&mut state);
        correlated(&state, correlation)?;
        if matches!(
            correlation.phase,
            BreakpointPhaseInput::RequestHead | BreakpointPhaseInput::RequestMessage
        ) {
            Ok(())
        } else {
            Err(invalid_input(
                "Choose a paused request to use a saved response.",
            ))
        }
    }

    pub(crate) fn detail(
        &self,
        correlation: &BreakpointCorrelation,
    ) -> Result<BreakpointDetail, AppError> {
        let mut state = self.lock();
        refresh(&mut state);
        let pending = correlated(&state, correlation)?;
        let request = pending.request();
        let context = &request.context;
        let mut detail = BreakpointDetail {
            summary: summary(pending),
            request_head: request.request_head.clone(),
            response_head: request.response_head.clone(),
            sent_request: context.sent_request.clone(),
            response_body_method: context.response_body_method.clone(),
            allow_test_response_body: context.allow_test_response_body,
            empty_response_at_headers: context.empty_response_at_headers,
            sent_request_redactions: context.sent_request_redactions.clone(),
            draft_redacted_header_names: if context.redact_draft_headers {
                SENSITIVE_HEADER_NAMES
            } else {
                &[]
            },
            body_hex: None,
            hook_id: transmog_session::INTERACTIVE_CONTROL_HOOK_ID,
            content_type: context.content_type.clone(),
            body_size: request.body.as_ref().map(Vec::len),
            body_encodings: context.body_encodings.clone(),
            wire_body_size: context.wire_body_size,
            body_unavailable_reason: context.body_unavailable_reason,
        };
        let body = request.body.clone();
        drop(state);
        detail.body_hex = body.as_deref().map(body_hex);
        Ok(detail)
    }

    pub(crate) fn decide_desktop(
        &self,
        correlation: &BreakpointCorrelation,
        action: DecisionAction,
    ) -> Result<BreakpointQueueStatus, AppError> {
        let mut state = self.lock();
        refresh(&mut state);
        let pending = correlated(&state, correlation)?;
        validate_breakpoint_action(pending.request(), &action, pending.max_body_edit_bytes())
            .map_err(invalid_input)?;
        let follow = matches!(
            &action,
            DecisionAction::ContinueAndPauseResponse
                | DecisionAction::ReplaceRequestHeadAndPauseResponse { .. }
                | DecisionAction::ReplaceRequestMessageAndPauseResponse { .. }
        )
        .then_some(pending.request().exchange_id);
        if let Some(exchange_id) = follow {
            let live = state.live.clone().ok_or_else(stale_decision)?;
            live.begin_response_follow(exchange_id, || {
                reply(&mut state, correlation.decision_id, action)
            })?;
        } else {
            reply(&mut state, correlation.decision_id, action)?;
        }
        let mut status = self.snapshot_queue(&state, None);
        if follow.is_some() && self.service.redact_sensitive_headers() {
            status.submitted_request_redacted_header_names = Some(SENSITIVE_HEADER_NAMES);
        }
        Ok(status)
    }

    pub(crate) fn continue_paused(
        &self,
        correlations: &[BreakpointCorrelation],
    ) -> Result<BreakpointQueueStatus, AppError> {
        if correlations.len() > MAX_PENDING_DECISIONS {
            return Err(invalid_input("Too many paused exchanges were selected"));
        }
        let mut state = self.lock();
        refresh(&mut state);
        let mut ids = BTreeSet::new();
        for correlation in correlations {
            correlated(&state, correlation)?;
            ids.insert(correlation.decision_id);
        }
        for id in ids {
            // The exchange may naturally end after the entire selection has been checked.
            let _ = reply(&mut state, id, DecisionAction::Continue);
        }
        refresh(&mut state);
        Ok(self.snapshot_queue(&state, None))
    }

    pub(crate) async fn disable(&self) -> BreakpointStatus {
        self.disable_owned(None).await
    }

    pub(crate) async fn disable_owned(&self, owner: Option<&str>) -> BreakpointStatus {
        self.disable_matching(owner, false).await
    }

    pub(crate) async fn disable_unless_live_rules(&self) {
        self.disable_matching(None, true).await;
    }

    async fn disable_matching(
        &self,
        owner: Option<&str>,
        preserve_live_rules: bool,
    ) -> BreakpointStatus {
        let worker = {
            let mut state = self.lock();
            if ((preserve_live_rules || owner.is_some()) && state.live.is_some())
                || owner.is_some_and(|owner| state.controller_id.as_deref() != Some(owner))
            {
                return status(&state);
            }
            detach(&mut state);
            state.worker.take()
        };
        if let Some(worker) = worker {
            worker.abort();
            let _ = worker.await;
        }
        self.status()
    }

    pub(crate) fn status(&self) -> BreakpointStatus {
        let mut state = self.lock();
        refresh(&mut state);
        status(&state)
    }

    pub(crate) fn decide(
        &self,
        decision: BreakpointDecision,
    ) -> Result<BreakpointStatus, AppError> {
        self.decide_owned(None, decision)
    }

    pub(crate) fn status_owned(&self, owner: &str) -> Result<BreakpointStatus, AppError> {
        let mut state = self.lock();
        if !state.enabled || state.live.is_some() || state.controller_id.as_deref() != Some(owner) {
            return Err(owner_conflict());
        }
        refresh(&mut state);
        Ok(status(&state))
    }

    pub(crate) fn decide_owned(
        &self,
        owner: Option<&str>,
        decision: BreakpointDecision,
    ) -> Result<BreakpointStatus, AppError> {
        let exchange = parse_exchange_id(&decision.exchange_id)?;
        {
            let mut state = self.lock();
            if state.live.is_some()
                || owner.is_some_and(|owner| state.controller_id.as_deref() != Some(owner))
            {
                return Err(owner_conflict());
            }
            let pending = state.pending.get(&decision.decision_id).ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Conflict,
                    "breakpoint decision is stale or already answered",
                    false,
                )
            })?;
            if pending.request().exchange_id.0 != exchange {
                return Err(AppError::new(
                    ErrorCategory::InvalidInput,
                    "breakpoint correlation does not match",
                    false,
                ));
            }
            validate_action(pending.request().phase, &decision.action)?;
            reply(&mut state, decision.decision_id, decision.action)?;
        }
        owner.map_or_else(|| Ok(self.status()), |owner| self.status_owned(owner))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for BreakpointManager {
    fn drop(&mut self) {
        // An enabled worker holds one state reference. The last manager owner
        // therefore sees either one (idle) or two (enabled) strong references.
        if Arc::strong_count(&self.state) <= 2 {
            let mut state = self.lock();
            if let Some(worker) = state.worker.take() {
                worker.abort();
            }
            detach(&mut state);
        }
    }
}

fn queue_status_for_follow(
    state: &State,
    requested_follow: Option<ControlExchangeId>,
    connector_controller: Option<ControllerKind>,
) -> BreakpointQueueStatus {
    let desktop_attached = connector_controller == Some(ControllerKind::LiveRules)
        && state.enabled
        && state.live.is_some();
    let response_follows = state
        .live
        .as_ref()
        .map_or_else(Vec::new, LiveBreakpointRules::response_follows);
    BreakpointQueueStatus {
        controller_id: state.controller_id.clone().filter(|_| desktop_attached),
        enabled: desktop_attached,
        external_controller_active: connector_controller == Some(ControllerKind::Direct),
        accepting: desktop_attached
            && state
                .live
                .as_ref()
                .is_some_and(LiveBreakpointRules::accepting),
        body_limit: DESKTOP_BODY_LIMIT,
        paused: state
            .pending
            .values()
            .filter(|decision| desktop_attached && decision.is_pending())
            .map(summary)
            .collect(),
        outcomes: state.outcomes.iter().cloned().collect(),
        skips: state.skips.iter().cloned().collect(),
        spent_rule_ids: state
            .live
            .as_ref()
            .map_or_else(Vec::new, LiveBreakpointRules::spent),
        armed_rule_revisions: state
            .live
            .as_ref()
            .map_or_else(BTreeMap::new, LiveBreakpointRules::one_shot_revisions),
        resolved_rule_revisions: state
            .rearmed_rules
            .iter()
            .filter(|(_, rule)| rule.resolved)
            .map(|(id, rule)| (id.clone(), rule.revision))
            .collect(),
        ended_response_follows: response_follows
            .iter()
            .filter(|(_, status)| *status == ResponseFollowStatus::Ended)
            .map(|(id, _)| format!("{:032x}", id.0))
            .collect(),
        skipped_response_follows: response_follows
            .iter()
            .filter(|(_, status)| *status == ResponseFollowStatus::QueueFull)
            .map(|(id, _)| format!("{:032x}", id.0))
            .collect(),
        response_follow_available: requested_follow
            .map(|target| response_follows.iter().any(|(id, _)| *id == target)),
        submitted_request_redacted_header_names: None,
    }
}

fn summary(pending: &PendingDecision) -> PausedSummary {
    let request = pending.request();
    let context = &request.context;
    PausedSummary {
        decision_id: request.decision_id.0,
        exchange_id: format!("{:032x}", request.exchange_id.0),
        phase: phase_input(request.phase),
        method: context.method.clone(),
        scheme: context.scheme.clone(),
        host: context.host.clone(),
        authority: context.authority.clone(),
        port: context.port,
        path_and_query: context.path_and_query.clone(),
        status: request
            .response_head
            .as_ref()
            .map(|head| head.status)
            .or(context.status),
        caller: context.caller.clone(),
        caller_instance: context.caller_instance.clone(),
        expires_at_unix_ms: pending.expires_at_unix_ms(),
        matched_rules: context.matched_rules.clone(),
    }
}

fn correlated<'a>(
    state: &'a State,
    correlation: &BreakpointCorrelation,
) -> Result<&'a PendingDecision, AppError> {
    if !state.enabled
        || state.live.is_none()
        || state.controller_id.as_deref() != Some(&correlation.controller_id)
    {
        return Err(owner_conflict());
    }
    let exchange = parse_exchange_id(&correlation.exchange_id)?;
    let pending = state
        .pending
        .get(&correlation.decision_id)
        .filter(|pending| pending.is_pending())
        .ok_or_else(stale_decision)?;
    if pending.request().exchange_id.0 != exchange
        || phase_input(pending.request().phase) != correlation.phase
    {
        return Err(invalid_input(
            "The pause no longer matches the selected exchange and phase",
        ));
    }
    Ok(pending)
}

fn outcome(
    controller_id: Option<&str>,
    pending: &PendingDecision,
    kind: BreakpointOutcomeKind,
) -> BreakpointOutcome {
    let request = pending.request();
    BreakpointOutcome {
        controller_id: controller_id.map(str::to_owned),
        decision_id: request.decision_id.0,
        exchange_id: format!("{:032x}", request.exchange_id.0),
        phase: phase_input(request.phase),
        kind,
    }
}

fn remember<T>(history: &mut VecDeque<T>, value: T) {
    if history.len() == RECENT_BREAKPOINT_EVENTS {
        history.pop_front();
    }
    history.push_back(value);
}

fn resolve_rearmed_matches(rearmed: &mut BTreeMap<String, RearmedRule>, pending: &PendingDecision) {
    for reason in &pending.request().context.matched_rules {
        if let Some(rule) = rearmed
            .get_mut(&reason.id)
            .filter(|rule| rule.revision == reason.revision)
        {
            rule.resolved = true;
        }
    }
}

fn refresh(state: &mut State) {
    if state.worker.as_ref().is_some_and(JoinHandle::is_finished) {
        state.worker.take();
        detach(state);
        return;
    }
    state.pending.retain(|_, pending| {
        let kind = match pending.end() {
            Some(DecisionEnd::TimedOut) => BreakpointOutcomeKind::TimedOut,
            Some(DecisionEnd::Cancelled) => BreakpointOutcomeKind::ClientDisconnected,
            Some(DecisionEnd::Detached | DecisionEnd::Answered) => {
                BreakpointOutcomeKind::ControllerDetached
            }
            None => return true,
        };
        if state.live.is_some() {
            resolve_rearmed_matches(&mut state.rearmed_rules, pending);
            remember(
                &mut state.outcomes,
                outcome(state.controller_id.as_deref(), pending, kind),
            );
        }
        false
    });
}

fn detach(state: &mut State) {
    state.rearmed_rules.clear();
    let live = state.live.take();
    if let Some(live) = &live {
        live.stop();
    }
    for pending in std::mem::take(&mut state.pending).into_values() {
        let kind = match pending.end() {
            Some(DecisionEnd::TimedOut) => BreakpointOutcomeKind::TimedOut,
            Some(DecisionEnd::Cancelled) => BreakpointOutcomeKind::ClientDisconnected,
            _ => BreakpointOutcomeKind::ControllerDetached,
        };
        if live.is_some() {
            remember(
                &mut state.outcomes,
                outcome(state.controller_id.as_deref(), &pending, kind),
            );
        }
    }
    state.enabled = false;
    state.controller_id = None;
}

fn reply(state: &mut State, id: u64, action: DecisionAction) -> Result<(), AppError> {
    let pending = state.pending.get(&id).ok_or_else(stale_decision)?;
    let kind = match &action {
        DecisionAction::Continue | DecisionAction::ContinueAndPauseResponse => {
            BreakpointOutcomeKind::Continued
        }
        DecisionAction::Abort { .. } => BreakpointOutcomeKind::Aborted,
        DecisionAction::RespondLocally { .. } => BreakpointOutcomeKind::RespondedLocally,
        _ => BreakpointOutcomeKind::Edited,
    };
    let result = outcome(state.controller_id.as_deref(), pending, kind);
    pending
        .reply(DecisionCommand {
            decision_id: pending.request().decision_id,
            exchange_id: pending.request().exchange_id,
            action,
        })
        .map_err(|error| AppError::new(ErrorCategory::Conflict, error.to_string(), false))?;
    resolve_rearmed_matches(&mut state.rearmed_rules, pending);
    state.pending.remove(&id);
    if state.live.is_some() {
        remember(&mut state.outcomes, result);
    }
    Ok(())
}

fn body_hex(body: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(body.len().saturating_mul(3));
    for (index, byte) in body.iter().enumerate() {
        if index != 0 {
            output.push(' ');
        }
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 15)]));
    }
    output
}

fn status(state: &State) -> BreakpointStatus {
    BreakpointStatus {
        controller_id: state.enabled.then(|| state.controller_id.clone()).flatten(),
        enabled: state.enabled,
        paused: state
            .pending
            .values()
            .filter(|decision| decision.is_pending())
            .map(paused)
            .collect(),
    }
}

fn owner_conflict() -> AppError {
    AppError::new(
        ErrorCategory::Conflict,
        "This breakpoint controller was replaced or detached",
        false,
    )
}

fn attachment_conflict() -> AppError {
    AppError::new(
        ErrorCategory::Conflict,
        "Another interactive controller owns breakpoints. Disconnect it before arming desktop rules.",
        false,
    )
}

fn stale_decision() -> AppError {
    AppError::new(
        ErrorCategory::Conflict,
        "The breakpoint decision is stale or already answered",
        false,
    )
}

fn invalid_input(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCategory::InvalidInput, message, false)
}

fn paused(pending: &PendingDecision) -> PausedExchange {
    let request = pending.request();
    PausedExchange {
        decision_id: request.decision_id.0,
        exchange_id: format!("{:032x}", request.exchange_id.0),
        phase: phase_input(request.phase),
        request_head: request.request_head.clone(),
        response_head: request.response_head.clone(),
        body_hex: request.body.as_deref().map(body_hex),
        hook_id: transmog_session::INTERACTIVE_CONTROL_HOOK_ID,
        expires_at_unix_ms: pending.expires_at_unix_ms(),
    }
}

fn validate_settings(settings: &BreakpointSettings) -> Result<(), AppError> {
    if settings.phases.is_empty()
        || settings.phases.iter().any(|phase| {
            matches!(
                phase,
                BreakpointPhaseInput::RequestMessage | BreakpointPhaseInput::ResponseMessage
            )
        })
        || settings.hosts.len() > 64
        || settings.hosts.iter().any(|host| {
            host.is_empty() || host.len() > 253 || host.chars().any(char::is_whitespace)
        })
        || settings.body_limit == 0
        || settings.body_limit > MAX_BODY_EDIT_BYTES
        || settings.max_pending == 0
        || settings.max_pending > MAX_PENDING_DECISIONS
        || !(100..=300_000).contains(&settings.timeout_ms)
    {
        Err(AppError::new(
            ErrorCategory::InvalidInput,
            "breakpoint limits or phase selection are invalid",
            false,
        ))
    } else {
        Ok(())
    }
}

fn parse_exchange_id(value: &str) -> Result<u128, AppError> {
    if value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "breakpoint exchange identifier is invalid",
            false,
        ));
    }
    u128::from_str_radix(value, 16).map_err(|_| {
        AppError::new(
            ErrorCategory::InvalidInput,
            "breakpoint exchange identifier is invalid",
            false,
        )
    })
}

fn validate_action(phase: BreakpointPhase, action: &DecisionAction) -> Result<(), AppError> {
    let valid = matches!(
        action,
        DecisionAction::Continue | DecisionAction::Abort { .. }
    ) || matches!(
        (phase, action),
        (
            BreakpointPhase::RequestHead,
            DecisionAction::ReplaceRequestHead { .. }
        ) | (
            BreakpointPhase::ResponseHead,
            DecisionAction::ReplaceResponseHead { .. }
        ) | (
            BreakpointPhase::RequestBody | BreakpointPhase::ResponseBody,
            DecisionAction::ReplaceBody { .. }
        )
    );
    if valid {
        Ok(())
    } else {
        Err(AppError::new(
            ErrorCategory::InvalidInput,
            "breakpoint action is not valid for this phase",
            false,
        ))
    }
}

const fn phase_input(value: BreakpointPhase) -> BreakpointPhaseInput {
    match value {
        BreakpointPhase::RequestHead => BreakpointPhaseInput::RequestHead,
        BreakpointPhase::RequestBody => BreakpointPhaseInput::RequestBody,
        BreakpointPhase::RequestMessage => BreakpointPhaseInput::RequestMessage,
        BreakpointPhase::ResponseHead => BreakpointPhaseInput::ResponseHead,
        BreakpointPhase::ResponseBody => BreakpointPhaseInput::ResponseBody,
        BreakpointPhase::ResponseMessage => BreakpointPhaseInput::ResponseMessage,
    }
}

const fn control_phase(value: BreakpointPhaseInput) -> ControlPhase {
    match value {
        BreakpointPhaseInput::RequestHead => ControlPhase::RequestHead,
        BreakpointPhaseInput::RequestBody | BreakpointPhaseInput::RequestMessage => {
            ControlPhase::RequestBody
        }
        BreakpointPhaseInput::ResponseHead => ControlPhase::ResponseHead,
        BreakpointPhaseInput::ResponseBody | BreakpointPhaseInput::ResponseMessage => {
            ControlPhase::ResponseBody
        }
    }
}

const fn capability(value: BreakpointPhaseInput) -> Capability {
    match value {
        BreakpointPhaseInput::RequestHead => Capability::RequestHead,
        BreakpointPhaseInput::RequestBody | BreakpointPhaseInput::RequestMessage => {
            Capability::RequestBody
        }
        BreakpointPhaseInput::ResponseHead => Capability::ResponseHead,
        BreakpointPhaseInput::ResponseBody | BreakpointPhaseInput::ResponseMessage => {
            Capability::ResponseBody
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn phase_action_validation_rejects_cross_phase_edits() {
        assert!(validate_action(BreakpointPhase::RequestHead, &DecisionAction::Continue).is_ok());
        assert!(
            validate_action(
                BreakpointPhase::RequestHead,
                &DecisionAction::ReplaceBody { body: vec![] }
            )
            .is_err()
        );
        assert!(
            validate_action(
                BreakpointPhase::ResponseBody,
                &DecisionAction::ReplaceBody { body: vec![1] }
            )
            .is_ok()
        );
    }

    #[test]
    fn breakpoint_settings_are_strictly_bounded() {
        let mut settings = BreakpointSettings::default();
        assert!(validate_settings(&settings).is_ok());
        settings.max_pending = MAX_PENDING_DECISIONS + 1;
        assert!(validate_settings(&settings).is_err());
    }

    #[test]
    fn enabling_without_a_runtime_returns_an_error_and_can_be_retried() {
        let application = crate::Application::new(crate::AppConfig::default()).unwrap();
        assert_eq!(application.status().lifecycle, crate::AppLifecycle::Stopped);
        let error = application
            .enable_breakpoints(&BreakpointSettings::default())
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::Unavailable);
        assert!(!application.paused_exchanges().enabled);
        assert_eq!(
            application.paused_exchanges().paused,
            [] as [crate::PausedExchange; 0]
        );
        assert!(application.breakpoints.lock().worker.is_none());

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert!(
                application
                    .enable_breakpoints(&BreakpointSettings::default())
                    .unwrap()
                    .enabled
            );
            application.shutdown().await.unwrap();
            assert!(!application.paused_exchanges().enabled);
        });
    }

    #[tokio::test]
    async fn desktop_queue_and_rule_saves_report_a_connector_lease_before_manager_attachment() {
        let app = crate::Application::new(crate::AppConfig::default()).unwrap();
        let policy = ControlPolicy::default();
        let mut peer = Handshake::v0(
            app.breakpoints.build_id.to_string(),
            policy.body_limit.get(),
        );
        peer.capabilities = BTreeSet::from([
            Capability::HookEffects,
            Capability::RequestHead,
            Capability::ResponseHead,
        ]);
        let owner = app
            .session_service()
            .connect_controller(&peer, TransportConfig::default(), policy)
            .unwrap();
        assert!(app.breakpoint_queue_status().external_controller_active);
        let rule = serde_json::from_value(serde_json::json!({
            "id":"all","name":"All traffic","enabled":true,"mode":"every",
            "direction":"request","capture":"head","filter":{"mode":"all"}
        }))
        .unwrap();
        let (saved, admission) = app.save_breakpoint_rules(0, vec![rule], 120_000).unwrap();
        assert_eq!(saved.revision, 1);
        assert!(admission.external_controller_active);
        assert!(!admission.accepting);
        drop(owner);
        assert!(!app.breakpoint_queue_status().external_controller_active);
        assert!(app.set_saved_breakpoint_pausing(true).unwrap().1.accepting);
    }

    #[tokio::test]
    async fn invalid_edits_keep_pending_decisions_and_cancelled_requests_leave_the_queue() {
        let application = crate::Application::new(crate::AppConfig::default()).unwrap();
        let handshake = Handshake::v0("queue-test", 4);
        let (producer, mut controller) =
            transmog_control_transport::connect(&handshake, &handshake, TransportConfig::default())
                .unwrap();
        let cancellation = transmog_control_transport::RequestCancellation::new();
        let trigger = cancellation.clone();
        let waiting = tokio::spawn(async move {
            producer
                .request(
                    transmog_control_model::BreakpointInput {
                        exchange_id: transmog_control_model::ControlExchangeId(3),
                        phase: BreakpointPhase::RequestHead,
                        request_head: None,
                        response_head: None,
                        body: None,
                    },
                    &cancellation,
                )
                .await
        });
        let pending = controller.recv_decision().await.unwrap();
        let id = pending.request().decision_id.0;
        application.breakpoints.lock().pending.insert(id, pending);
        let paused = application.breakpoints.status().paused;
        assert_eq!(paused.len(), 1);
        assert!(
            paused[0].expires_at_unix_ms
                > u64::try_from(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_millis()
                )
                .unwrap()
        );
        assert!(
            application
                .breakpoints
                .decide(BreakpointDecision {
                    decision_id: id,
                    exchange_id: format!("{:032x}", 3),
                    action: DecisionAction::ReplaceBody { body: vec![] }
                })
                .is_err()
        );
        assert_eq!(application.breakpoints.status().paused.len(), 1);
        trigger.cancel();
        assert_eq!(
            waiting.await.unwrap(),
            Err(transmog_control_transport::TransportError::Cancelled)
        );
        assert_eq!(
            application.breakpoints.status().paused,
            [] as [crate::PausedExchange; 0]
        );
        application.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn response_head_summary_uses_the_editable_status_after_a_wire_status_changes() {
        let handshake = Handshake::v0("queue-test", 4);
        let (producer, mut controller) =
            transmog_control_transport::connect(&handshake, &handshake, TransportConfig::default())
                .unwrap();
        let cancellation = transmog_control_transport::RequestCancellation::new();
        let (action, ()) = tokio::join!(
            producer.request_with_context(
                transmog_control_model::BreakpointInput {
                    exchange_id: ControlExchangeId(3),
                    phase: BreakpointPhase::ResponseHead,
                    request_head: None,
                    response_head: Some(transmog_control_model::ResponseHead {
                        status: 304,
                        headers: Vec::new(),
                    }),
                    body: None,
                },
                transmog_control_model::BreakpointContext {
                    status: Some(200),
                    body_unavailable_reason: Some(BreakpointSkipKind::StreamingBody),
                    ..Default::default()
                },
                Duration::from_secs(2),
                None,
                &cancellation,
            ),
            async {
                let pending = controller.recv_decision().await.unwrap();
                let request = pending.request();
                assert_eq!(request.context.status, Some(200));
                let row = summary(&pending);
                assert_eq!(row.phase, BreakpointPhaseInput::ResponseHead);
                assert_eq!(row.status, Some(304));
                pending
                    .reply(DecisionCommand {
                        exchange_id: request.exchange_id,
                        decision_id: request.decision_id,
                        action: DecisionAction::Continue,
                    })
                    .unwrap();
            },
        );
        assert_eq!(action.unwrap(), DecisionAction::Continue);
    }

    #[tokio::test]
    async fn controller_attachment_is_exclusive_and_reenable_is_clean() {
        let application = crate::Application::new(crate::AppConfig::default()).unwrap();
        assert!(
            application
                .enable_breakpoints(&BreakpointSettings::default())
                .unwrap()
                .enabled
        );
        assert!(
            application
                .enable_breakpoints(&BreakpointSettings::default())
                .is_err()
        );
        assert!(!application.disable_breakpoints().await.enabled);
        assert!(
            application
                .enable_breakpoints(&BreakpointSettings::default())
                .unwrap()
                .enabled
        );
        application.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn replacing_controller_invalidates_former_agents_read_decide_and_cleanup() {
        let application = crate::Application::new(crate::AppConfig::default()).unwrap();
        let first = application
            .enable_breakpoints(&BreakpointSettings::default())
            .unwrap()
            .controller_id
            .unwrap();
        application.disable_breakpoints().await;
        let second = application
            .enable_breakpoints(&BreakpointSettings::default())
            .unwrap()
            .controller_id
            .unwrap();
        assert_ne!(first, second);
        assert!(application.paused_exchanges_for(&first).is_err());
        assert!(
            application
                .decide_breakpoint_for(
                    &first,
                    BreakpointDecision {
                        decision_id: 1,
                        exchange_id: format!("{:032x}", 1),
                        action: DecisionAction::Continue
                    }
                )
                .is_err()
        );
        application.disable_breakpoints_for(&first).await;
        assert_eq!(
            application
                .paused_exchanges_for(&second)
                .unwrap()
                .controller_id
                .as_deref(),
            Some(second.as_str())
        );
        application.shutdown().await.unwrap();
    }
}
