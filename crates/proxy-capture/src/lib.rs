#![deny(missing_docs)]

//! Append-oriented, checksummed native capture storage.
//!
//! The durable schema is independent from live control messages. A valid
//! prefix remains readable after a crash-truncated final record.

pub mod artifact;
pub mod compression;
mod connections;
mod container;
mod header_encoding;
mod stream_ids;
pub mod support;
pub use connections::connection_context_index_bytes;
pub use container::{
    CaptureReader, CaptureWriter, IndexedFrameReader, read_indexed_frame_with_codec,
};
pub use header_encoding::SavedHeaderFields;
mod circular;
pub use circular::CircularCapture;
mod encoding;
pub use encoding::{CaptureEncoding, CapturePassword, FrameCodec, is_portable_archive};

use std::{
    collections::{BTreeSet, HashMap},
    io::{self, Read, Seek, SeekFrom, Write},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use transmog_core::{
    ClientIdentity, HeaderBlock,
    intercept::{BodyEditReport, BodyPlanKind, HookEffect, HookEffectAction, HookPhase},
    observe::{ExchangeBoundary, ObserverEvent, ObserverEventKind},
};

const MAGIC: [u8; 9] = encoding::MAGIC;
const FRAME_HEADER_BYTES: usize = 8;

/// Default retained request-body limit (25 decimal MB); file budgets still apply.
pub const DEFAULT_REQUEST_BODY_CAPTURE_BYTES: u64 = 25_000_000;

/// Durable record schema revision, independent of the container header version.
/// Remains one while experimental layouts have no compatibility requirement.
pub const CAPTURE_FORMAT_REVISION: u32 = 1;

/// Maximum coding layers representable in a saved body record.
pub const MAX_SAVED_BODY_CONTENT_CODINGS: usize = 16;

/// Display explanation used when import has missing HTTP evidence and no recorded failure.
pub const IMPORTED_INCOMPLETE_MESSAGE: &str = "Imported session is incomplete";

/// Optional native evidence for framing known before a complete-message stop.
pub const MESSAGE_ADMISSION_KIND: &str = "message-admission";

/// Optional native evidence for a breakpoint-generated reply before response hooks.
pub const BREAKPOINT_LOCAL_RESPONSE_KIND: &str = "breakpoint-local-response";

/// Optional native evidence for missing breakpoint preview boundaries and fields.
pub const BREAKPOINT_PREVIEW_EVIDENCE_KIND: &str = "breakpoint-preview-evidence";

/// Optional evidence about hook changes that make an archived message ambiguous.
pub const BREAKPOINT_PREVIEW_EFFECTS_KIND: &str = "breakpoint-preview-effects";

/// Stable hook identity used by the interactive controller.
pub const INTERACTIVE_CONTROL_HOOK_ID: &str = "transmog.session.interactive-control";

/// Hook changes relevant to previewing the message that preceded their effects.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)] // Each flag describes independent boundary evidence.
pub struct BreakpointPreviewEffects {
    /// Other request-head hooks changed complete-message admission.
    pub request_message_changed: bool,
    /// Other response-head hooks changed complete-message admission.
    pub response_message_changed: bool,
    /// The retained client request body can differ from the body at the breakpoint.
    #[serde(default)]
    pub request_body_changed: bool,
    /// Interactive control changed the response body retained at the client boundary.
    pub breakpoint_response_body_changed: bool,
}

impl BreakpointPreviewEffects {
    /// Extracts preview evidence without storing additional header or body values.
    pub fn from_effect(effect: &HookEffect) -> Self {
        if effect.interceptor.id.as_str() == INTERACTIVE_CONTROL_HOOK_ID {
            return Self {
                breakpoint_response_body_changed: effect.phase == HookPhase::ResponseBody
                    && effect.changed
                    && matches!(effect.action, HookEffectAction::BodyEdit(_)),
                ..Self::default()
            };
        }
        if !matches!(
            effect.phase,
            HookPhase::RequestHead | HookPhase::ResponseHead
        ) {
            return Self::default();
        }
        let headers_changed = |changes: &transmog_core::intercept::HeaderChanges| {
            changes
                .added
                .iter()
                .chain(&changes.removed)
                .chain(&changes.changed)
                .any(|name| {
                    matches!(
                        name.as_str(),
                        "content-type"
                            | "content-length"
                            | "transfer-encoding"
                            | "content-encoding"
                    ) || (effect.phase == HookPhase::RequestHead && name == "upgrade")
                })
        };
        let admission_changed = match &effect.action {
            HookEffectAction::ReplaceRequestHead(changes)
            | HookEffectAction::Reroute { changes, .. } => {
                changes.method_changed || headers_changed(&changes.headers)
            }
            HookEffectAction::ReplaceResponseHead(changes) => {
                changes.status_changed || headers_changed(&changes.headers)
            }
            HookEffectAction::Respond { .. } | HookEffectAction::Abort(_) => true,
            _ => false,
        };
        Self {
            request_message_changed: admission_changed && effect.phase == HookPhase::RequestHead,
            response_message_changed: admission_changed && effect.phase == HookPhase::ResponseHead,
            ..Self::default()
        }
    }

    /// Retains evidence from each observed effect.
    pub fn merge(&mut self, other: Self) {
        self.request_message_changed |= other.request_message_changed;
        self.response_message_changed |= other.response_message_changed;
        self.request_body_changed |= other.request_body_changed;
        self.breakpoint_response_body_changed |= other.breakpoint_response_body_changed;
    }

    /// Whether the available evidence proves a change at the given head phase.
    pub fn admission_changed(self, phase: HookPhase) -> bool {
        match phase {
            HookPhase::RequestHead => self.request_message_changed,
            HookPhase::ResponseHead => self.response_message_changed,
            _ => false,
        }
    }

    /// Encodes a backward-compatible optional record when an effect changed the evidence.
    pub fn record_kind(self) -> Option<CaptureRecordKind> {
        (!self.is_empty()).then(|| CaptureRecordKind::Unknown {
            kind: BREAKPOINT_PREVIEW_EFFECTS_KIND.into(),
            payload: serde_json::json!({"version": 1, "effects": self}),
        })
    }

    /// Whether none of the preview values were changed.
    pub fn is_empty(self) -> bool {
        !self.request_message_changed
            && !self.response_message_changed
            && !self.request_body_changed
            && !self.breakpoint_response_body_changed
    }

    /// Decodes a supported optional breakpoint effect record.
    pub fn from_payload(payload: &Value) -> Option<Self> {
        if payload["version"].as_u64() != Some(1) {
            return None;
        }
        Self::deserialize(&payload["effects"]).ok()
    }
}

/// Reduces recorded request body hook effects to the evidence needed by rule preview.
#[derive(Default)]
pub struct BreakpointRequestBodyEvidence {
    breakpoint_position: Option<usize>,
    first_possible_change: Option<usize>,
    pending_buffers: BTreeSet<usize>,
}

impl BreakpointRequestBodyEvidence {
    /// Records a hook's position without retaining any payload or header values.
    /// Returns whether the imported record added a position to the buffer set.
    pub fn observe(&mut self, kind: &CaptureRecordKind) -> bool {
        let CaptureRecordKind::HookEffect {
            hook_id,
            phase,
            action,
            chain_position,
            ..
        } = kind
        else {
            return false;
        };
        let position = *chain_position;
        if hook_id == INTERACTIVE_CONTROL_HOOK_ID {
            self.breakpoint_position = Some(position);
            return false;
        }
        if phase != "request-body" {
            return false;
        }
        match action.as_str() {
            "body-plan-buffer" if self.pending_buffers.len() < 64 => {
                return self.pending_buffers.insert(position);
            }
            "body-plan-change" | "body-plan-buffer" | "request-body-edit-changed" => {
                self.first_possible_change = Some(
                    self.first_possible_change
                        .map_or(position, |previous| previous.min(position)),
                );
            }
            "request-body-edit-unchanged" => {
                self.pending_buffers.remove(&position);
            }
            _ => {}
        }
        false
    }

    /// Whether a hook could have changed the request body before interactive control.
    pub fn changed(&self) -> bool {
        self.first_possible_change
            .into_iter()
            .chain(self.pending_buffers.first().copied())
            .any(|position| self.breakpoint_position.is_none_or(|stop| position < stop))
    }
}

/// Returns body-edit details accepted by revision-one readers.
pub fn compatible_body_edit_report(effect: &HookEffect) -> Option<&BodyEditReport> {
    let HookEffectAction::BodyEdit(report) = &effect.action else {
        return None;
    };
    if effect.phase == HookPhase::RequestBody {
        return None;
    }
    if effect.interceptor.id.as_str() == INTERACTIVE_CONTROL_HOOK_ID
        && [report.before_bytes, report.after_bytes]
            .into_iter()
            .flatten()
            .any(|bytes| bytes > 1024 * 1024)
    {
        // Preserve the fact of the edit in the optional breakpoint preview record.
        return None;
    }
    Some(report)
}

/// Whether a durable hook record proves the request ended before interactive control.
pub fn request_ended_before_breakpoints(kind: &CaptureRecordKind) -> bool {
    matches!(
        kind,
        CaptureRecordKind::HookEffect {
            hook_id, phase, action, effect_sequence, changed: true, ..
        } if !hook_id.is_empty()
            && hook_id.len() <= 512
            && hook_id != INTERACTIVE_CONTROL_HOOK_ID
            && phase == "request-head"
            && matches!(action.as_str(), "abort" | "respond")
            && *effect_sequence != 0
    )
}

/// Writer/recovery limits; artifact size and record count default to no maximum.
#[derive(Clone, Copy, Debug)]
pub struct CaptureLimits {
    /// Maximum complete artifact size including framing.
    pub max_file_bytes: u64,
    /// Maximum JSON metadata record or ordinary HTTP body chunk. Independently
    /// indexed stream content uses the format's 32-bit object length instead.
    pub max_record_bytes: usize,
    /// Maximum number of records accepted during recovery.
    pub max_records: usize,
}

impl Default for CaptureLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: u64::MAX,
            max_record_bytes: 8 * 1024 * 1024,
            max_records: usize::MAX,
        }
    }
}

impl CaptureLimits {
    /// Local capture files can use the entire length range of a `TMCap` record.
    #[must_use]
    pub const fn format_maximum() -> Self {
        Self {
            max_file_bytes: u64::MAX,
            max_record_bytes: u32::MAX as usize,
            max_records: usize::MAX,
        }
    }

    pub(crate) const fn uses_format_maximum(self) -> bool {
        self.max_record_bytes == Self::format_maximum().max_record_bytes
    }

    pub(crate) const fn dictionary_bytes(self) -> usize {
        if self.uses_format_maximum() {
            usize::MAX
        } else {
            256 * 1024 * 1024
        }
    }

    /// Validates all limits before I/O begins.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::InvalidLimits`] when any limit cannot contain a
    /// header and one nonempty record.
    pub fn validate(self) -> Result<Self, CaptureError> {
        if self.max_file_bytes <= MAGIC.len() as u64 + FRAME_HEADER_BYTES as u64
            || self.max_record_bytes == 0
            || self.max_record_bytes > u32::MAX as usize
            || self.max_records == 0
        {
            return Err(CaptureError::InvalidLimits);
        }
        Ok(self)
    }
}

/// Capture-specific redaction and retention policy.
#[derive(Clone, Debug)]
pub struct CapturePolicy {
    request_header_names: BTreeSet<String>,
    response_header_names: BTreeSet<String>,
    /// Whether observer body samples are retained.
    pub retain_body_samples: bool,
    /// Only sample the first N observed bytes of each request boundary.
    /// None removes that cap.
    pub request_body_limit: Option<u64>,
}

impl Default for CapturePolicy {
    fn default() -> Self {
        let sensitive = transmog_core::SENSITIVE_HEADER_NAMES
            .iter()
            .copied()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        Self {
            request_header_names: sensitive.clone(),
            response_header_names: sensitive,
            retain_body_samples: false,
            request_body_limit: Some(DEFAULT_REQUEST_BODY_CAPTURE_BYTES),
        }
    }
}

impl CapturePolicy {
    /// Retains sensitive fields for an explicitly configured local capture.
    #[must_use]
    pub fn retain_sensitive_headers(mut self) -> Self {
        self.request_header_names.clear();
        self.response_header_names.clear();
        self
    }
    /// Adds a case-insensitive request header name to redact.
    pub fn redact_request_header(&mut self, name: impl Into<String>) {
        self.request_header_names
            .insert(name.into().to_ascii_lowercase());
    }

    /// Adds a case-insensitive response header name to redact.
    pub fn redact_response_header(&mut self, name: impl Into<String>) {
        self.response_header_names
            .insert(name.into().to_ascii_lowercase());
    }
}

/// Streaming retention accounting shared by native capture consumers.
/// File size and record limits remain enforced by the writer in Unlimited mode.
#[derive(Debug, Default)]
pub struct CaptureBodyRetention {
    request_bytes: HashMap<(u128, bool), u64>,
}
impl CaptureBodyRetention {
    /// Returns records for an observer event, applying the request prefix
    /// before copying any sampled bytes. Do not apply retention a second time.
    pub fn records_from_observer(
        &mut self,
        event: &ObserverEvent,
        policy: &CapturePolicy,
    ) -> impl Iterator<Item = CaptureRecord> + use<> {
        let id = event.exchange_id.0;
        let limit = match &event.kind {
            ObserverEventKind::BodyChunk(chunk) if policy.retain_body_samples => {
                self.allowance(id, chunk.boundary, chunk.byte_count, policy)
            }
            ObserverEventKind::Completed(_) | ObserverEventKind::Failed(_) => {
                self.remove_exchange(id);
                usize::MAX
            }
            _ => usize::MAX,
        };
        records_with_limit(event, policy, limit)
    }

    // The limit is a position in the observed body. An absent or partial
    // sample must not make later bytes eligible beyond that position.
    fn allowance(
        &mut self,
        id: u128,
        boundary: ExchangeBoundary,
        observed: usize,
        policy: &CapturePolicy,
    ) -> usize {
        let Some(limit) = policy.request_body_limit else {
            return usize::MAX;
        };
        let upstream = match boundary {
            ExchangeBoundary::ClientRequest => false,
            ExchangeBoundary::UpstreamRequest => true,
            _ => return usize::MAX,
        };
        let used = self.request_bytes.entry((id, upstream)).or_default();
        let remaining = limit.saturating_sub(*used);
        *used = used.saturating_add(observed as u64);
        usize::try_from(remaining).unwrap_or(usize::MAX)
    }

    /// Releases accounting for exchanges evicted before their terminal event.
    pub fn retain_exchanges(&mut self, mut retained: impl FnMut(u128) -> bool) {
        self.request_bytes.retain(|(id, _), _| retained(*id));
    }

    /// Drops both request boundary counters for a finished or evicted exchange.
    pub fn remove_exchange(&mut self, id: u128) {
        self.request_bytes.remove(&(id, false));
        self.request_bytes.remove(&(id, true));
    }

    /// Clips request samples to the configured prefix without altering observed
    /// byte counts. Terminal records release per-exchange accounting.
    pub fn apply(&mut self, record: &mut CaptureRecord, policy: &CapturePolicy) {
        match &mut record.kind {
            CaptureRecordKind::BodySegment {
                boundary,
                byte_count,
                bytes,
                truncated,
            } => {
                let limit = self.allowance(record.exchange_id, *boundary, *byte_count, policy);
                if let Some(sample) = bytes {
                    sample.truncate(limit);
                }
                *truncated |= bytes.as_ref().map_or(0, Vec::len) < *byte_count;
            }
            CaptureRecordKind::Loss { count, .. }
                if *count != 0
                    && policy.retain_body_samples
                    && policy.request_body_limit.is_some() =>
            {
                // The missing event may contain bytes from either request boundary.
                for upstream in [false, true] {
                    self.request_bytes
                        .insert((record.exchange_id, upstream), u64::MAX);
                }
            }
            CaptureRecordKind::Completed | CaptureRecordKind::Failed { .. } => {
                self.remove_exchange(record.exchange_id);
            }
            _ => {}
        }
    }
}

/// Durable duplicate-preserving header field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CapturedHeader {
    /// Header name.
    pub name: Vec<u8>,
    /// Header value, or `None` when policy redacted it.
    pub value: Option<Vec<u8>>,
    /// Original value size; unavailable when the source did not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_value_bytes: Option<usize>,
}

/// Durable record payload. New readers preserve unknown kinds.
#[derive(Clone, Debug, PartialEq)]
pub enum CaptureRecordKind {
    /// Application stream lifetime, independent of HTTP completion.
    StreamState(transmog_core::stream::StreamState),
    /// Message metadata with separately compressed, lazily readable content.
    StreamMessage(transmog_core::stream::StreamMessage),
    /// Bounded measured milestone, protocol and transport evidence.
    Performance(transmog_core::performance::PerformanceEvidence),
    /// Exchange lifecycle started.
    ExchangeStarted {
        /// Client peer address.
        client_addr: String,
        /// Best-effort caller identity captured at connection accept time.
        client_identity: ClientIdentity,
        /// Listener address.
        listener_addr: String,
        /// Original target authority.
        authority: String,
        /// Start timestamp in Unix nanoseconds.
        started_unix_nanos: u128,
    },
    /// Request head at a logical boundary.
    RequestHead {
        /// Logical boundary.
        boundary: ExchangeBoundary,
        /// HTTP method.
        method: String,
        /// Normalized URI components.
        target: String,
        /// Redacted ordered fields.
        headers: Vec<CapturedHeader>,
    },
    /// Response head at a logical boundary.
    ResponseHead {
        /// Logical boundary.
        boundary: ExchangeBoundary,
        /// Numeric status.
        status: u16,
        /// Redacted ordered fields.
        headers: Vec<CapturedHeader>,
    },
    /// One observed body segment.
    BodySegment {
        /// Logical boundary.
        boundary: ExchangeBoundary,
        /// Original segment length.
        byte_count: usize,
        /// Retained bytes under policy.
        bytes: Option<Vec<u8>>,
        /// Whether observed data was incomplete.
        truncated: bool,
    },
    /// Terminal trailers.
    Trailers {
        /// Logical boundary.
        boundary: ExchangeBoundary,
        /// Redacted ordered fields.
        headers: Vec<CapturedHeader>,
    },
    /// Centrally attributed hook effect.
    HookEffect {
        /// Stable hook ID.
        hook_id: String,
        /// Display name at capture time.
        hook_name: String,
        /// Hook phase.
        phase: String,
        /// Stable action category.
        action: String,
        /// Whether canonical state changed.
        changed: bool,
        /// Captured evaluation position, independent of subsequent rule reordering.
        chain_position: usize,
        /// Original exchange-local hook effect sequence, preserving observed execution order.
        effect_sequence: u64,
        /// Observed structural head edit; header values are excluded.
        header_edit: Option<transmog_core::intercept::HeaderEditSnapshot>,
        /// Observed literal operation outcome, without text values.
        body_edit: Option<Box<transmog_core::intercept::BodyEditReport>>,
        /// Explicit script annotations; ephemeral diagnostics are excluded.
        script_report: Option<transmog_core::intercept::ScriptReport>,
        /// Frozen local entity identity; contains no external file path.
        response_snapshot: Option<transmog_core::intercept::LocalResponseSnapshot>,
    },
    /// Selected route policy.
    RouteSelected {
        /// Stable policy ID.
        policy_id: String,
        /// Redacted reason.
        reason: String,
    },
    /// Concrete upstream attempt.
    RouteAttempt {
        /// Protocol name.
        protocol: String,
        /// Stable outcome category.
        outcome: String,
    },
    /// Explicit missing-event marker.
    Loss {
        /// First missing source sequence.
        first_missing_sequence: u64,
        /// Number of missing source events.
        count: u64,
        /// Stable loss reason.
        reason: String,
    },
    /// Successful terminal state.
    Completed,
    /// Failed terminal state.
    Failed {
        /// Stable failure category.
        category: String,
        /// Redacted operator message.
        message: String,
    },
    /// Optional hook was skipped during initialization.
    HookInitializationSkipped {
        /// Hook display name.
        name: String,
        /// Redacted reason.
        message: String,
    },
    /// Final marker for a cleanly closed artifact.
    Seal {
        /// Number of preceding records.
        record_count: u64,
    },
    /// Forward-compatible record unknown to this build.
    Unknown {
        /// Durable kind name.
        kind: String,
        /// Preserved JSON payload.
        payload: Value,
    },
}

/// One durable source-sequenced record.
#[derive(Clone, Debug, PartialEq)]
pub struct CaptureRecord {
    /// Source observer sequence; zero is reserved for artifact-level records.
    pub sequence: u64,
    /// Exchange ID, or zero for artifact-level records.
    pub exchange_id: u128,
    /// Durable payload.
    pub kind: CaptureRecordKind,
}

// serde_json accepts up to 127 nested containers. The stored record itself
// uses one level. Local readers can parse the payload separately, and split
// trace-source context fields once more (see decode_trace_source).
fn extension_depth_fits(record: &CaptureRecord, local: bool) -> bool {
    fn fits(value: &Value, levels: usize) -> bool {
        match value {
            Value::Array(items) => levels > 0 && items.iter().all(|item| fits(item, levels - 1)),
            Value::Object(fields) => {
                levels > 0 && fields.values().all(|item| fits(item, levels - 1))
            }
            _ => true,
        }
    }
    let CaptureRecordKind::Unknown { kind, payload } = &record.kind else {
        return true;
    };
    if local && kind == "trace-source" {
        if let Some(source) = payload.as_object() {
            return source.iter().all(|(name, field)| {
                if name == "context"
                    && let Some(context) = field.as_object()
                {
                    context.values().all(|item| fits(item, 127))
                } else {
                    fits(field, 127)
                }
            });
        }
        return fits(payload, 126);
    }
    fits(payload, if local { 127 } else { 126 })
}

fn validate_appended_record(record: &CaptureRecord, local: bool) -> Result<(), CaptureError> {
    if !extension_depth_fits(record, local) {
        return Err(CaptureError::QuotaExceeded);
    }
    if let CaptureRecordKind::StreamMessage(message) = &record.kind {
        check_stream_length(message.payload.len(), message.byte_count)?;
    }
    if let CaptureRecordKind::BodySegment {
        byte_count,
        bytes: Some(bytes),
        ..
    } = &record.kind
        && bytes.len() > *byte_count
    {
        return Err(CaptureError::MalformedRecord(
            "retained body exceeds observed length",
        ));
    }
    if let CaptureRecordKind::Unknown { kind, payload } = &record.kind
        && kind == support::MARKER_KIND
        && (record.exchange_id != 0
            || record.sequence != 0
            || support::parse_marker(payload.clone()).is_err())
    {
        return Err(CaptureError::MalformedRecord(
            "invalid incident marker or scope",
        ));
    }
    if matches!(record.kind, CaptureRecordKind::Seal { .. })
        || matches!(&record.kind, CaptureRecordKind::Unknown { kind, .. } if kind == "seal")
    {
        return Err(CaptureError::MalformedRecord(
            "seal records are generated by the writer",
        ));
    }
    // Extensions must survive a round trip as extensions. Otherwise load()
    // could discard the payload or fail after the file was successfully sealed.
    if let CaptureRecordKind::Unknown { kind, .. } = &record.kind
        && matches!(
            kind.as_str(),
            "performance"
                | "exchange-started"
                | "request-head"
                | "response-head"
                | "body-segment"
                | "trailers"
                | "hook-effect"
                | "route-selected"
                | "route-attempt"
                | "loss"
                | "completed"
                | "failed"
                | "hook-initialization-skipped"
                | "stream-state"
                | "stream-message"
        )
    {
        return Err(CaptureError::MalformedRecord(
            "known record kinds require typed evidence",
        ));
    }
    Ok(())
}

/// Parses a retained source independently of its archive envelope. `NetLog`
/// context fields can each use the JSON parser's entire nesting allowance.
///
/// # Errors
/// Rejects malformed sources or fields exceeding the JSON nesting limit.
pub fn decode_trace_source(raw: &str) -> Result<Value, serde_json::Error> {
    use serde_json::value::RawValue;
    type Fields<'a> = std::collections::BTreeMap<String, &'a RawValue>;
    let mut source = serde_json::Map::new();
    for (key, field) in serde_json::from_str::<Fields<'_>>(raw)? {
        let value = if key == "context" && field.get().starts_with('{') {
            let mut context = serde_json::Map::new();
            for (name, item) in serde_json::from_str::<Fields<'_>>(field.get())? {
                context.insert(name, serde_json::from_str(item.get())?);
            }
            Value::Object(context)
        } else {
            serde_json::from_str(field.get())?
        };
        source.insert(key, value);
    }
    Ok(Value::Object(source))
}

#[derive(Clone, Deserialize, Serialize)]
struct StoredRecord<P = Value> {
    revision: u32,
    sequence: u64,
    exchange_id: u128,
    kind: String,
    payload: P,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    body_index: Option<StoredBodyIndex>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream_id: Option<u64>,
}

impl StoredRecord {
    fn load_container_metadata(
        mut self,
        codec: &FrameCodec,
        limits: CaptureLimits,
    ) -> Result<(CaptureRecord, Option<StoredBodyIndex>), CaptureError> {
        if self.revision != CAPTURE_FORMAT_REVISION {
            return Err(CaptureError::UnsupportedRevision(self.revision));
        }
        if let Some(evidence) = connections::expand(&self, &codec.connections, limits)? {
            if self.body_index.is_some() {
                return Err(CaptureError::InvalidMagic);
            }
            // Return the resolved model directly; avoid serializing and reparsing
            // all shared TLS facts for every snapshot during metadata-only open.
            return Ok((
                CaptureRecord {
                    sequence: self.sequence,
                    exchange_id: self.exchange_id,
                    kind: CaptureRecordKind::Performance(evidence),
                },
                None,
            ));
        }
        let id = stream_ids::resolve(&mut self, codec)?;
        let (mut record, body) = self.load_metadata()?;
        if let CaptureRecordKind::StreamMessage(message) = &mut record.kind
            && let Some(id) = id
        {
            message.event_id = Some(id);
        }
        Ok((record, body))
    }
    fn load_metadata(self) -> Result<(CaptureRecord, Option<StoredBodyIndex>), CaptureError> {
        let index = self.body_index;
        let record = load(self)?;
        match record.kind {
            CaptureRecordKind::BodySegment { bytes: Some(_), .. } => {
                return Err(CaptureError::InvalidMagic);
            }
            CaptureRecordKind::BodySegment {
                bytes: None,
                byte_count,
                ..
            } => {
                if index.is_some_and(|body| body.bytes > byte_count) {
                    return Err(CaptureError::MalformedRecord(
                        "retained body exceeds observed length",
                    ));
                }
            }
            CaptureRecordKind::StreamMessage(ref message) => {
                check_stream_length(message.payload.len(), message.byte_count)?;
                if let Some(body) = index
                    && (body.bytes < 4 || !message.payload.is_empty() || message.raw.is_some())
                {
                    return Err(CaptureError::InvalidMagic);
                }
            }
            _ if index.is_some() => return Err(CaptureError::InvalidMagic),
            _ => {}
        }
        Ok((record, index))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredBodyIndex {
    frame_bytes: u64,
    bytes: usize,
    digest: [u8; 32],
}

impl StoredBodyIndex {
    fn validate(self, maximum: usize) -> Result<(), CaptureError> {
        if self.bytes > maximum
            || self.frame_bytes < FRAME_HEADER_BYTES as u64
            || self.frame_bytes
                > FRAME_HEADER_BYTES as u64 + FrameCodec::encoded_bound(maximum) as u64
        {
            return Err(CaptureError::RecordTooLarge {
                actual: self.bytes,
                limit: maximum,
            });
        }
        Ok(())
    }
    fn decode(
        self,
        codec: &FrameCodec,
        encoded: &[u8],
        index: u64,
        maximum: usize,
        record_index: usize,
    ) -> Result<Vec<u8>, CaptureError> {
        let length = u32::from_le_bytes(
            encoded[..4]
                .try_into()
                .map_err(|_| CaptureError::InvalidMagic)?,
        ) as usize;
        let crc = u32::from_le_bytes(
            encoded[4..8]
                .try_into()
                .map_err(|_| CaptureError::InvalidMagic)?,
        );
        if length != encoded.len() - FRAME_HEADER_BYTES || crc32fast::hash(&encoded[8..]) != crc {
            return Err(CaptureError::ChecksumMismatch { record_index });
        }
        let bytes = codec.decode_body(&encoded[8..], index, maximum)?;
        if bytes.len() != self.bytes || <[u8; 32]>::from(Sha256::digest(&bytes)) != self.digest {
            return Err(CaptureError::AuthenticationFailed);
        }
        Ok(bytes)
    }
}

#[derive(Deserialize, Serialize)]
struct StartedPayload {
    client_addr: String,
    client_identity: ClientIdentity,
    listener_addr: String,
    authority: String,
    started_unix_nanos: u128,
}

#[derive(Deserialize, Serialize)]
struct RequestHeadPayload<H = SavedHeaderFields, S = String> {
    boundary: String,
    method: S,
    target: S,
    headers: H,
}

#[derive(Deserialize, Serialize)]
struct ResponseHeadPayload<H = SavedHeaderFields> {
    boundary: String,
    status: u16,
    headers: H,
}

#[derive(Deserialize, Serialize)]
struct BodyPayload<B = Vec<u8>> {
    boundary: String,
    byte_count: usize,
    bytes: Option<B>,
    truncated: bool,
}

#[derive(Deserialize, Serialize)]
struct TrailersPayload<H = SavedHeaderFields> {
    boundary: String,
    headers: H,
}

#[derive(Deserialize, Serialize)]
struct HookPayload {
    hook_id: String,
    hook_name: String,
    phase: String,
    action: String,
    changed: bool,
    chain_position: usize,
    effect_sequence: u64,
    header_edit: Option<transmog_core::intercept::HeaderEditSnapshot>,
    body_edit: Option<Box<transmog_core::intercept::BodyEditReport>>,
    script_report: Option<transmog_core::intercept::ScriptReport>,
    response_snapshot: Option<transmog_core::intercept::LocalResponseSnapshot>,
}

#[derive(Deserialize, Serialize)]
struct RoutePayload {
    policy_id: String,
    reason: String,
}

#[derive(Deserialize, Serialize)]
struct AttemptPayload {
    protocol: String,
    outcome: String,
}

#[derive(Deserialize, Serialize)]
struct LossPayload {
    first_missing_sequence: u64,
    count: u64,
    reason: String,
}

#[derive(Deserialize, Serialize)]
struct FailurePayload {
    category: String,
    message: String,
}

#[derive(Deserialize, Serialize)]
struct SkippedPayload {
    name: String,
    message: String,
}

#[derive(Deserialize, Serialize)]
struct SealPayload {
    record_count: u64,
}

/// Public certificate definition shared by native and namespaced trace extensions.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CertificateDefinition {
    /// SHA-256 of the exact public DER.
    pub sha256: String,
    /// Public X.509 DER only.
    pub der: Vec<u8>,
}
impl CertificateDefinition {
    fn needed(
        certificate: &transmog_core::PublicCertificate,
        known: &BTreeSet<String>,
    ) -> Result<bool, CaptureError> {
        if certificate.der.is_empty() {
            return Ok(false);
        }
        if !known.contains(&certificate.sha256) {
            return Ok(true);
        }
        // A prior definition validates the certificate, but the caller may
        // supply different bytes under its digest on a subsequent sample.
        if hex::encode(Sha256::digest(&certificate.der)) != certificate.sha256 {
            return Err(CaptureError::MalformedRecord(
                "mismatched public certificate digest",
            ));
        }
        Ok(false)
    }

    fn charge(&self, current: usize, limits: CaptureLimits) -> Result<usize, CaptureError> {
        current
            .checked_add(self.der.len())
            .filter(|&bytes| bytes <= limits.dictionary_bytes())
            .ok_or(CaptureError::QuotaExceeded)
    }

    /// Checks the resource bound and content-addressed identity.
    /// # Errors
    /// Returns a malformed-record error for invalid or mismatched bytes.
    pub fn validate(&self) -> Result<(), CaptureError> {
        self.validate_for_capture(false)
    }

    /// Validate a canonical X.509 certificate and its digest. Only restricted
    /// readers impose a separate byte budget on the public certificate.
    ///
    /// # Errors
    /// Returns a malformed-record error for invalid or mismatched bytes.
    pub fn validate_for_capture(&self, local: bool) -> Result<(), CaptureError> {
        let digest = hex::encode(Sha256::digest(&self.der));
        if self.der.is_empty() || (!local && self.der.len() > 1024 * 1024) || self.sha256 != digest
        {
            return Err(CaptureError::MalformedRecord(
                "invalid public certificate definition",
            ));
        }
        let certificate = boring::x509::X509::from_der(&self.der)
            .map_err(|_| CaptureError::MalformedRecord("definition is not an X.509 certificate"))?;
        if certificate
            .to_der()
            .map_err(|_| CaptureError::MalformedRecord("invalid X.509 encoding"))?
            != self.der
        {
            return Err(CaptureError::MalformedRecord(
                "noncanonical or trailing certificate data",
            ));
        }
        Ok(())
    }
}

/// Append-only writer over a file, socket, or other streaming destination.
pub(crate) struct ScratchWriter<W> {
    certificates: BTreeSet<String>,
    output: W,
    limits: CaptureLimits,
    bytes_written: u64,
    records_written: u64,
    compressor: compression::ChunkCompressor,
    bodies: HashMap<(u128, String), compression::BodyCompression>,
    sealed: bool,
    codec: FrameCodec,
}

impl<W: Write> ScratchWriter<W> {
    /// Writes a new native artifact preamble.
    ///
    /// # Errors
    ///
    /// Returns a typed limit or I/O error.
    #[cfg(test)]
    pub fn new(output: W, limits: CaptureLimits) -> Result<Self, CaptureError> {
        Self::with_encoding(output, limits, &CaptureEncoding::default())
    }

    /// Creates a compressed, optionally encrypted capture with an agile header.
    ///
    /// # Errors
    /// Returns invalid bounds, cryptographic initialization or output failures.
    pub fn with_encoding(
        mut output: W,
        limits: CaptureLimits,
        options: &CaptureEncoding,
    ) -> Result<Self, CaptureError> {
        let limits = limits.validate()?;
        let (codec, bytes_written) = FrameCodec::create(&mut output, options)?;
        if bytes_written > limits.max_file_bytes {
            return Err(CaptureError::QuotaExceeded);
        }
        Ok(Self {
            output,
            certificates: BTreeSet::new(),
            limits,
            bytes_written,
            records_written: 0,
            compressor: compression::ChunkCompressor::new(1)?,
            bodies: HashMap::new(),
            sealed: false,
            codec,
        })
    }

    /// Appends and flushes one checksummed record.
    ///
    /// # Errors
    ///
    /// Returns a typed serialization, limit, sealed-state, or I/O error.
    pub fn append(&mut self, record: &CaptureRecord) -> Result<(), CaptureError> {
        if self.sealed {
            return Err(CaptureError::AlreadySealed);
        }
        // Scratch frames always decode the envelope and payload together.
        validate_appended_record(record, false)?;
        match &record.kind {
            CaptureRecordKind::RequestHead { boundary, .. }
            | CaptureRecordKind::ResponseHead { boundary, .. } => {
                self.bodies
                    .remove(&(record.exchange_id, crate::boundary(*boundary).to_owned()));
            }
            _ => {}
        }
        if let CaptureRecordKind::Performance(evidence) = &record.kind {
            for certificate in evidence
                .transports
                .iter()
                .filter_map(|transport| transport.tls.as_ref())
                .flat_map(|tls| tls.server_chain.iter().chain(&tls.client_chain))
            {
                if CertificateDefinition::needed(certificate, &self.certificates)? {
                    let definition = CertificateDefinition {
                        sha256: certificate.sha256.clone(),
                        der: certificate.der.to_vec(),
                    };
                    definition.validate_for_capture(self.limits.uses_format_maximum())?;
                    self.append_record(&CaptureRecord {
                        sequence: 0,
                        exchange_id: 0,
                        kind: CaptureRecordKind::Unknown {
                            kind: "public-certificate".into(),
                            payload: serde_json::to_value(&definition)?,
                        },
                    })?;
                    self.certificates.insert(certificate.sha256.clone());
                }
            }
        }
        if let CaptureRecordKind::Unknown { kind, payload } = &record.kind
            && kind == "public-certificate"
        {
            if record.exchange_id != 0 {
                return Err(CaptureError::MalformedRecord(
                    "certificate definition is not global",
                ));
            }
            let definition: CertificateDefinition = serde_json::from_value(payload.clone())?;
            definition.validate_for_capture(self.limits.uses_format_maximum())?;
            if self.certificates.contains(&definition.sha256) {
                return Ok(());
            }
            self.append_record(record)?;
            self.certificates.insert(definition.sha256);
            return Ok(());
        }
        self.append_payload(record)?;
        self.finish_body_state(record);
        Ok(())
    }

    fn append_payload(&mut self, record: &CaptureRecord) -> Result<(), CaptureError> {
        if let CaptureRecordKind::BodySegment {
            boundary,
            byte_count,
            bytes: Some(bytes),
            truncated,
        } = &record.kind
        {
            let maximum = self
                .limits
                .max_record_bytes
                .min(compression::BODY_CHUNK_BYTES);
            if bytes.len() > maximum {
                let mut counted = 0;
                for part in bytes.chunks(maximum) {
                    counted += part.len();
                    self.append_record(&CaptureRecord {
                        sequence: record.sequence,
                        exchange_id: record.exchange_id,
                        kind: CaptureRecordKind::BodySegment {
                            boundary: *boundary,
                            byte_count: if counted == bytes.len() {
                                byte_count.saturating_sub(counted - part.len())
                            } else {
                                part.len()
                            },
                            bytes: Some(part.to_vec()),
                            truncated: *truncated,
                        },
                    })?;
                }
                return Ok(());
            }
        }
        self.append_record(record)
    }

    fn finish_body_state(&mut self, record: &CaptureRecord) {
        if let CaptureRecordKind::Unknown { kind, payload } = &record.kind
            && kind == "body-completed"
            && let Some(boundary) = payload["boundary"].as_str()
        {
            self.bodies
                .remove(&(record.exchange_id, boundary.to_owned()));
        }
        if matches!(
            record.kind,
            CaptureRecordKind::Completed | CaptureRecordKind::Failed { .. }
        ) {
            self.bodies.retain(|(id, _), _| *id != record.exchange_id);
        }
    }

    fn append_record(&mut self, record: &CaptureRecord) -> Result<(), CaptureError> {
        // Reserve the final record for a seal so a healthy writer always creates
        // an artifact readable under the same recovery limits.
        if self.records_written >= self.limits.max_records.saturating_sub(1) as u64 {
            return Err(CaptureError::RecordCountExceeded);
        }
        if let CaptureRecordKind::BodySegment {
            boundary,
            byte_count,
            bytes: Some(bytes),
            truncated,
        } = &record.kind
        {
            let state = self
                .bodies
                .entry((record.exchange_id, crate::boundary(*boundary).to_owned()))
                .or_default();
            let chunk = self.compressor.body(bytes, state)?;
            let body = self
                .codec
                .encode_chunk(&chunk, self.records_written, true)?;
            let metadata = CaptureRecord {
                sequence: record.sequence,
                exchange_id: record.exchange_id,
                kind: CaptureRecordKind::BodySegment {
                    boundary: *boundary,
                    byte_count: *byte_count,
                    bytes: None,
                    truncated: *truncated,
                },
            };
            let mut stored = store(&metadata)?;
            stored.body_index = Some(StoredBodyIndex {
                frame_bytes: FRAME_HEADER_BYTES as u64 + body.len() as u64,
                bytes: bytes.len(),
                digest: Sha256::digest(bytes).into(),
            });
            let payload = container::encode_metadata_record(record, &mut stored, self.limits)?;
            let chunk = self.compressor.metadata(&payload)?;
            let metadata = self
                .codec
                .encode_chunk(&chunk, self.records_written, false)?;
            self.write_encoded(&[&metadata, &body])?;
        } else if let CaptureRecordKind::StreamMessage(message) = &record.kind {
            let (message, content) = split_stream_content(message)?;
            let digest = Sha256::digest(&content).into();
            let chunk = self.compressor.message(content)?;
            let body = self
                .codec
                .encode_chunk(&chunk, self.records_written, true)?;
            let mut stored = store(&CaptureRecord {
                sequence: record.sequence,
                exchange_id: record.exchange_id,
                kind: CaptureRecordKind::StreamMessage(message),
            })?;
            stored.body_index = Some(StoredBodyIndex {
                frame_bytes: FRAME_HEADER_BYTES as u64 + body.len() as u64,
                bytes: chunk.expanded,
                digest,
            });
            let payload = container::encode_metadata_record(record, &mut stored, self.limits)?;
            let chunk = self.compressor.metadata(&payload)?;
            let metadata = self
                .codec
                .encode_chunk(&chunk, self.records_written, false)?;
            self.write_encoded(&[&metadata, &body])?;
        } else {
            let mut stored = store(record)?;
            // Apply the reader's allocation budget before retaining a scratch frame.
            let payload = container::encode_metadata_record(record, &mut stored, self.limits)?;
            self.write_payload(&payload)?;
        }
        self.records_written = self.records_written.saturating_add(1);
        Ok(())
    }

    /// Appends a final marker and flushes the destination.
    ///
    /// # Errors
    ///
    /// Returns a typed serialization, limit, sealed-state, or I/O error.
    #[cfg(test)]
    pub fn seal(&mut self) -> Result<(), CaptureError> {
        if self.sealed {
            return Err(CaptureError::AlreadySealed);
        }
        let record = CaptureRecord {
            sequence: 0,
            exchange_id: 0,
            kind: CaptureRecordKind::Seal {
                record_count: self.records_written,
            },
        };
        let payload = serde_json::to_vec(&store(&record)?)?;
        self.write_payload(&payload)?;
        self.sealed = true;
        self.output.flush()?;
        Ok(())
    }

    /// Total bytes committed to the destination.
    #[cfg(test)]
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Returns the wrapped output without sealing it.
    #[cfg(test)]
    pub fn into_inner(self) -> W {
        self.output
    }

    fn write_payload(&mut self, payload: &[u8]) -> Result<(), CaptureError> {
        if payload.len() > self.limits.max_record_bytes {
            return Err(CaptureError::RecordTooLarge {
                actual: payload.len(),
                limit: self.limits.max_record_bytes,
            });
        }
        let chunk = self.compressor.metadata(payload)?;
        let payload = self
            .codec
            .encode_chunk(&chunk, self.records_written, false)?;
        self.write_encoded(&[&payload])
    }

    fn write_encoded(&mut self, payloads: &[&[u8]]) -> Result<(), CaptureError> {
        let framed = payloads.iter().try_fold(0_u64, |total, payload| {
            total
                .checked_add(FRAME_HEADER_BYTES as u64 + payload.len() as u64)
                .ok_or(CaptureError::QuotaExceeded)
        })?;
        let next = self
            .bytes_written
            .checked_add(framed)
            .ok_or(CaptureError::QuotaExceeded)?;
        if next > self.limits.max_file_bytes {
            return Err(CaptureError::QuotaExceeded);
        }
        // Poison until the entire metadata/payload pair is committed; retries must never reuse a nonce.
        self.sealed = true;
        for payload in payloads {
            let length =
                u32::try_from(payload.len()).map_err(|_| CaptureError::RecordTooLarge {
                    actual: payload.len(),
                    limit: u32::MAX as usize,
                })?;
            self.output.write_all(&length.to_le_bytes())?;
            self.output
                .write_all(&crc32fast::hash(payload).to_le_bytes())?;
            self.output.write_all(payload)?;
        }
        self.output.flush()?;
        self.bytes_written = next;
        self.sealed = false;
        Ok(())
    }
}

/// Result of scanning a native artifact through its last valid frame.
#[derive(Clone, Debug)]
pub struct RecoveredCapture {
    /// Decoded records, including a seal when present.
    pub records: Vec<CaptureRecord>,
    /// Bytes comprising the valid prefix.
    pub valid_bytes: u64,
    /// Whether the input ended during a frame.
    pub truncated_tail: bool,
    /// Whether a valid final seal was present and consistent.
    pub sealed: bool,
}

/// Deterministic high-level artifact summary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureSummary {
    /// All decoded records, including a seal.
    pub records: usize,
    /// Distinct nonzero exchange identifiers.
    pub exchanges: usize,
    /// Explicit loss markers.
    pub loss_markers: usize,
    /// Retained body bytes.
    pub retained_body_bytes: u64,
    /// Whether the artifact ended in a valid seal.
    pub sealed: bool,
    /// Whether recovery found a partial tail.
    pub truncated_tail: bool,
}

impl<R: Read + Seek> CaptureReader<R> {
    /// Verifies all remaining frames and their content without retaining payloads.
    /// Pass false to omit the distinct exchange set and report zero exchanges.
    /// # Errors
    /// Propagates the first record, content, or I/O error.
    pub fn scan(&mut self, count_exchanges: bool) -> Result<CaptureSummary, CaptureError> {
        let mut exchanges = std::collections::HashSet::new();
        let mut summary = CaptureSummary {
            records: 0,
            exchanges: 0,
            loss_markers: 0,
            retained_body_bytes: 0,
            sealed: self.sealed(),
            truncated_tail: self.truncated_tail(),
        };
        while let Some(frame) = self.read_next_indexed()? {
            let content = if let CaptureRecordKind::StreamMessage(message) = &frame.record.kind {
                self.verify_current_stream(&frame, message.byte_count)?;
                None
            } else {
                self.read_current_body(&frame)?
            };
            let record = frame.record;
            summary.records += 1;
            if count_exchanges && record.exchange_id != 0 {
                exchanges.insert(record.exchange_id);
            }
            match (record.kind, content) {
                (CaptureRecordKind::Loss { .. }, _) => summary.loss_markers += 1,
                (CaptureRecordKind::BodySegment { .. }, Some(bytes)) => {
                    summary.retained_body_bytes = summary
                        .retained_body_bytes
                        .saturating_add(bytes.len() as u64);
                }
                _ => {}
            }
        }
        summary.exchanges = exchanges.len();
        Ok(summary)
    }
}

impl RecoveredCapture {
    /// Computes a deterministic, bounded summary.
    pub fn summary(&self) -> CaptureSummary {
        let exchanges = self
            .records
            .iter()
            .filter_map(|record| (record.exchange_id != 0).then_some(record.exchange_id))
            .collect::<BTreeSet<_>>()
            .len();
        let loss_markers = self
            .records
            .iter()
            .filter(|record| matches!(record.kind, CaptureRecordKind::Loss { .. }))
            .count();
        let retained_body_bytes = self
            .records
            .iter()
            .filter_map(|record| match &record.kind {
                CaptureRecordKind::BodySegment {
                    bytes: Some(bytes), ..
                } => Some(bytes.len() as u64),
                _ => None,
            })
            .fold(0_u64, u64::saturating_add);
        CaptureSummary {
            records: self.records.len(),
            exchanges,
            loss_markers,
            retained_body_bytes,
            sealed: self.sealed,
            truncated_tail: self.truncated_tail,
        }
    }
}

/// Report returned by a capture exporter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExportReport {
    /// Records written.
    pub records: usize,
    /// Bytes written when known by the exporter.
    pub bytes: u64,
}

/// Adapter boundary for derived capture formats.
pub trait CaptureExporter {
    /// Exporter-specific failure.
    type Error;

    /// Writes a recovered native capture.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError`] for serialization, format, or destination
    /// failures.
    fn export(&mut self, capture: &RecoveredCapture) -> Result<ExportReport, Self::Error>;
}

/// Streaming newline-delimited JSON exporter for scripting and diagnostics.
pub struct JsonLinesExporter<W> {
    output: W,
}

struct CountOutput<'a, W> {
    output: &'a mut W,
    bytes: u64,
}

impl<W: Write> Write for CountOutput<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.output.write(bytes)?;
        self.bytes += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

fn envelope<T>(record: &CaptureRecord, kind: &str, payload: T) -> StoredRecord<T> {
    StoredRecord {
        revision: CAPTURE_FORMAT_REVISION,
        sequence: record.sequence,
        exchange_id: record.exchange_id,
        kind: kind.to_owned(),
        payload,
        body_index: None,
        stream_id: None,
    }
}

fn write_json_record(out: &mut impl Write, record: &CaptureRecord) -> Result<(), CaptureError> {
    // Serialize borrowed headers, bodies and stream payloads directly. Building a Value
    // for each byte can cost many times the size of the original content.
    match &record.kind {
        CaptureRecordKind::RequestHead {
            boundary: edge,
            method,
            target,
            headers,
        } => {
            let payload = RequestHeadPayload {
                boundary: boundary(*edge).into(),
                method,
                target,
                headers,
            };
            serde_json::to_writer(&mut *out, &envelope(record, "request-head", payload))
        }
        CaptureRecordKind::ResponseHead {
            boundary: edge,
            status,
            headers,
        } => {
            let payload = ResponseHeadPayload {
                boundary: boundary(*edge).into(),
                status: *status,
                headers,
            };
            serde_json::to_writer(&mut *out, &envelope(record, "response-head", payload))
        }
        CaptureRecordKind::Trailers {
            boundary: edge,
            headers,
        } => {
            let payload = TrailersPayload {
                boundary: boundary(*edge).into(),
                headers,
            };
            serde_json::to_writer(&mut *out, &envelope(record, "trailers", payload))
        }
        CaptureRecordKind::BodySegment {
            boundary: edge,
            byte_count,
            bytes,
            truncated,
        } => {
            let payload = BodyPayload {
                boundary: boundary(*edge).into(),
                byte_count: *byte_count,
                bytes: bytes.as_deref(),
                truncated: *truncated,
            };
            serde_json::to_writer(&mut *out, &envelope(record, "body-segment", payload))
        }
        CaptureRecordKind::StreamMessage(message) => {
            serde_json::to_writer(&mut *out, &envelope(record, "stream-message", message))
        }
        CaptureRecordKind::Performance(evidence) => {
            serde_json::to_writer(&mut *out, &envelope(record, "performance", evidence))
        }
        CaptureRecordKind::Unknown { kind, payload } => {
            serde_json::to_writer(&mut *out, &envelope(record, kind, payload))
        }
        _ => serde_json::to_writer(&mut *out, &store(record)?),
    }
    .map_err(|error| {
        if error.is_io() {
            CaptureError::Io(error.into())
        } else {
            CaptureError::Json(error)
        }
    })?;
    out.write_all(b"\n")?;
    Ok(())
}

impl<W: Write> JsonLinesExporter<W> {
    /// Wraps an output without writing a preamble.
    pub fn new(output: W) -> Self {
        Self { output }
    }

    /// Returns the wrapped output.
    pub fn into_inner(self) -> W {
        self.output
    }

    /// Writes records in order, releasing each payload before fetching the next.
    /// # Errors
    /// Stops on a source, serialization or output error and discards pending
    /// bytes. Use a staged destination to discard bytes already written.
    pub fn export_records<T: std::borrow::Borrow<CaptureRecord>>(
        &mut self,
        records: impl IntoIterator<Item = Result<T, CaptureError>>,
    ) -> Result<ExportReport, CaptureError> {
        let mut out = io::BufWriter::with_capacity(
            64 * 1024,
            CountOutput {
                output: &mut self.output,
                bytes: 0,
            },
        );
        let mut count = 0;
        let result = records
            .into_iter()
            .try_for_each(|record| {
                write_json_record(&mut out, record?.borrow())?;
                count += 1;
                Ok::<_, CaptureError>(())
            })
            .and_then(|()| out.flush().map_err(CaptureError::Io));
        // BufWriter's destructor would retry a failed write, or publish pending
        // bytes after an input error. Only the explicit flush above may do that.
        let (destination, _) = out.into_parts();
        result?;
        Ok(ExportReport {
            records: count,
            bytes: destination.bytes,
        })
    }
}

impl<W: Write> CaptureExporter for JsonLinesExporter<W> {
    type Error = CaptureError;

    fn export(&mut self, capture: &RecoveredCapture) -> Result<ExportReport, Self::Error> {
        self.export_records(capture.records.iter().map(Ok))
    }
}

/// Reads the valid prefix of an artifact.
///
/// A partial final header or payload is reported as a recoverable truncated
/// tail. A complete frame with a bad checksum or malformed payload is rejected.
///
/// # Errors
///
/// Returns a typed format, checksum, serialization, bound, or I/O error.
pub fn recover<R: Read + Seek>(
    input: R,
    limits: CaptureLimits,
) -> Result<RecoveredCapture, CaptureError> {
    recover_with_password(input, limits, None)
}

/// Recover a bounded capture using a transient password.
///
/// # Errors
/// Returns password, authentication, format, resource or I/O failures.
pub fn recover_with_password<R: Read + Seek>(
    input: R,
    limits: CaptureLimits,
    password: Option<&CapturePassword>,
) -> Result<RecoveredCapture, CaptureError> {
    let mut reader = CaptureReader::with_password(input, limits, password)?;
    let mut records = Vec::new();
    while let Some(frame) = reader.read_next()? {
        records.push(frame.record);
    }
    Ok(RecoveredCapture {
        records,
        valid_bytes: reader.valid_bytes(),
        truncated_tail: reader.truncated_tail(),
        sealed: reader.sealed(),
    })
}

/// Authenticated metadata for a separately stored body payload.
#[derive(Clone, Copy, Debug)]
pub struct CaptureBodyIndex {
    /// Captured (expanded) body byte count.
    pub bytes: usize,
    /// Expected digest, verified when the payload is first read.
    pub digest: [u8; 32],
}

/// One checked native frame with its stable on-disk location.
#[derive(Clone, Debug)]
pub struct CaptureFrame {
    /// Packed body object offset, or canonical metadata page for a record without a body.
    /// Use this together with this frame's codec and ordinal for a bounded re-read.
    pub offset: u64,
    /// Zero-based logical record ordinal used for authenticated random reads.
    pub index: u64,
    /// Encoded object bytes, including its header but excluding physical block overhead.
    pub frame_bytes: u64,
    /// Decoding context for an independently indexed payload.
    pub codec: FrameCodec,
    /// Validated durable record.
    pub record: CaptureRecord,
    /// Separate payload descriptor; indexed reads leave body bytes unloaded.
    pub body: Option<CaptureBodyIndex>,
}

/// Streaming native reader retaining at most one bounded frame payload.
pub(crate) struct ScratchReader<R> {
    certificates: HashMap<String, std::sync::Arc<[u8]>>,
    certificate_bytes: usize,
    input: R,
    limits: CaptureLimits,
    records: usize,
    valid_bytes: u64,
    truncated_tail: bool,
    sealed: bool,
    done: bool,
    codec: FrameCodec,
    index_base: u64,
}

impl<R: Read> ScratchReader<R> {
    /// Validates a native preamble and finite limits.
    ///
    /// # Errors
    /// Returns a format, truncated-preamble or I/O error.
    #[cfg(test)]
    pub fn new(input: R, limits: CaptureLimits) -> Result<Self, CaptureError> {
        Self::with_password(input, limits, None)
    }

    /// Opens a native capture, checking the password before accepting records.
    ///
    /// # Errors
    /// Returns a missing/wrong password, unsupported encoding or preamble error.
    #[cfg(test)]
    pub fn with_password(
        mut input: R,
        limits: CaptureLimits,
        password: Option<&CapturePassword>,
    ) -> Result<Self, CaptureError> {
        let limits = limits.validate()?;
        let mut magic = [0_u8; MAGIC.len()];
        input.read_exact(&mut magic).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                CaptureError::TruncatedPreamble
            } else {
                CaptureError::Io(error)
            }
        })?;
        if magic != MAGIC {
            return Err(CaptureError::InvalidMagic);
        }
        let (codec, valid_bytes) = FrameCodec::read(&mut input, password)?;
        if valid_bytes > limits.max_file_bytes {
            return Err(CaptureError::QuotaExceeded);
        }
        Ok(Self {
            input,
            certificates: HashMap::new(),
            certificate_bytes: 0,
            limits,
            records: 0,
            valid_bytes,
            truncated_tail: false,
            sealed: false,
            done: false,
            codec,
            index_base: 0,
        })
    }

    /// Reads one complete checksummed record or the recoverable end of input.
    ///
    /// # Errors
    /// Returns complete-frame corruption, serialization, resource or I/O errors.
    pub fn read_next(&mut self) -> Result<Option<CaptureFrame>, CaptureError> {
        self.read_next_using(|input, bytes| {
            let length = usize::try_from(bytes).map_err(|_| CaptureError::QuotaExceeded)?;
            let mut payload = vec![0; length];
            input.read_exact(&mut payload)?;
            Ok(Some(payload))
        })
    }

    fn check_frame_bytes(&self, bytes: u64) -> Result<(), CaptureError> {
        if self
            .valid_bytes
            .checked_add(bytes)
            .is_none_or(|next| next > self.limits.max_file_bytes)
        {
            return Err(CaptureError::QuotaExceeded);
        }
        Ok(())
    }

    fn resolve_certificates(&mut self, record: &mut CaptureRecord) -> Result<(), CaptureError> {
        if let CaptureRecordKind::Unknown { kind, payload } = &record.kind
            && kind == "public-certificate"
        {
            if record.exchange_id != 0 {
                return Err(CaptureError::MalformedRecord(
                    "certificate definition is not global",
                ));
            }
            let definition: CertificateDefinition = serde_json::from_value(payload.clone())?;
            definition.validate_for_capture(self.limits.uses_format_maximum())?;
            if !self.certificates.contains_key(&definition.sha256) {
                self.certificate_bytes = definition.charge(self.certificate_bytes, self.limits)?;
                self.certificates
                    .insert(definition.sha256, definition.der.into());
            }
        }
        if let CaptureRecordKind::Performance(evidence) = &mut record.kind {
            for certificate in evidence
                .transports
                .iter_mut()
                .filter_map(|transport| transport.tls.as_mut())
                .flat_map(|tls| tls.server_chain.iter_mut().chain(&mut tls.client_chain))
            {
                if let Some(der) = self.certificates.get(&certificate.sha256) {
                    certificate.der = der.clone();
                }
            }
        }
        Ok(())
    }

    fn read_next_using(
        &mut self,
        mut read_body: impl FnMut(&mut R, u64) -> Result<Option<Vec<u8>>, CaptureError>,
    ) -> Result<Option<CaptureFrame>, CaptureError> {
        if self.done {
            return Ok(None);
        }
        let mut header = [0_u8; FRAME_HEADER_BYTES];
        let read = read_until_eof(&mut self.input, &mut header)?;
        if read != header.len() {
            self.done = true;
            self.truncated_tail = read != 0;
            return Ok(None);
        }
        let length = u32::from_le_bytes(
            header[..4]
                .try_into()
                .map_err(|_| CaptureError::InvalidMagic)?,
        ) as usize;
        let expected_crc = u32::from_le_bytes(
            header[4..]
                .try_into()
                .map_err(|_| CaptureError::InvalidMagic)?,
        );
        if length > FrameCodec::encoded_bound(self.limits.max_record_bytes) {
            return Err(CaptureError::RecordTooLarge {
                actual: length,
                limit: self.limits.max_record_bytes,
            });
        }
        if self.records >= self.limits.max_records {
            return Err(CaptureError::RecordCountExceeded);
        }
        let mut frame_bytes = FRAME_HEADER_BYTES as u64 + length as u64;
        self.check_frame_bytes(frame_bytes)?;
        let mut payload = vec![0_u8; length];
        if read_until_eof(&mut self.input, &mut payload)? != length {
            self.done = true;
            self.truncated_tail = true;
            return Ok(None);
        }
        if crc32fast::hash(&payload) != expected_crc {
            return Err(CaptureError::ChecksumMismatch {
                record_index: self.records,
            });
        }
        let index = self.index_base + self.records as u64;
        let payload = self
            .codec
            .decode(&payload, index, self.limits.max_record_bytes)?;
        let stored: StoredRecord = serde_json::from_slice(&payload)?;
        let (mut record, body_index) = if self.codec.container_start() == 0 {
            stored.load_metadata()?
        } else {
            stored.load_container_metadata(&self.codec, self.limits)?
        };
        self.resolve_certificates(&mut record)?;
        if let Some(body) = body_index {
            let maximum = container::content_limit(&record.kind, self.limits);
            body.validate(maximum)?;
            frame_bytes = frame_bytes
                .checked_add(body.frame_bytes)
                .ok_or(CaptureError::QuotaExceeded)?;
            self.check_frame_bytes(frame_bytes)?;
            let encoded = match read_body(&mut self.input, body.frame_bytes) {
                Err(CaptureError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof => {
                    self.done = true;
                    self.truncated_tail = true;
                    return Ok(None);
                }
                result => result?,
            };
            if let Some(encoded) = encoded {
                let bytes = body.decode(&self.codec, &encoded, index, maximum, self.records)?;
                restore_content(&mut record.kind, bytes)?;
            }
        }
        self.sealed = matches!(&record.kind, CaptureRecordKind::Seal { record_count } if *record_count == self.records as u64);
        self.records += 1;
        let offset = self.valid_bytes;
        self.valid_bytes += frame_bytes;
        Ok(Some(CaptureFrame {
            offset,
            index,
            frame_bytes,
            codec: self.codec.clone(),
            record,
            body: body_index.map(|body| CaptureBodyIndex {
                bytes: body.bytes,
                digest: body.digest,
            }),
        }))
    }

    /// Length of the fully validated native prefix.
    #[cfg(test)]
    pub fn valid_bytes(&self) -> u64 {
        self.valid_bytes
    }
    /// Whether input ended inside a frame.
    #[cfg(test)]
    pub fn truncated_tail(&self) -> bool {
        self.truncated_tail
    }
    /// Whether the last valid frame is a consistent seal.
    #[cfg(test)]
    pub fn sealed(&self) -> bool {
        self.sealed && !self.truncated_tail
    }
}

impl<R: Read + Seek> ScratchReader<R> {
    /// Reads only record metadata, seeking over separately encoded body bytes.
    /// The skipped payload's
    /// checksum, authentication tag and digest are checked by an on-demand read.
    ///
    /// # Errors
    /// Returns metadata corruption, invalid bounds or I/O errors. An incomplete
    /// final metadata/body pair is a recoverable truncated tail.
    pub fn read_next_indexed(&mut self) -> Result<Option<CaptureFrame>, CaptureError> {
        let position = self.input.stream_position()?;
        let end = self.input.seek(SeekFrom::End(0))?;
        self.input.seek(SeekFrom::Start(position))?;
        self.read_next_using(|input, bytes| {
            let next = input
                .stream_position()?
                .checked_add(bytes)
                .ok_or(CaptureError::QuotaExceeded)?;
            if next > end {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            input.seek(SeekFrom::Start(next))?;
            Ok(None)
        })
    }
}

/// Re-read one compressed/encrypted frame with the original context and physical index.
///
/// # Errors
/// Rejects changed ciphertext, reordered frames, malformed data or exceeded bounds.
pub(crate) fn read_scratch_frame_with_codec(
    input: impl Read,
    frame_bytes: u64,
    limits: CaptureLimits,
    codec: &FrameCodec,
    index: u64,
) -> Result<CaptureRecord, CaptureError> {
    let mut reader = ScratchReader {
        certificates: HashMap::new(),
        certificate_bytes: 0,
        input: input.take(frame_bytes),
        limits: limits.validate()?,
        records: 0,
        valid_bytes: 0,
        truncated_tail: false,
        sealed: false,
        done: false,
        codec: codec.clone(),
        index_base: index,
    };
    let frame = reader.read_next()?.ok_or(CaptureError::TruncatedPreamble)?;
    if frame.frame_bytes != frame_bytes {
        return Err(CaptureError::InvalidMagic);
    }
    Ok(frame.record)
}

/// Builds the optional native proof for the request length or an upstream response ending at headers.
pub fn message_admission_record_kind(
    client_body_length: Option<u64>,
    upstream_response_ended_at_headers: bool,
) -> Option<CaptureRecordKind> {
    (client_body_length.is_some() || upstream_response_ended_at_headers).then(|| {
        CaptureRecordKind::Unknown {
            kind: MESSAGE_ADMISSION_KIND.into(),
            payload: serde_json::json!({
                "version": 1,
                "clientBodyLength": client_body_length,
                "upstreamResponseEndedAtHeaders": upstream_response_ended_at_headers,
            }),
        }
    })
}

/// Builds the native record for a breakpoint-generated reply before response hooks.
pub fn breakpoint_local_response_record_kind(
    status: u16,
    headers: &[CapturedHeader],
    body_length: Option<u64>,
) -> CaptureRecordKind {
    CaptureRecordKind::Unknown {
        kind: BREAKPOINT_LOCAL_RESPONSE_KIND.into(),
        payload: serde_json::json!({
            "version": 1,
            "status": status,
            "headers": headers,
            "bodyLength": body_length,
        }),
    }
}

/// Converts one redacted event and any accompanying breakpoint evidence into native records.
/// Use [`CaptureBodyRetention::records_from_observer`] for cumulative request limits.
pub fn records_from_observer(
    event: &ObserverEvent,
    policy: &CapturePolicy,
) -> impl Iterator<Item = CaptureRecord> {
    records_with_limit(event, policy, initial_limit(event, policy))
}

fn initial_limit(event: &ObserverEvent, policy: &CapturePolicy) -> usize {
    if let ObserverEventKind::BodyChunk(chunk) = &event.kind
        && matches!(
            chunk.boundary,
            ExchangeBoundary::ClientRequest | ExchangeBoundary::UpstreamRequest
        )
        && let Some(limit) = policy.request_body_limit
    {
        return usize::try_from(limit).unwrap_or(usize::MAX);
    }
    usize::MAX
}

fn records_with_limit(
    event: &ObserverEvent,
    policy: &CapturePolicy,
    limit: usize,
) -> impl Iterator<Item = CaptureRecord> + use<> {
    let evidence = match &event.kind {
        ObserverEventKind::ExchangeStarted { metadata } => {
            message_admission_record_kind(metadata.client_body_length, false)
        }
        ObserverEventKind::ResponseHeadObserved {
            boundary: ExchangeBoundary::UpstreamResponse,
            ended_at_headers: true,
            ..
        } => message_admission_record_kind(None, true),
        ObserverEventKind::HookEffect(effect) => {
            BreakpointPreviewEffects::from_effect(effect).record_kind()
        }
        _ => None,
    };
    record_with_limit(event, policy, limit)
        .into_iter()
        .chain(evidence.map(|kind| CaptureRecord {
            exchange_id: event.exchange_id.0,
            sequence: event.sequence,
            kind,
        }))
}

/// Converts one already-redacted core observer event into its primary durable record.
/// Use [`CaptureBodyRetention::records_from_observer`] for cumulative request limits.
pub fn record_from_observer(
    event: &ObserverEvent,
    policy: &CapturePolicy,
) -> Option<CaptureRecord> {
    record_with_limit(event, policy, initial_limit(event, policy))
}

#[allow(clippy::too_many_lines)]
fn record_with_limit(
    event: &ObserverEvent,
    policy: &CapturePolicy,
    limit: usize,
) -> Option<CaptureRecord> {
    let request_headers =
        |headers: &HeaderBlock| captured_headers(headers, &policy.request_header_names);
    let response_headers =
        |headers: &HeaderBlock| captured_headers(headers, &policy.response_header_names);
    let kind = match &event.kind {
        ObserverEventKind::StreamMessage(message) => {
            let message = if policy.retain_body_samples {
                message.clone()
            } else {
                transmog_core::stream::StreamMessage {
                    sender: message.sender.clone(),
                    kind: message.kind.clone(),
                    truncated: message.truncated
                        || message.byte_count != 0
                        || message.raw.is_some()
                        || !message.payload.is_empty(),
                    payload: Vec::new().into(),
                    raw: None,
                    event: None,
                    event_id: None,
                    ..*message
                }
            };
            CaptureRecordKind::StreamMessage(message)
        }
        ObserverEventKind::StreamState(state) => CaptureRecordKind::StreamState(state.clone()),
        ObserverEventKind::Performance(evidence) => {
            CaptureRecordKind::Performance(evidence.clone())
        }
        ObserverEventKind::ExchangeStarted { metadata } => CaptureRecordKind::ExchangeStarted {
            client_addr: metadata.client_addr.to_string(),
            client_identity: metadata.client_identity.clone(),
            listener_addr: metadata.listener_addr.to_string(),
            authority: metadata.original_target.as_target().authority.clone(),
            started_unix_nanos: unix_nanos(metadata.started_at),
        },
        ObserverEventKind::RequestHeadObserved { boundary, head } => {
            CaptureRecordKind::RequestHead {
                boundary: *boundary,
                method: head.method.clone(),
                target: recorded_request_target(&head.target),
                headers: request_headers(&head.headers),
            }
        }
        ObserverEventKind::ResponseHeadObserved { boundary, head, .. } => {
            CaptureRecordKind::ResponseHead {
                boundary: *boundary,
                status: head.status,
                headers: response_headers(&head.headers),
            }
        }
        ObserverEventKind::BreakpointLocalResponse(response) => {
            breakpoint_local_response_record_kind(
                response.head.status,
                &response_headers(&response.head.headers),
                response.body_length,
            )
        }
        ObserverEventKind::HookEffect(effect) => CaptureRecordKind::HookEffect {
            hook_id: effect.interceptor.id.as_str().to_owned(),
            hook_name: effect.interceptor.name.to_string(),
            phase: hook_phase(effect.phase).to_owned(),
            action: recorded_hook_action(effect).to_owned(),
            changed: effect.changed,
            chain_position: effect.interceptor.chain_position,
            effect_sequence: effect.sequence,
            header_edit: transmog_core::intercept::HeaderEditSnapshot::from_action(&effect.action),
            script_report: match &effect.action {
                HookEffectAction::ScriptReport(report) if !report.annotations.is_empty() => {
                    Some(transmog_core::intercept::ScriptReport {
                        execution: None,
                        details_omitted: false,
                        logs: Vec::new(),
                        exception: None,
                        annotations: report.annotations.clone(),
                        diagnostics: Vec::new(),
                    })
                }
                _ => None,
            },
            body_edit: compatible_body_edit_report(effect).cloned().map(Box::new),
            response_snapshot: match &effect.action {
                HookEffectAction::Respond { snapshot, .. } => snapshot.clone(),
                _ => None,
            },
        },
        ObserverEventKind::BodyChunk(chunk) => {
            let bytes = chunk
                .sample
                .as_ref()
                .filter(|_| policy.retain_body_samples)
                .map(|sample| sample[..sample.len().min(limit)].to_vec());
            CaptureRecordKind::BodySegment {
                boundary: chunk.boundary,
                byte_count: chunk.byte_count,
                truncated: chunk.truncated || bytes.as_ref().map_or(0, Vec::len) < chunk.byte_count,
                bytes,
            }
        }
        ObserverEventKind::BodyTrailers(trailers) => CaptureRecordKind::Trailers {
            boundary: trailers.boundary,
            headers: if matches!(
                trailers.boundary,
                ExchangeBoundary::ClientRequest | ExchangeBoundary::UpstreamRequest
            ) {
                request_headers(&trailers.trailers)
            } else {
                response_headers(&trailers.trailers)
            },
        },
        ObserverEventKind::BodyCompleted {
            boundary: completed_boundary,
        } => CaptureRecordKind::Unknown {
            kind: "body-completed".into(),
            payload: serde_json::json!({"boundary": boundary(*completed_boundary)}),
        },
        ObserverEventKind::RouteSelected { policy_id, reason } => {
            CaptureRecordKind::RouteSelected {
                policy_id: policy_id.to_string(),
                reason: reason.to_string(),
            }
        }
        ObserverEventKind::RouteAttempt(attempt) => CaptureRecordKind::RouteAttempt {
            protocol: format!("{:?}", attempt.protocol),
            outcome: attempt.outcome.to_string(),
        },
        ObserverEventKind::Completed(_) => CaptureRecordKind::Completed,
        ObserverEventKind::Failed(failure) => CaptureRecordKind::Failed {
            category: failure.kind.category().into(),
            message: failure.message.clone(),
        },
        ObserverEventKind::HookInitializationSkipped(diagnostic) => {
            CaptureRecordKind::HookInitializationSkipped {
                name: diagnostic.name.to_string(),
                message: diagnostic.message.clone(),
            }
        }
        ObserverEventKind::RequestHeadFinalized(_)
        | ObserverEventKind::ResponseHeadFinalized(_) => {
            return None;
        }
    };
    Some(CaptureRecord {
        sequence: event.sequence,
        exchange_id: event.exchange_id.0,
        kind,
    })
}

/// Constructs an explicit observer-delivery loss marker.
pub fn loss_record(
    exchange_id: u128,
    first_missing_sequence: u64,
    count: u64,
    reason: impl Into<String>,
) -> CaptureRecord {
    CaptureRecord {
        sequence: first_missing_sequence,
        exchange_id,
        kind: CaptureRecordKind::Loss {
            first_missing_sequence,
            count,
            reason: reason.into(),
        },
    }
}

fn captured_headers(headers: &HeaderBlock, redacted: &BTreeSet<String>) -> Vec<CapturedHeader> {
    headers
        .iter()
        .map(|field| CapturedHeader {
            name: field.name().to_vec(),
            original_value_bytes: field.original_value_bytes(),
            value: (!field.is_redacted() && !redacted.iter().any(|name| field.name_eq(name)))
                .then(|| field.value().to_vec()),
        })
        .collect()
}

/// Native record suffix distinguishing an asterisk target from a URI authority.
pub const ASTERISK_TARGET_SUFFIX: &str = "/#transmog-asterisk-target";

/// Serializes a request target for a native capture record.
pub fn recorded_request_target(target: &transmog_core::Target) -> String {
    if target.path == "*" && target.query.is_none() {
        return format!(
            "{}://{}{ASTERISK_TARGET_SUFFIX}",
            target.scheme, target.authority
        );
    }
    let mut value = format!("{}://{}{}", target.scheme, target.authority, target.path);
    if let Some(query) = &target.query {
        value.push('?');
        value.push_str(query);
    }
    value
}

fn unix_nanos(value: SystemTime) -> u128 {
    value
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

const fn boundary(value: ExchangeBoundary) -> &'static str {
    match value {
        ExchangeBoundary::ClientRequest => "client-request",
        ExchangeBoundary::UpstreamRequest => "upstream-request",
        ExchangeBoundary::UpstreamResponse => "upstream-response",
        ExchangeBoundary::ClientResponse => "client-response",
    }
}

fn parse_boundary(value: &str) -> Result<ExchangeBoundary, CaptureError> {
    match value {
        "client-request" => Ok(ExchangeBoundary::ClientRequest),
        "upstream-request" => Ok(ExchangeBoundary::UpstreamRequest),
        "upstream-response" => Ok(ExchangeBoundary::UpstreamResponse),
        "client-response" => Ok(ExchangeBoundary::ClientResponse),
        _ => Err(CaptureError::MalformedRecord("unknown boundary")),
    }
}

const fn hook_phase(value: HookPhase) -> &'static str {
    match value {
        HookPhase::RequestHead => "request-head",
        HookPhase::RequestBody => "request-body",
        HookPhase::ResponseHead => "response-head",
        HookPhase::ResponseBody => "response-body",
        HookPhase::Completed => "completed",
        HookPhase::Failed => "failed",
    }
}

const fn hook_action(value: &HookEffectAction) -> &'static str {
    match value {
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

const fn recorded_hook_action(effect: &HookEffect) -> &'static str {
    if matches!(effect.phase, HookPhase::RequestBody) {
        return match &effect.action {
            HookEffectAction::BodyPlan {
                kind: BodyPlanKind::Buffer,
                ..
            } => "body-plan-buffer",
            HookEffectAction::BodyPlan { .. } => "body-plan-change",
            HookEffectAction::BodyEdit(_) if effect.changed => "request-body-edit-changed",
            HookEffectAction::BodyEdit(_) => "request-body-edit-unchanged",
            action => hook_action(action),
        };
    }
    hook_action(&effect.action)
}

fn json<T: Serialize>(value: T) -> Result<Value, CaptureError> {
    Ok(serde_json::to_value(value)?)
}

fn decode<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, CaptureError> {
    Ok(serde_json::from_value(value)?)
}

#[allow(clippy::too_many_lines)]
fn store(record: &CaptureRecord) -> Result<StoredRecord, CaptureError> {
    let (kind, payload) = match &record.kind {
        CaptureRecordKind::StreamState(state) => ("stream-state", serde_json::to_value(state)?),
        CaptureRecordKind::StreamMessage(message) => {
            ("stream-message", serde_json::to_value(message)?)
        }
        CaptureRecordKind::Performance(evidence) => {
            ("performance", serde_json::to_value(evidence)?)
        }
        CaptureRecordKind::ExchangeStarted {
            client_addr,
            client_identity,
            listener_addr,
            authority,
            started_unix_nanos,
        } => (
            "exchange-started",
            json(StartedPayload {
                client_addr: client_addr.clone(),
                client_identity: client_identity.clone(),
                listener_addr: listener_addr.clone(),
                authority: authority.clone(),
                started_unix_nanos: *started_unix_nanos,
            })?,
        ),
        CaptureRecordKind::RequestHead {
            boundary: edge,
            method,
            target,
            headers,
        } => (
            "request-head",
            json(RequestHeadPayload {
                boundary: boundary(*edge).to_owned(),
                method,
                target,
                headers: header_encoding::native_fields(headers)?,
            })?,
        ),
        CaptureRecordKind::ResponseHead {
            boundary: edge,
            status,
            headers,
        } => (
            "response-head",
            json(ResponseHeadPayload {
                boundary: boundary(*edge).to_owned(),
                status: *status,
                headers: header_encoding::native_fields(headers)?,
            })?,
        ),
        CaptureRecordKind::BodySegment {
            boundary: edge,
            byte_count,
            bytes,
            truncated,
        } => (
            "body-segment",
            json(BodyPayload {
                boundary: boundary(*edge).to_owned(),
                byte_count: *byte_count,
                bytes: bytes.clone(),
                truncated: *truncated,
            })?,
        ),
        CaptureRecordKind::Trailers {
            boundary: edge,
            headers,
        } => (
            "trailers",
            json(TrailersPayload {
                boundary: boundary(*edge).to_owned(),
                headers: header_encoding::native_fields(headers)?,
            })?,
        ),
        CaptureRecordKind::HookEffect {
            hook_id,
            hook_name,
            phase,
            action,
            changed,
            chain_position,
            effect_sequence,
            header_edit,
            body_edit,
            script_report,
            response_snapshot,
        } => (
            "hook-effect",
            json(HookPayload {
                hook_id: hook_id.clone(),
                hook_name: hook_name.clone(),
                phase: phase.clone(),
                action: action.clone(),
                changed: *changed,
                chain_position: *chain_position,
                effect_sequence: *effect_sequence,
                header_edit: header_edit.clone(),
                body_edit: body_edit.clone(),
                script_report: script_report.clone(),
                response_snapshot: response_snapshot.clone(),
            })?,
        ),
        CaptureRecordKind::RouteSelected { policy_id, reason } => (
            "route-selected",
            json(RoutePayload {
                policy_id: policy_id.clone(),
                reason: reason.clone(),
            })?,
        ),
        CaptureRecordKind::RouteAttempt { protocol, outcome } => (
            "route-attempt",
            json(AttemptPayload {
                protocol: protocol.clone(),
                outcome: outcome.clone(),
            })?,
        ),
        CaptureRecordKind::Loss {
            first_missing_sequence,
            count,
            reason,
        } => (
            "loss",
            json(LossPayload {
                first_missing_sequence: *first_missing_sequence,
                count: *count,
                reason: reason.clone(),
            })?,
        ),
        CaptureRecordKind::Completed => ("completed", Value::Null),
        CaptureRecordKind::Failed { category, message } => (
            "failed",
            json(FailurePayload {
                category: category.clone(),
                message: message.clone(),
            })?,
        ),
        CaptureRecordKind::HookInitializationSkipped { name, message } => (
            "hook-initialization-skipped",
            json(SkippedPayload {
                name: name.clone(),
                message: message.clone(),
            })?,
        ),
        CaptureRecordKind::Seal { record_count } => (
            "seal",
            json(SealPayload {
                record_count: *record_count,
            })?,
        ),
        CaptureRecordKind::Unknown { kind, payload } => (kind.as_str(), payload.clone()),
    };
    Ok(envelope(record, kind, payload))
}

#[allow(clippy::too_many_lines)]
fn load(record: StoredRecord) -> Result<CaptureRecord, CaptureError> {
    if record.kind == support::MARKER_KIND
        && (record.exchange_id != 0
            || record.sequence != 0
            || support::parse_marker(record.payload.clone()).is_err())
    {
        return Err(CaptureError::MalformedRecord(
            "invalid incident marker or scope",
        ));
    }

    if record.stream_id.is_some() {
        return Err(CaptureError::MalformedRecord("unresolved stream ID"));
    }
    if record.revision != CAPTURE_FORMAT_REVISION {
        return Err(CaptureError::UnsupportedRevision(record.revision));
    }
    let kind = match record.kind.as_str() {
        "stream-state" => CaptureRecordKind::StreamState(decode(record.payload)?),
        "stream-message" => CaptureRecordKind::StreamMessage(decode(record.payload)?),
        "performance" => CaptureRecordKind::Performance(decode(record.payload)?),
        "exchange-started" => {
            let value: StartedPayload = decode(record.payload)?;
            CaptureRecordKind::ExchangeStarted {
                client_addr: value.client_addr,
                client_identity: value.client_identity,
                listener_addr: value.listener_addr,
                authority: value.authority,
                started_unix_nanos: value.started_unix_nanos,
            }
        }
        "request-head" => {
            let value: RequestHeadPayload = decode(record.payload)?;
            CaptureRecordKind::RequestHead {
                boundary: parse_boundary(&value.boundary)?,
                method: value.method,
                target: value.target,
                headers: value.headers.into_decoded(u32::MAX as usize)?,
            }
        }
        "response-head" => {
            let value: ResponseHeadPayload = decode(record.payload)?;
            CaptureRecordKind::ResponseHead {
                boundary: parse_boundary(&value.boundary)?,
                status: value.status,
                headers: value.headers.into_decoded(u32::MAX as usize)?,
            }
        }
        "body-segment" => {
            let value: BodyPayload = decode(record.payload)?;
            CaptureRecordKind::BodySegment {
                boundary: parse_boundary(&value.boundary)?,
                byte_count: value.byte_count,
                bytes: value.bytes,
                truncated: value.truncated,
            }
        }
        "trailers" => {
            let value: TrailersPayload = decode(record.payload)?;
            CaptureRecordKind::Trailers {
                boundary: parse_boundary(&value.boundary)?,
                headers: value.headers.into_decoded(u32::MAX as usize)?,
            }
        }
        "hook-effect" => {
            let value: HookPayload = decode(record.payload)?;
            CaptureRecordKind::HookEffect {
                hook_id: value.hook_id,
                hook_name: value.hook_name,
                phase: value.phase,
                action: value.action,
                changed: value.changed,
                chain_position: value.chain_position,
                effect_sequence: value.effect_sequence,
                header_edit: value.header_edit,
                body_edit: value.body_edit,
                script_report: value.script_report,
                response_snapshot: value.response_snapshot,
            }
        }
        "route-selected" => {
            let value: RoutePayload = decode(record.payload)?;
            CaptureRecordKind::RouteSelected {
                policy_id: value.policy_id,
                reason: value.reason,
            }
        }
        "route-attempt" => {
            let value: AttemptPayload = decode(record.payload)?;
            CaptureRecordKind::RouteAttempt {
                protocol: value.protocol,
                outcome: value.outcome,
            }
        }
        "loss" => {
            let value: LossPayload = decode(record.payload)?;
            CaptureRecordKind::Loss {
                first_missing_sequence: value.first_missing_sequence,
                count: value.count,
                reason: value.reason,
            }
        }
        "completed" => CaptureRecordKind::Completed,
        "failed" => {
            let value: FailurePayload = decode(record.payload)?;
            CaptureRecordKind::Failed {
                category: value.category,
                message: value.message,
            }
        }
        "hook-initialization-skipped" => {
            let value: SkippedPayload = decode(record.payload)?;
            CaptureRecordKind::HookInitializationSkipped {
                name: value.name,
                message: value.message,
            }
        }
        "seal" => {
            let value: SealPayload = decode(record.payload)?;
            CaptureRecordKind::Seal {
                record_count: value.record_count,
            }
        }
        _ => CaptureRecordKind::Unknown {
            kind: record.kind,
            payload: record.payload,
        },
    };
    Ok(CaptureRecord {
        sequence: record.sequence,
        exchange_id: record.exchange_id,
        kind,
    })
}

fn read_until_eof<R: Read>(input: &mut R, destination: &mut [u8]) -> io::Result<usize> {
    let mut offset = 0;
    while offset < destination.len() {
        match input.read(&mut destination[offset..])? {
            0 => break,
            count => offset += count,
        }
    }
    Ok(offset)
}

/// Native capture failure.
#[derive(Debug, Error)]
pub enum CaptureError {
    /// Encrypted capture needs an explicitly supplied transient password.
    #[error("This capture requires a password")]
    PasswordRequired,
    /// Header key check failed before any traffic was published.
    #[error("The capture password is incorrect or its encrypted header is damaged")]
    InvalidPassword,
    /// Cipher, KDF or compression parameters are not supported.
    #[error("The capture uses an unsupported encoding or encryption algorithm")]
    UnsupportedEncoding,
    /// Authenticated ciphertext or frame ordering changed.
    #[error("The capture failed authentication")]
    AuthenticationFailed,
    /// Redacted cryptographic failure.
    #[error("Capture cryptography failed: {0}")]
    Crypto(&'static str),
    /// Limits were zero or internally inconsistent.
    #[error("capture limits are invalid")]
    InvalidLimits,
    /// Preamble was incomplete.
    #[error("capture preamble is truncated")]
    TruncatedPreamble,
    /// Magic or revision marker was not recognized.
    #[error("capture magic is invalid")]
    InvalidMagic,
    /// Payload exceeded the configured record bound.
    #[error("capture record contains {actual} bytes, exceeding limit {limit}")]
    RecordTooLarge {
        /// Actual bytes.
        actual: usize,
        /// Configured bound.
        limit: usize,
    },
    /// Artifact quota would be exceeded.
    #[error("capture artifact quota exceeded")]
    QuotaExceeded,
    /// Recovery record count would exceed its finite bound.
    #[error("capture record-count limit exceeded")]
    RecordCountExceeded,
    /// A complete record failed its checksum.
    #[error("capture record {record_index} failed its checksum")]
    ChecksumMismatch {
        /// Zero-based record index.
        record_index: usize,
    },
    /// Record used an unsupported schema revision.
    #[error("capture revision {0} is not supported")]
    UnsupportedRevision(u32),
    /// Known record payload was structurally invalid.
    #[error("malformed capture record: {0}")]
    MalformedRecord(&'static str),
    /// Artifact was already sealed.
    #[error("capture artifact is already sealed")]
    AlreadySealed,
    /// Underlying stream failed.
    #[error("capture I/O failed: {0}")]
    Io(#[from] io::Error),
    /// Record JSON failed.
    #[error("capture serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

fn check_stream_length(retained: usize, observed: u64) -> Result<(), CaptureError> {
    if retained as u64 > observed {
        return Err(CaptureError::MalformedRecord(
            "retained stream payload exceeds observed length",
        ));
    }
    Ok(())
}

// A four-byte prefix separates decoded payload from the optional original SSE block.
fn split_stream_content(
    message: &transmog_core::stream::StreamMessage,
) -> Result<(transmog_core::stream::StreamMessage, Vec<u8>), CaptureError> {
    // Validate the format bound before allocating a second copy of the content.
    let size = message
        .payload
        .len()
        .checked_add(4)
        .and_then(|len| len.checked_add(message.raw.as_ref().map_or(0, String::len)))
        .filter(|len| u32::try_from(*len).is_ok())
        .ok_or(CaptureError::QuotaExceeded)?;
    let mut bytes = Vec::with_capacity(size);
    // The four-byte prefix leaves u32::MAX unavailable as a payload length.
    // Reserve it to distinguish present, empty SSE field text from absence.
    let length = if message.raw.as_deref() == Some("") {
        u32::MAX
    } else {
        u32::try_from(message.payload.len()).map_err(|_| CaptureError::QuotaExceeded)?
    };
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&message.payload);
    if let Some(raw) = &message.raw {
        bytes.extend_from_slice(raw.as_bytes());
    }
    // Avoid cloning large SSE field text just to remove it from the index.
    let metadata = transmog_core::stream::StreamMessage {
        payload: Vec::new().into(),
        raw: None,
        sender: message.sender.clone(),
        kind: message.kind.clone(),
        event: message.event.clone(),
        event_id: message.event_id.clone(),
        ..*message
    };
    Ok((metadata, bytes))
}
// Return the end of the payload and whether an empty raw field was present.
fn stream_layout(bytes: &[u8], observed: u64) -> Result<(usize, bool), CaptureError> {
    let (prefix, remaining) = bytes
        .split_first_chunk::<4>()
        .ok_or(CaptureError::InvalidMagic)?;
    stream_layout_from_prefix(*prefix, remaining.len(), observed)
}

fn stream_layout_from_prefix(
    prefix: [u8; 4],
    remaining: usize,
    observed: u64,
) -> Result<(usize, bool), CaptureError> {
    let length = u32::from_le_bytes(prefix);
    let empty_raw = length == u32::MAX;
    let retained = if empty_raw {
        remaining
    } else {
        length as usize
    };
    if retained > remaining {
        return Err(CaptureError::InvalidMagic);
    }
    check_stream_length(retained, observed)?;
    Ok((4 + retained, empty_raw))
}

fn restore_content(kind: &mut CaptureRecordKind, mut bytes: Vec<u8>) -> Result<(), CaptureError> {
    match kind {
        CaptureRecordKind::BodySegment { bytes: target, .. } => *target = Some(bytes),
        CaptureRecordKind::StreamMessage(message) => {
            let (end, empty_raw) = stream_layout(&bytes, message.byte_count)?;
            // Keep the larger field in the decoded allocation. Copy only the smaller
            // field and release spare capacity before handing the message to a caller.
            if bytes.len() - end <= end - 4 {
                message.raw = if end == bytes.len() {
                    empty_raw.then(String::new)
                } else {
                    let raw = std::str::from_utf8(&bytes[end..])
                        .map_err(|_| CaptureError::InvalidMagic)?
                        .to_owned();
                    bytes.truncate(end);
                    bytes.shrink_to_fit();
                    Some(raw)
                };
                message.payload = bytes.into();
                message.payload = message.payload.slice(4..);
            } else {
                message.payload = bytes[4..end].to_vec().into();
                bytes.drain(..end);
                bytes.shrink_to_fit();
                message.raw =
                    Some(String::from_utf8(bytes).map_err(|_| CaptureError::InvalidMagic)?);
            }
        }
        _ => return Err(CaptureError::InvalidMagic),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    fn recover_scratch<R: std::io::Read>(
        input: R,
        limits: super::CaptureLimits,
    ) -> Result<super::RecoveredCapture, super::CaptureError> {
        let mut reader = super::ScratchReader::new(input, limits)?;
        let mut records = Vec::new();
        while let Some(frame) = reader.read_next()? {
            records.push(frame.record);
        }
        Ok(super::RecoveredCapture {
            records,
            valid_bytes: reader.valid_bytes(),
            sealed: reader.sealed(),
            truncated_tail: reader.truncated_tail(),
        })
    }

    use std::io::Cursor;

    use transmog_core::{
        HeaderField, HttpLegVersion, RequestHead, Target, intercept::ExchangeId,
        observe::ObserverEventKind,
    };

    use super::*;

    #[test]
    fn initial_revision_is_retained_and_performance_round_trips() {
        let initial = store(&completed(3)).unwrap();
        assert_eq!(initial.revision, 1);
        assert_eq!(load(initial).unwrap(), completed(3));
        for revision in [0, 2, 4, 5, u32::MAX] {
            let mut unsupported = store(&completed(3)).unwrap();
            unsupported.revision = revision;
            assert!(matches!(
                load(unsupported),
                Err(CaptureError::UnsupportedRevision(_))
            ));
        }
        let evidence = transmog_core::performance::PerformanceEvidence {
            points: vec![transmog_core::performance::TimingPoint {
                milestone: transmog_core::performance::Milestone::ClientConnected,
                unix_millis: 1_800_000_000_000,
                offset_micros: -123,
            }],
            ..Default::default()
        };
        let record = CaptureRecord {
            sequence: 1,
            exchange_id: 7,
            kind: CaptureRecordKind::Performance(evidence),
        };
        let recovered = recover_scratch(
            Cursor::new(artifact(std::slice::from_ref(&record), true)),
            CaptureLimits::default(),
        )
        .unwrap();
        assert_eq!(recovered.records[0], record);
        assert!(recovered.sealed);
    }

    fn completed(sequence: u64) -> CaptureRecord {
        CaptureRecord {
            sequence,
            exchange_id: 7,
            kind: CaptureRecordKind::Completed,
        }
    }

    fn artifact(records: &[CaptureRecord], seal: bool) -> Vec<u8> {
        let mut writer = ScratchWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
        for record in records {
            writer.append(record).unwrap();
        }
        if seal {
            writer.seal().unwrap();
        }
        writer.into_inner()
    }

    #[test]
    fn streaming_offsets_can_reread_exact_frames_and_reject_changes() {
        let bytes = artifact(&[completed(1), completed(2)], true);
        let mut reader = ScratchReader::new(Cursor::new(&bytes), CaptureLimits::default()).unwrap();
        let first = reader.read_next().unwrap().unwrap();
        let second = reader.read_next().unwrap().unwrap();
        assert_eq!(second.offset, first.offset + first.frame_bytes);
        let mut cursor = Cursor::new(&bytes);
        cursor.set_position(second.offset);
        assert_eq!(
            read_scratch_frame_with_codec(
                cursor,
                second.frame_bytes,
                CaptureLimits::default(),
                &second.codec,
                second.index
            )
            .unwrap(),
            completed(2)
        );
        let mut changed = bytes.clone();
        let last = usize::try_from(second.offset + second.frame_bytes - 1).unwrap();
        changed[last] ^= 255;
        let mut cursor = Cursor::new(changed);
        cursor.set_position(second.offset);
        assert!(
            read_scratch_frame_with_codec(
                cursor,
                second.frame_bytes,
                CaptureLimits::default(),
                &second.codec,
                second.index
            )
            .is_err()
        );
        reader.read_next().unwrap().unwrap();
        assert!(reader.sealed());
        assert!(reader.read_next().unwrap().is_none());
        let mut partial = bytes;
        partial.extend_from_slice(&[1, 2, 3]);
        let recovered = recover_scratch(Cursor::new(partial), CaptureLimits::default()).unwrap();
        assert!(recovered.truncated_tail);
        assert!(!recovered.sealed);
    }

    struct ShortWriter {
        bytes: Vec<u8>,
        quantum: usize,
    }

    impl Write for ShortWriter {
        fn write(&mut self, input: &[u8]) -> io::Result<usize> {
            let count = input.len().min(self.quantum);
            self.bytes.extend_from_slice(&input[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn arbitrary_short_writes_round_trip_and_seal() {
        let output = ShortWriter {
            bytes: Vec::new(),
            quantum: 1,
        };
        let mut writer = ScratchWriter::new(output, CaptureLimits::default()).unwrap();
        writer.append(&completed(1)).unwrap();
        writer.seal().unwrap();
        assert_eq!(
            writer.append(&completed(2)).unwrap_err().to_string(),
            "capture artifact is already sealed"
        );
        let recovered = recover_scratch(
            Cursor::new(writer.into_inner().bytes),
            CaptureLimits::default(),
        )
        .unwrap();
        assert!(recovered.sealed);
        assert!(!recovered.truncated_tail);
        assert_eq!(recovered.records.len(), 2);
    }

    #[test]
    fn every_truncated_tail_recovers_only_a_valid_prefix() {
        let bytes = artifact(&[completed(1), completed(2)], true);
        let preamble = usize::try_from(
            ScratchReader::new(Cursor::new(&bytes), CaptureLimits::default())
                .unwrap()
                .valid_bytes(),
        )
        .unwrap();
        for length in preamble..bytes.len() {
            let recovered = recover_scratch(&bytes[..length], CaptureLimits::default()).unwrap();
            assert!(recovered.valid_bytes <= length as u64);
            assert!(!recovered.sealed);
            if length > preamble {
                assert!(recovered.truncated_tail || recovered.valid_bytes == length as u64);
            }
        }
    }

    #[test]
    fn default_writer_crosses_four_gib_without_a_file_ceiling() {
        let mut writer = ScratchWriter::new(std::io::sink(), CaptureLimits::default()).unwrap();
        // Resume accounting just before the former ceiling without allocating a multi-GiB fixture.
        writer.bytes_written = 4 * 1024 * 1024 * 1024 - 1;
        writer.append(&completed(1)).unwrap();
        writer.seal().unwrap();
        assert!(writer.bytes_written() > 4 * 1024 * 1024 * 1024);
    }

    #[test]
    fn corruption_quota_and_record_bounds_fail_closed() {
        let mut bytes = artifact(&[completed(1)], false);
        *bytes.last_mut().unwrap() ^= 0x80;
        assert!(matches!(
            recover_scratch(&bytes[..], CaptureLimits::default()),
            Err(CaptureError::ChecksumMismatch { record_index: 0 })
        ));

        let mut writer = ScratchWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
        writer.limits.max_file_bytes = writer.bytes_written() + 1;
        assert!(matches!(
            writer.append(&completed(1)),
            Err(CaptureError::QuotaExceeded)
        ));
    }

    #[test]
    fn unknown_records_are_preserved() {
        let record = CaptureRecord {
            sequence: 1,
            exchange_id: 4,
            kind: CaptureRecordKind::Unknown {
                kind: "future-kind".to_owned(),
                payload: serde_json::json!({"future": true}),
            },
        };
        let recovered = recover_scratch(
            &artifact(std::slice::from_ref(&record), false)[..],
            CaptureLimits::default(),
        )
        .unwrap();
        assert_eq!(recovered.records, vec![record]);
    }

    #[test]
    fn recorded_request_body_evidence_keeps_known_no_ops_and_hook_order() {
        use transmog_core::intercept::{BodyRepresentation, InterceptorId, InterceptorIdentity};

        let record = |id, position, action, changed| {
            record_from_observer(
                &ObserverEvent {
                    exchange_id: ExchangeId(7),
                    sequence: 1,
                    kind: ObserverEventKind::HookEffect(HookEffect {
                        sequence: 1,
                        interceptor: InterceptorIdentity {
                            id: InterceptorId::new(id),
                            name: "Fixture".into(),
                            chain_position: position,
                        },
                        phase: HookPhase::RequestBody,
                        action,
                        changed,
                    }),
                },
                &CapturePolicy::default(),
            )
            .unwrap()
            .kind
        };
        let plan = |kind| HookEffectAction::BodyPlan {
            kind,
            representation: BodyRepresentation::Neutral,
            buffer_limit: None,
            replacement_bytes: None,
        };
        let mut evidence = BreakpointRequestBodyEvidence::default();
        evidence.observe(&record("after", 2, plan(BodyPlanKind::Replace), true));
        evidence.observe(&record(
            INTERACTIVE_CONTROL_HOOK_ID,
            1,
            plan(BodyPlanKind::Buffer),
            true,
        ));
        assert!(!evidence.changed());
        evidence.observe(&record("before", 0, plan(BodyPlanKind::Buffer), true));
        assert!(evidence.changed());
        let report = record(
            "before",
            0,
            HookEffectAction::BodyEdit(BodyEditReport {
                outcome: "unchanged".into(),
                matches: None,
                replacements: 0,
                before_bytes: None,
                after_bytes: None,
                before_sha256: None,
                after_sha256: None,
            }),
            false,
        );
        assert!(matches!(
            report,
            CaptureRecordKind::HookEffect {
                body_edit: None,
                ..
            }
        ));
        evidence.observe(&report);
        assert!(!evidence.changed());
    }

    #[test]
    fn explicit_loss_records_are_durable() {
        let record = loss_record(9, 10, 3, "observer-queue-saturated");
        let recovered = recover_scratch(
            &artifact(std::slice::from_ref(&record), false)[..],
            CaptureLimits::default(),
        )
        .unwrap();
        assert_eq!(recovered.records, vec![record]);
    }

    #[test]
    fn caller_process_identity_round_trips_in_streaming_capture() {
        let record = CaptureRecord {
            sequence: 1,
            exchange_id: 7,
            kind: CaptureRecordKind::ExchangeStarted {
                client_addr: "127.0.0.1:50000".to_owned(),
                client_identity: ClientIdentity::LocalProcess {
                    pid: 4242,
                    name: Some("browser.exe".to_owned()),
                },
                listener_addr: "127.0.0.1:8080".to_owned(),
                authority: "example.test".to_owned(),
                started_unix_nanos: 10,
            },
        };
        let recovered = recover_scratch(
            &artifact(std::slice::from_ref(&record), false)[..],
            CaptureLimits::default(),
        )
        .unwrap();
        assert_eq!(recovered.records, vec![record]);
    }

    #[test]
    fn observer_conversion_redacts_again_and_ignores_nonfinalized_heads() {
        let mut headers = HeaderBlock::new();
        headers.push(HeaderField::try_new("authorization", b"secret".to_vec()).unwrap());
        headers.push(HeaderField::try_new("x-visible", b"yes".to_vec()).unwrap());
        let head = RequestHead {
            method: "GET".to_owned(),
            target: Target {
                scheme: "https".to_owned(),
                authority: "example.test".to_owned(),
                host: "example.test".to_owned(),
                port: 443,
                path: "/".to_owned(),
                query: None,
            },
            headers,
            source_version: HttpLegVersion::Http2,
        };
        let event = ObserverEvent {
            exchange_id: ExchangeId(7),
            sequence: 2,
            kind: ObserverEventKind::RequestHeadObserved {
                boundary: ExchangeBoundary::ClientRequest,
                head: head.clone(),
            },
        };
        let record = record_from_observer(&event, &CapturePolicy::default()).unwrap();
        let CaptureRecordKind::RequestHead { headers, .. } = record.kind else {
            panic!("expected request head");
        };
        assert!(
            headers
                .iter()
                .any(|field| { field.name == b"authorization" && field.value.is_none() })
        );
        assert!(headers.iter().any(|field| {
            field.name == b"x-visible" && field.value.as_deref() == Some(&b"yes"[..])
        }));

        let nonfinalized = ObserverEvent {
            exchange_id: ExchangeId(7),
            sequence: 3,
            kind: ObserverEventKind::RequestHeadFinalized(head),
        };
        assert!(record_from_observer(&nonfinalized, &CapturePolicy::default()).is_none());
    }

    #[test]
    fn body_completion_observation_survives_native_capture_encoding() {
        let event = ObserverEvent {
            exchange_id: ExchangeId(7),
            sequence: 1,
            kind: ObserverEventKind::BodyCompleted {
                boundary: ExchangeBoundary::ClientRequest,
            },
        };
        let record = record_from_observer(&event, &CapturePolicy::default()).unwrap();
        let mut writer = ScratchWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
        writer.append(&record).unwrap();
        writer.seal().unwrap();
        let saved = recover_scratch(&writer.into_inner()[..], CaptureLimits::default()).unwrap();
        assert_eq!(saved.records[0], record);
        assert!(
            matches!(&record.kind, CaptureRecordKind::Unknown { kind, payload }
            if kind == "body-completed" && payload["boundary"] == "client-request")
        );
    }

    #[test]
    fn large_body_frames_split_without_losing_bytes_counts_or_sequence() {
        let limits = CaptureLimits {
            max_record_bytes: 4096,
            ..CaptureLimits::default()
        };
        let bytes = vec![255; 32 * 1024];
        let record = CaptureRecord {
            exchange_id: 7,
            sequence: 2,
            kind: CaptureRecordKind::BodySegment {
                boundary: ExchangeBoundary::ClientRequest,
                byte_count: 50_000,
                bytes: Some(bytes.clone()),
                truncated: true,
            },
        };
        let mut writer = ScratchWriter::new(Vec::new(), limits).unwrap();
        writer.append(&record).unwrap();
        writer.seal().unwrap();
        let recovered = recover_scratch(&writer.into_inner()[..], limits).unwrap();
        assert!(recovered.sealed);
        let mut exact = Vec::new();
        let mut observed = 0;
        let mut parts = 0;
        for record in recovered.records {
            if let CaptureRecordKind::BodySegment {
                bytes: Some(bytes),
                byte_count,
                truncated,
                ..
            } = record.kind
            {
                assert_eq!(record.sequence, 2);
                assert!(truncated);
                exact.extend(bytes);
                observed += byte_count;
                parts += 1;
            }
        }
        assert!(parts > 1);
        assert_eq!(exact, bytes);
        assert_eq!(observed, 50_000);
        let limits = CaptureLimits {
            max_records: 2,
            ..limits
        };
        let mut writer = ScratchWriter::new(Vec::new(), limits).unwrap();
        writer.append(&completed(1)).unwrap();
        assert!(matches!(
            writer.append(&completed(2)),
            Err(CaptureError::RecordCountExceeded)
        ));
        writer.seal().unwrap();
        assert!(
            recover_scratch(&writer.into_inner()[..], limits)
                .unwrap()
                .sealed
        );
    }

    #[test]
    fn recording_redacts_all_sensitive_fields_on_both_legs() {
        use transmog_core::observe::ObservedBodyTrailers;
        let mut headers = HeaderBlock::new();
        for name in transmog_core::SENSITIVE_HEADER_NAMES {
            headers
                .push(HeaderField::try_new(name.to_ascii_uppercase(), b"secret".to_vec()).unwrap());
        }
        for boundary in [
            ExchangeBoundary::ClientRequest,
            ExchangeBoundary::UpstreamResponse,
        ] {
            let event = ObserverEvent {
                exchange_id: ExchangeId(7),
                sequence: 1,
                kind: ObserverEventKind::BodyTrailers(ObservedBodyTrailers {
                    boundary,
                    trailers: headers.clone(),
                }),
            };
            for redact in [true, false] {
                let policy = if redact {
                    CapturePolicy::default()
                } else {
                    CapturePolicy::default().retain_sensitive_headers()
                };
                let CaptureRecordKind::Trailers { headers, .. } =
                    record_from_observer(&event, &policy).unwrap().kind
                else {
                    panic!()
                };
                assert_eq!(headers.len(), transmog_core::SENSITIVE_HEADER_NAMES.len());
                for field in headers {
                    assert_eq!(field.value.is_none(), redact);
                    assert_eq!(field.original_value_bytes, Some(6));
                }
            }
        }
    }

    #[test]
    fn headers_only_reports_omitted_bytes_and_preserves_empty_counts() {
        use transmog_core::observe::ObservedBodyChunk;
        for size in [7, 0] {
            let event = ObserverEvent {
                exchange_id: ExchangeId(7),
                sequence: 1,
                kind: ObserverEventKind::BodyChunk(ObservedBodyChunk {
                    boundary: ExchangeBoundary::ClientResponse,
                    byte_count: size,
                    sample: Some(vec![1; size].into()),
                    truncated: false,
                }),
            };
            let CaptureRecordKind::BodySegment {
                bytes,
                truncated,
                byte_count,
                ..
            } = record_from_observer(&event, &CapturePolicy::default())
                .unwrap()
                .kind
            else {
                panic!()
            };
            assert_eq!(byte_count, size);
            assert!(bytes.is_none());
            assert_eq!(truncated, size > 0);
        }
    }

    #[test]
    fn headers_only_omits_stream_content_and_retains_observed_size() {
        let mut message =
            transmog_core::stream::StreamMessage::new("server", "event", vec![42; 5].into());
        message.event = Some("sensitive".into());
        message.event_id = Some("private".into());
        message.raw = Some("event: sensitive".into());
        let event = ObserverEvent {
            exchange_id: ExchangeId(7),
            sequence: 1,
            kind: ObserverEventKind::StreamMessage(message),
        };
        let CaptureRecordKind::StreamMessage(stored) =
            record_from_observer(&event, &CapturePolicy::default())
                .unwrap()
                .kind
        else {
            panic!()
        };
        assert!(stored.payload.is_empty());
        assert!(stored.event.is_none() && stored.event_id.is_none() && stored.raw.is_none());
        assert_eq!(stored.byte_count, 5);
        assert!(stored.truncated);
    }

    #[test]
    fn observer_clips_before_copy_and_stops_capped_requests_after_loss() {
        use transmog_core::observe::{
            ExchangeBoundary::{ClientRequest, ClientResponse, UpstreamRequest},
            ObservedBodyChunk,
        };
        let mut policy = CapturePolicy {
            retain_body_samples: true,
            request_body_limit: Some(5),
            ..CapturePolicy::default()
        };
        let mut retention = CaptureBodyRetention::default();
        let check = |retention: &mut CaptureBodyRetention,
                     policy: &CapturePolicy,
                     id,
                     boundary,
                     count,
                     sampled,
                     expected| {
            let event = ObserverEvent {
                exchange_id: ExchangeId(id),
                sequence: 1,
                kind: ObserverEventKind::BodyChunk(ObservedBodyChunk {
                    boundary,
                    byte_count: count,
                    sample: Some(vec![1; sampled].into()),
                    truncated: sampled < count,
                }),
            };
            let stored = retention
                .records_from_observer(&event, policy)
                .next()
                .unwrap();
            let CaptureRecordKind::BodySegment {
                bytes: Some(bytes),
                byte_count,
                truncated,
                ..
            } = stored.kind
            else {
                panic!()
            };
            assert_eq!(byte_count, count);
            assert_eq!(truncated, expected < count);
            assert_eq!(bytes.len(), expected);
            assert_eq!(bytes.capacity(), expected);
        };
        let large = 1024 * 1024;
        check(&mut retention, &policy, 7, ClientRequest, 4, 2, 2);
        check(&mut retention, &policy, 7, ClientRequest, large, large, 1);
        check(&mut retention, &policy, 7, UpstreamRequest, 2, 2, 2);
        retention.apply(&mut loss_record(7, 4, 1, "gap"), &policy);
        check(&mut retention, &policy, 7, UpstreamRequest, 9, 9, 0);
        check(&mut retention, &policy, 7, ClientResponse, 9, 9, 9);
        check(&mut retention, &policy, 8, ClientRequest, 9, 9, 5);
        policy.request_body_limit = None;
        retention.apply(&mut loss_record(9, 1, 1, "gap"), &policy);
        check(&mut retention, &policy, 9, ClientRequest, 9, 9, 9);
    }

    #[test]
    fn missing_request_bytes_cannot_move_the_retention_limit_forward() {
        let policy = CapturePolicy {
            retain_body_samples: true,
            request_body_limit: Some(5),
            ..CapturePolicy::default()
        };
        for prefix in [None, Some(vec![1, 2])] {
            let mut retention = CaptureBodyRetention::default();
            let mut segment = CaptureRecord {
                sequence: 1,
                exchange_id: 7,
                kind: CaptureRecordKind::BodySegment {
                    boundary: ExchangeBoundary::ClientRequest,
                    byte_count: 7,
                    bytes: prefix,
                    truncated: true,
                },
            };
            retention.apply(&mut segment, &policy);
            let mut later = CaptureRecord {
                sequence: 2,
                exchange_id: 7,
                kind: CaptureRecordKind::BodySegment {
                    boundary: ExchangeBoundary::ClientRequest,
                    byte_count: 3,
                    bytes: Some(vec![3; 3]),
                    truncated: false,
                },
            };
            retention.apply(&mut later, &policy);
            assert!(
                matches!(later.kind, CaptureRecordKind::BodySegment {bytes:Some(bytes), truncated:true, ..} if bytes.is_empty())
            );
        }
    }

    #[test]
    fn request_sample_limit_preserves_counts_boundaries_and_unlimited() {
        let mut policy = CapturePolicy {
            retain_body_samples: true,
            request_body_limit: Some(5),
            ..CapturePolicy::default()
        };
        let mut retention = CaptureBodyRetention::default();
        let segment = |boundary, bytes: Vec<u8>| CaptureRecord {
            sequence: 1,
            exchange_id: 7,
            kind: CaptureRecordKind::BodySegment {
                boundary,
                byte_count: bytes.len(),
                bytes: Some(bytes),
                truncated: false,
            },
        };
        let mut client = segment(ExchangeBoundary::ClientRequest, vec![1; 3]);
        retention.apply(&mut client, &policy);
        let mut next = segment(ExchangeBoundary::ClientRequest, vec![2; 4]);
        retention.apply(&mut next, &policy);
        assert!(
            matches!(&next.kind,CaptureRecordKind::BodySegment {byte_count:4,bytes:Some(bytes),truncated:true,..} if bytes==&vec![2;2])
        );
        let mut upstream = segment(ExchangeBoundary::UpstreamRequest, vec![3; 5]);
        retention.apply(&mut upstream, &policy);
        assert!(
            matches!(&upstream.kind,CaptureRecordKind::BodySegment {bytes:Some(bytes),truncated:false,..} if bytes.len()==5)
        );
        let mut response = segment(ExchangeBoundary::ClientResponse, vec![4; 8]);
        retention.apply(&mut response, &policy);
        assert!(
            matches!(&response.kind,CaptureRecordKind::BodySegment {bytes:Some(bytes),truncated:false,..} if bytes.len()==8)
        );
        let mut end = completed(2);
        retention.apply(&mut end, &policy);
        assert!(retention.request_bytes.is_empty());
        policy.request_body_limit = None;
        let mut unlimited = segment(ExchangeBoundary::ClientRequest, vec![5; 20]);
        retention.apply(&mut unlimited, &policy);
        assert!(
            matches!(&unlimited.kind,CaptureRecordKind::BodySegment {bytes:Some(bytes),truncated:false,..} if bytes.len()==20)
        );
    }

    #[test]
    fn evicted_requests_release_accounting_without_losing_active_limits() {
        let policy = CapturePolicy {
            retain_body_samples: true,
            request_body_limit: Some(2),
            ..CapturePolicy::default()
        };
        let mut retention = CaptureBodyRetention::default();
        for id in 1..=100 {
            let mut sample = CaptureRecord {
                exchange_id: id,
                sequence: 1,
                kind: CaptureRecordKind::BodySegment {
                    boundary: ExchangeBoundary::ClientRequest,
                    byte_count: 2,
                    bytes: Some(vec![1; 2]),
                    truncated: false,
                },
            };
            retention.apply(&mut sample, &policy);
        }
        retention.retain_exchanges(|id| id == 100);
        assert_eq!(retention.request_bytes.len(), 1);
        let mut sample = CaptureRecord {
            exchange_id: 100,
            sequence: 2,
            kind: CaptureRecordKind::BodySegment {
                boundary: ExchangeBoundary::ClientRequest,
                byte_count: 2,
                bytes: Some(vec![2; 2]),
                truncated: false,
            },
        };
        retention.apply(&mut sample, &policy);
        assert!(
            matches!(&sample.kind, CaptureRecordKind::BodySegment {bytes: Some(bytes), truncated: true, ..} if bytes.is_empty())
        );
    }

    #[test]
    fn json_lines_export_is_streaming_and_summary_is_deterministic() {
        let capture = recover_scratch(
            &artifact(&[completed(1), loss_record(7, 2, 1, "gap")], true)[..],
            CaptureLimits::default(),
        )
        .unwrap();
        assert_eq!(
            capture.summary(),
            CaptureSummary {
                records: 3,
                exchanges: 1,
                loss_markers: 1,
                retained_body_bytes: 0,
                sealed: true,
                truncated_tail: false,
            }
        );
        let mut exporter = JsonLinesExporter::new(Vec::new());
        let report = exporter.export(&capture).unwrap();
        let output = exporter.into_inner();
        assert_eq!(report.records, 3);
        assert_eq!(report.bytes, output.len() as u64);
        assert_eq!(
            String::from_utf8(output.clone()).unwrap().lines().count(),
            3
        );
        for line in output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let _: serde_json::Value = serde_json::from_slice(line).unwrap();
        }
    }
}
