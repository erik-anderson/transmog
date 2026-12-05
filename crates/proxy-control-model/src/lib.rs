#![deny(missing_docs)]

//! Owned DTOs for the experimental, same-build Transmog control protocol.
//!
//! These types deliberately do not serialize core structs. Version zero is
//! breakable until a human maintainer explicitly decides to stabilize it.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Experimental protocol revision supported by this build.
pub const EXPERIMENTAL_CONTROL_REVISION: u32 = 0;

/// Stable exchange identifier in control messages.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct ControlExchangeId(pub u128);

/// Monotonic decision identifier local to one control connection.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct DecisionId(pub u64);

/// Features understood by one control peer.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Capability {
    /// Request-head pause and modification.
    RequestHead,
    /// Request-body replacement within negotiated bounds.
    RequestBody,
    /// Response-head pause and modification.
    ResponseHead,
    /// Response-body replacement within negotiated bounds.
    ResponseBody,
    /// Attributed hook-effect events.
    HookEffects,
    /// Full body observation events.
    FullBodyObservation,
}

/// First message exchanged by same-build peers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Handshake {
    /// Experimental protocol revision.
    pub revision: u32,
    /// Opaque build identity; v0 peers require an exact match.
    pub build_id: String,
    /// Supported optional features.
    pub capabilities: BTreeSet<Capability>,
    /// Largest body edit accepted in one command.
    pub max_body_edit_bytes: usize,
}

impl Handshake {
    /// Creates a same-build v0 handshake.
    pub fn v0(build_id: impl Into<String>, max_body_edit_bytes: usize) -> Self {
        Self {
            revision: EXPERIMENTAL_CONTROL_REVISION,
            build_id: build_id.into(),
            capabilities: BTreeSet::new(),
            max_body_edit_bytes,
        }
    }

    /// Validates fields before transport negotiation.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an empty build identity or zero body limit.
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.build_id.trim().is_empty() {
            return Err(ModelError::EmptyBuildId);
        }
        if self.max_body_edit_bytes == 0 {
            return Err(ModelError::ZeroBodyEditLimit);
        }
        Ok(())
    }
}

/// Protocol-neutral request/response boundary.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Boundary {
    /// Request received from the client.
    ClientRequest,
    /// Request committed toward the upstream.
    UpstreamRequest,
    /// Response received from the upstream.
    UpstreamResponse,
    /// Response committed toward the client.
    ClientResponse,
}

/// Breakpoint phase at which a controller decision is requested.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointPhase {
    /// Request head before routing.
    RequestHead,
    /// Complete bounded request body.
    RequestBody,
    /// Complete request with a still-uncommitted head.
    RequestMessage,
    /// Response head before downstream commitment.
    ResponseHead,
    /// Complete bounded response body.
    ResponseBody,
    /// Complete response with a still-uncommitted head.
    ResponseMessage,
}

/// One immutable revision that caused a pause.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointReason {
    /// Saved rule identity.
    pub id: String,
    /// Rule label at request admission.
    pub name: String,
    /// Live rule revision at request admission.
    pub revision: u64,
}

/// Small exchange context retained independently of the editable payload.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointContext {
    /// Original request method.
    pub method: String,
    /// Request method after previous authorized edits, when known.
    #[serde(default)]
    pub effective_method: Option<String>,
    /// Request method that governs body semantics for this response pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body_method: Option<String>,
    /// The downstream transport can isolate an intentionally body-bearing test response.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_test_response_body: bool,
    /// The breakpoint opened a complete editor at the response headers because no body arrived.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub empty_response_at_headers: bool,
    /// Read-only head observed at the upstream boundary for a response pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_request: Option<RequestHead>,
    /// Original value lengths by position for the sent request's redacted fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent_request_redactions: Vec<(usize, Option<usize>)>,
    /// Whether the pause's read-only draft evidence must mask credential headers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redact_draft_headers: bool,
    /// Original destination scheme.
    pub scheme: String,
    /// Original destination host.
    pub host: String,
    /// Original target authority, including any retained explicit default port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
    /// Original destination port.
    pub port: u16,
    /// Original path and optional query.
    pub path_and_query: String,
    /// Response status, when available.
    pub status: Option<u16>,
    /// Best-effort display label for the local caller.
    pub caller: Option<String>,
    /// Local caller's PID qualified by its observed process birth identity.
    #[serde(default)]
    pub caller_instance: Option<String>,
    /// Rules that caused this pause at their original revisions.
    pub matched_rules: Vec<BreakpointReason>,
    /// Effective message media type, when readable.
    pub content_type: Option<String>,
    /// Original content codings, in header order.
    pub body_encodings: Vec<String>,
    /// Original wire-body byte size, when known.
    pub wire_body_size: Option<u64>,
    /// Why a requested complete-message pause fell back to headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_unavailable_reason: Option<BreakpointSkipKind>,
}

/// Why a complete-message breakpoint could not pause.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointSkipKind {
    /// Message exceeded the complete editing buffer.
    BodyTooLarge,
    /// Stream is not safe to retain for complete editing.
    StreamingBody,
    /// Content coding or complete evidence was unsupported.
    UnsupportedBody,
    /// A body rule could not evaluate the available bytes, leaving a headers-only pause.
    UnreadableBodyEvidence,
    /// The controller already has its maximum number of paused decisions.
    QueueFull,
}

/// One duplicate-preserving header field owned by the control model.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderField {
    /// Lowercase or original header name as supplied by the producer.
    pub name: String,
    /// Opaque header value bytes.
    pub value: Vec<u8>,
}

/// Editable request head detached from core types.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequestHead {
    /// HTTP method token.
    pub method: String,
    /// Normalized scheme.
    pub scheme: String,
    /// Normalized authority.
    pub authority: String,
    /// Path and optional query.
    pub path_and_query: String,
    /// Ordered, duplicate-preserving fields.
    pub headers: Vec<HeaderField>,
}

/// Editable response head detached from core types.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseHead {
    /// Numeric HTTP status.
    pub status: u16,
    /// Ordered, duplicate-preserving fields.
    pub headers: Vec<HeaderField>,
}

/// Controller-facing event payload.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum EventKind {
    /// Exchange lifecycle began.
    ExchangeStarted,
    /// A head crossed a logical boundary.
    HeadObserved {
        /// Boundary where the head was observed.
        boundary: Boundary,
    },
    /// A body segment crossed a logical boundary.
    BodyObserved {
        /// Boundary where bytes were observed.
        boundary: Boundary,
        /// Segment byte count; bytes travel through a separately bounded path.
        byte_count: usize,
    },
    /// A hook produced an attributed traffic effect.
    HookEffect {
        /// Stable hook identity.
        hook_id: String,
        /// Redacted action category.
        action: String,
    },
    /// Exchange completed successfully.
    Completed,
    /// Exchange failed.
    Failed {
        /// Stable, redacted failure category.
        category: String,
    },
    /// A breakpoint could not obtain its required complete editable input.
    BreakpointSkipped {
        /// Requested pause stage.
        phase: BreakpointPhase,
        /// Safe classification of the skipped pause.
        reason: BreakpointSkipKind,
        /// Candidate rule revisions.
        matched_rules: Vec<BreakpointReason>,
    },
}

/// Sequenced event delivered independently of breakpoint decisions.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlEvent {
    /// Monotonic connection-local event sequence.
    pub sequence: u64,
    /// Associated exchange.
    pub exchange_id: ControlExchangeId,
    /// Typed event payload.
    pub kind: EventKind,
}

/// Uncorrelated input used to request a bounded breakpoint decision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BreakpointInput {
    /// Exchange to pause.
    pub exchange_id: ControlExchangeId,
    /// Hook phase being paused.
    pub phase: BreakpointPhase,
    /// Optional editable request head.
    pub request_head: Option<RequestHead>,
    /// Optional editable response head.
    pub response_head: Option<ResponseHead>,
    /// Optional bounded complete body.
    pub body: Option<Vec<u8>>,
}

/// One bounded breakpoint request.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BreakpointRequest {
    /// Correlation identity assigned by the transport.
    pub decision_id: DecisionId,
    /// Exchange waiting on the decision.
    pub exchange_id: ControlExchangeId,
    /// Hook phase being paused.
    pub phase: BreakpointPhase,
    /// Exchange information available before capture completion.
    #[serde(default)]
    pub context: BreakpointContext,
    /// Optional editable request head.
    pub request_head: Option<RequestHead>,
    /// Optional editable response head.
    pub response_head: Option<ResponseHead>,
    /// Optional bounded complete body.
    pub body: Option<Vec<u8>>,
}

/// Decision returned by the controller.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum DecisionAction {
    /// Continue without changing traffic.
    Continue,
    /// Continue the request and stop for this exchange's response head.
    ContinueAndPauseResponse,
    /// Replace the request head.
    ReplaceRequestHead {
        /// Complete replacement head.
        head: RequestHead,
    },
    /// Replace the request head and stop for this exchange's response head.
    ReplaceRequestHeadAndPauseResponse {
        /// Complete replacement head.
        head: RequestHead,
    },
    /// Replace the response head.
    ReplaceResponseHead {
        /// Complete replacement head.
        head: ResponseHead,
    },
    /// Replace the complete body within the negotiated bound.
    ReplaceBody {
        /// Complete replacement body.
        body: Vec<u8>,
    },
    /// Apply a complete-message request decision before forwarding.
    ReplaceRequestMessage {
        /// Replacement head, if edited.
        head: Option<RequestHead>,
        /// Replacement decoded body, if edited.
        body: Option<Vec<u8>>,
    },
    /// Apply a complete-message request decision and stop for its response.
    ReplaceRequestMessageAndPauseResponse {
        /// Replacement head, if edited.
        head: Option<RequestHead>,
        /// Replacement decoded body, if edited.
        body: Option<Vec<u8>>,
    },
    /// Apply a complete-message response decision before forwarding.
    ReplaceResponseMessage {
        /// Replacement head, if edited.
        head: Option<ResponseHead>,
        /// Replacement decoded body, if edited.
        body: Option<Vec<u8>>,
    },
    /// Send authored bytes for a normally bodyless response on a supported test connection.
    SendTestResponse {
        /// The response head to send.
        head: ResponseHead,
        /// Authored decoded body bytes.
        body: Vec<u8>,
    },
    /// Send a local response before contacting the upstream.
    RespondLocally {
        /// Bounded final response head.
        head: ResponseHead,
        /// Authored response body.
        body: Vec<u8>,
    },
    /// Abort the exchange with an operator-safe reason.
    Abort {
        /// Operator-safe reason.
        reason: String,
    },
}

/// Correlated controller reply.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionCommand {
    /// Decision being answered.
    pub decision_id: DecisionId,
    /// Exchange being answered.
    pub exchange_id: ControlExchangeId,
    /// Selected action.
    pub action: DecisionAction,
}

impl DecisionCommand {
    /// Validates negotiated finite limits.
    ///
    /// # Errors
    ///
    /// Returns a typed error for a reserved ID or oversized body edit.
    pub fn validate(&self, max_body_edit_bytes: usize) -> Result<(), ModelError> {
        if self.decision_id.0 == 0 {
            return Err(ModelError::ZeroDecisionId);
        }
        if let Some(body) = self.action.body_edit()
            && body.len() > max_body_edit_bytes
        {
            return Err(ModelError::BodyEditTooLarge {
                actual: body.len(),
                limit: max_body_edit_bytes,
            });
        }
        Ok(())
    }
}

impl DecisionAction {
    /// Replacement body carried by this action, when supplied.
    pub fn body_edit(&self) -> Option<&[u8]> {
        match self {
            Self::ReplaceBody { body }
            | Self::RespondLocally { body, .. }
            | Self::SendTestResponse { body, .. } => Some(body),
            Self::ReplaceRequestMessage { body, .. }
            | Self::ReplaceRequestMessageAndPauseResponse { body, .. }
            | Self::ReplaceResponseMessage { body, .. } => body.as_deref(),
            _ => None,
        }
    }
}

/// Invalid control-model value.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ModelError {
    /// Build identity was blank.
    #[error("control build identity must not be empty")]
    EmptyBuildId,
    /// Body-edit limit was zero.
    #[error("control body-edit limit must be nonzero")]
    ZeroBodyEditLimit,
    /// Decision ID zero is reserved.
    #[error("control decision id must be nonzero")]
    ZeroDecisionId,
    /// Body replacement exceeded the negotiated bound.
    #[error("body edit contains {actual} bytes, exceeding limit {limit}")]
    BodyEditTooLarge {
        /// Actual replacement size.
        actual: usize,
        /// Negotiated size limit.
        limit: usize,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_and_body_edit_validation_are_strict() {
        assert_eq!(
            Handshake::v0(" ", 1).validate(),
            Err(ModelError::EmptyBuildId)
        );
        assert_eq!(
            Handshake::v0("build", 0).validate(),
            Err(ModelError::ZeroBodyEditLimit)
        );
        let command = DecisionCommand {
            decision_id: DecisionId(1),
            exchange_id: ControlExchangeId(2),
            action: DecisionAction::ReplaceBody { body: vec![0; 3] },
        };
        assert_eq!(
            command.validate(2),
            Err(ModelError::BodyEditTooLarge {
                actual: 3,
                limit: 2
            })
        );
    }

    #[test]
    fn serialized_model_rejects_unknown_fields() {
        let json = r#"{"revision":0,"build_id":"build","capabilities":[],"max_body_edit_bytes":4,"extra":true}"#;
        assert!(serde_json::from_str::<Handshake>(json).is_err());
    }
}
