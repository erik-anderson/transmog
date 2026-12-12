use std::{fmt::Write as _, num::NonZeroUsize};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use transmog_content::{
    ContentCodingStack, ContentDecoder, ContentDecoderOptions, ContentEncoder, ContentLimits,
    DeflateCompatibility,
};
pub(crate) use transmog_core::decode_body_text as decode_unicode;
use transmog_core::{
    BodyFrame, HeaderBlock, HeaderField, intercept::HookEffectAction, observe::ExchangeBoundary,
};
use transmog_session::{ApplicationSessionService, BodySnapshot, SessionSnapshot, SessionTerminal};

use crate::body_store::MAX_BODY_READ_BYTES;
use crate::{
    AppError, BodyAvailability, BodyStore, DEFAULT_BODY_READ_BYTES, ErrorCategory,
    StoredBodyMetadata,
    sessions::{ClientIdentityView, client_identity_view},
};

const MAX_DISPLAY_BYTES: usize = 64 * 1024;
const MAX_FIELD_CHARS: usize = 2 * 1024;
const MAX_DIAGNOSTICS: usize = 64;

// Inspect legacy senders such as OneCollector without changing runtime decoding
// policy or the retained wire bytes. The codec probes the header before decoding;
// malformed zlib streams never trigger a speculative raw-DEFLATE retry.
pub(crate) const INSPECTION_DECODER_OPTIONS: ContentDecoderOptions =
    ContentDecoderOptions::new().with_deflate_compatibility(DeflateCompatibility::AllowRaw);

/// Attributed script findings, separate from traffic-edit evidence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptReportView {
    /// Ephemeral native console streams, subject to inspection disclosure.
    pub logs: Vec<transmog_script::LogRun>,
    /// Exact script ID and applied revision.
    pub script: String,
    /// Phase that produced the evidence.
    pub phase: String,
    /// Notes saved with the exchange.
    pub annotations: Vec<transmog_core::intercept::ScriptAnnotation>,
    /// Bounded diagnostics available only in the live session.
    pub diagnostics: Vec<String>,
    /// Ephemeral exception details; never included in ordinary trace persistence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exception: Option<Box<transmog_script::ExceptionDiagnostic>>,
    /// Native retention omitted older detailed exception evidence.
    pub details_omitted: bool,
}

/// Attributed native execution evidence without authored diagnostic text.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptExecutionView {
    /// Exact script ID and applied revision.
    pub script: String,
    /// Native hook phase.
    pub phase: String,
    /// Actual callback outcome or native skip reason.
    #[serde(flatten)]
    pub execution: Box<transmog_core::intercept::ScriptExecution>,
}

// Findings have their own structured projection and disclosure policy. Never duplicate
// script-authored strings into generic hook descriptions.
pub(crate) fn hook_action_summary(action: &HookEffectAction) -> String {
    match action {
        HookEffectAction::ScriptReport(_) => "ScriptReport".into(),
        HookEffectAction::Abort(transmog_core::intercept::HookAbort::Policy(_)) => {
            "Abort(Policy)".into()
        }
        HookEffectAction::Abort(transmog_core::intercept::HookAbort::Rejected) => {
            "Abort(Rejected)".into()
        }
        _ => format!("{action:?}"),
    }
}

/// Display-safe ordered header field.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderView {
    /// The name or retained value is shortened for display.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Original ordinal, independent of display sorting and pagination.
    pub index: usize,
    /// Original field-value size, including a redacted value.
    pub value_bytes: Option<usize>,
    /// HTTP/1 serialized field size: name, colon-space, value and CRLF.
    pub field_bytes: Option<usize>,
    /// Escaped field name.
    pub name: String,
    /// Escaped text or hexadecimal bytes.
    pub value: String,
    /// Whether the value required hexadecimal representation.
    pub binary: bool,
    /// Whether this credential-bearing field was already redacted.
    pub sensitive: bool,
}

/// Explicit bounded body evidence for one observation boundary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BodyView {
    /// Stable observation boundary.
    pub boundary: String,
    /// Total observed byte count.
    pub observed_bytes: u64,
    /// Retained display representation.
    pub display: String,
    /// `text`, `hex`, or `missing`.
    pub representation: &'static str,
    /// Whether bytes are omitted from this view.
    pub truncated: bool,
    /// Bounded trailers.
    pub trailers: Vec<HeaderView>,
}

/// One request or response head at an explicit boundary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadView {
    /// Measurements and presence from the complete header block.
    pub summary: HeaderSummary,
    /// Observation boundary.
    pub boundary: String,
    /// Request method, when this is a request.
    pub method: Option<String>,
    /// Whether the displayed method is only a prefix.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub method_truncated: bool,
    /// Request URL, when this is a request.
    pub target: Option<String>,
    /// Whether the displayed URL is only a prefix.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub target_truncated: bool,
    /// Asterisk form of the request target, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_target: Option<String>,
    /// Response status, when this is a response.
    pub status: Option<u16>,
    /// Source protocol.
    pub protocol: String,
    /// Ordered duplicate-preserving headers.
    pub headers: Vec<HeaderView>,
}

/// Complete measurements, independent of the bounded displayed header page.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderSummary {
    /// Number of original fields, including duplicates.
    pub total_fields: usize,
    /// Sum of original value bytes; unavailable when source evidence omitted sizes.
    pub value_bytes: Option<u64>,
    /// HTTP/1-equivalent field bytes including the final empty line.
    pub serialized_bytes: Option<u64>,
    /// Present or absent based on the complete observed block.
    pub authorization: &'static str,
    /// Present or absent based on the complete observed block.
    pub proxy_authorization: &'static str,
}

/// One bounded page of complete header evidence, sorted over the whole block.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderPage {
    /// Complete block measurements.
    pub summary: HeaderSummary,
    /// Original fields in display order.
    pub headers: Vec<HeaderView>,
    /// Actual page offset.
    pub offset: usize,
    /// Next offset, if further fields exist.
    pub next_offset: Option<usize>,
}

pub(crate) fn header_page(
    service: &ApplicationSessionService,
    id: &str,
    stage: &str,
    offset: usize,
    largest_first: bool,
) -> Result<HeaderPage, AppError> {
    let snapshot = service
        .catalog()
        .get(transmog_core::intercept::ExchangeId(parse_session_id(id)?))
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Request is no longer retained",
                false,
            )
        })?;
    header_page_from_snapshot(&snapshot, stage, offset, largest_first)
}

pub(crate) fn header_page_from_snapshot(
    snapshot: &SessionSnapshot,
    stage: &str,
    offset: usize,
    largest_first: bool,
) -> Result<HeaderPage, AppError> {
    let block = snapshot
        .request_heads
        .iter()
        .find(|head| boundary(head.boundary) == stage)
        .map(|head| &head.head.headers)
        .or_else(|| {
            snapshot
                .response_heads
                .iter()
                .find(|head| boundary(head.boundary) == stage)
                .map(|head| &head.head.headers)
        })
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Headers are not available for this message stage",
                false,
            )
        })?;
    let mut fields = block.iter().enumerate().collect::<Vec<_>>();
    if largest_first {
        fields.sort_by_key(|(index, field)| {
            (
                std::cmp::Reverse(
                    field
                        .original_value_bytes()
                        .map(|bytes| bytes.saturating_add(field.name().len()).saturating_add(4)),
                ),
                *index,
            )
        });
    }
    let offset = offset.min(fields.len().saturating_sub(1) / 512 * 512);
    let headers = fields
        .iter()
        .skip(offset)
        .take(512)
        .map(|(index, field)| header_view(*index, field))
        .collect::<Vec<_>>();
    Ok(HeaderPage {
        summary: header_summary(block),
        next_offset: (offset + headers.len() < fields.len()).then_some(offset + headers.len()),
        headers,
        offset,
    })
}

pub(crate) fn converter_header_from_snapshot(
    snapshot: &SessionSnapshot,
    stage: &str,
    index: usize,
) -> Result<String, AppError> {
    converter_header_input_from_snapshot(snapshot, stage, index).map(|input| input.text)
}

pub(crate) fn converter_header_input_from_snapshot(
    snapshot: &SessionSnapshot,
    stage: &str,
    index: usize,
) -> Result<crate::format_converter::ConverterText, AppError> {
    let field = copy_header_from_snapshot(snapshot, stage, index)?;
    if field.binary {
        return Err(AppError::new(
            ErrorCategory::Unavailable,
            "This header contains binary bytes. Select an explicit byte representation instead.",
            false,
        ));
    }
    let text = field.value.ok_or_else(|| {
        AppError::new(
            ErrorCategory::Unavailable,
            "This header value was redacted.",
            false,
        )
    })?;
    Ok(crate::format_converter::ConverterText {
        text,
        operation: crate::format_converter::header_operation(&field.name).map(str::to_owned),
    })
}

/// Complete retained header text, with binary values represented as hexadecimal.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderCopy {
    /// Full original field name.
    pub name: String,
    /// Full value, or unavailable because it was redacted.
    pub value: Option<String>,
    /// The value is hexadecimal rather than Unicode text.
    pub binary: bool,
}
fn retained_field<'a>(
    snapshot: &'a SessionSnapshot,
    stage: &str,
    index: usize,
) -> Result<&'a HeaderField, AppError> {
    let unavailable = || {
        AppError::new(
            ErrorCategory::Unavailable,
            "The complete header value is unavailable.",
            false,
        )
    };
    let block = snapshot
        .request_heads
        .iter()
        .find(|head| boundary(head.boundary) == stage)
        .map(|head| &head.head.headers)
        .or_else(|| {
            snapshot
                .response_heads
                .iter()
                .find(|head| boundary(head.boundary) == stage)
                .map(|head| &head.head.headers)
        })
        .ok_or_else(unavailable)?;
    block.iter().nth(index).ok_or_else(unavailable)
}

pub(crate) fn full_header(
    snapshot: &SessionSnapshot,
    stage: &str,
    index: usize,
) -> Result<String, AppError> {
    let field = retained_field(snapshot, stage, index)?;
    let mut text = String::from_utf8_lossy(field.name()).into_owned();
    text.push_str(": ");
    if field.is_redacted() {
        text.push_str("[redacted]");
    } else if let Some(value) = printable(field.value()) {
        text.push_str(value);
    } else {
        text.push_str(&hex_text(field.value()));
    }
    Ok(text)
}

pub(crate) fn copy_header_from_snapshot(
    snapshot: &SessionSnapshot,
    stage: &str,
    index: usize,
) -> Result<HeaderCopy, AppError> {
    let unavailable = || {
        AppError::new(
            ErrorCategory::Unavailable,
            "The header name is unavailable.",
            false,
        )
    };
    let field = retained_field(snapshot, stage, index)?;
    if field.value().len() > crate::format_converter::MAX_INPUT || field.name().len() > 65536 {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "Header value exceeds the converter's 8 MiB input limit.",
            false,
        ));
    }
    let text = std::str::from_utf8(field.value());
    if text.is_err() && field.value().len() > (16 * 1024 * 1024) / 3 {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "The header exceeds the clipboard text limit.",
            false,
        ));
    }
    let value = if field.is_redacted() {
        None
    } else if let Ok(value) = text {
        Some(value.to_owned())
    } else {
        let mut hex = String::with_capacity(field.value().len() * 3);
        for (index, byte) in field.value().iter().enumerate() {
            if index > 0 {
                hex.push(' ');
            }
            let _ = write!(hex, "{byte:02X}");
        }
        Some(hex)
    };
    Ok(HeaderCopy {
        name: std::str::from_utf8(field.name())
            .map(str::to_owned)
            .map_err(|_| unavailable())?,
        value,
        binary: text.is_err(),
    })
}

pub(crate) fn copy_message_url(
    service: &ApplicationSessionService,
    id: &str,
    stage: &str,
) -> Result<String, AppError> {
    let snapshot = service
        .catalog()
        .get(transmog_core::intercept::ExchangeId(parse_session_id(id)?))
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Request is no longer retained",
                false,
            )
        })?;
    copy_message_url_from_snapshot(&snapshot, stage)
}

pub(crate) fn copy_message_url_from_snapshot(
    snapshot: &SessionSnapshot,
    stage: &str,
) -> Result<String, AppError> {
    if stage == "original" {
        return Ok(crate::request_actions::target_url(
            snapshot.metadata.original_target.as_target(),
        ));
    }
    let request_stage = match parse_boundary(stage)? {
        ExchangeBoundary::ClientRequest | ExchangeBoundary::ClientResponse => {
            ExchangeBoundary::ClientRequest
        }
        ExchangeBoundary::UpstreamRequest | ExchangeBoundary::UpstreamResponse => {
            ExchangeBoundary::UpstreamRequest
        }
    };
    let request = snapshot
        .request_heads
        .iter()
        .find(|head| head.boundary == request_stage)
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "The corresponding request URL was not captured",
                false,
            )
        })?;
    Ok(crate::request_actions::url(&request.head))
}

pub(crate) fn copy_message_headers(
    service: &ApplicationSessionService,
    id: &str,
    stage: &str,
) -> Result<String, AppError> {
    let snapshot = service
        .catalog()
        .get(transmog_core::intercept::ExchangeId(parse_session_id(id)?))
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Request is no longer retained",
                false,
            )
        })?;
    copy_message_headers_from_snapshot(&snapshot, stage)
}

pub(crate) fn copy_message_headers_from_snapshot(
    snapshot: &SessionSnapshot,
    stage: &str,
) -> Result<String, AppError> {
    let block = snapshot
        .request_heads
        .iter()
        .find(|head| boundary(head.boundary) == stage)
        .map(|head| &head.head.headers)
        .or_else(|| {
            snapshot
                .response_heads
                .iter()
                .find(|head| boundary(head.boundary) == stage)
                .map(|head| &head.head.headers)
        })
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Headers are not available for this message stage",
                false,
            )
        })?;
    block
        .iter()
        .map(|field| {
            let name = std::str::from_utf8(field.name()).map_err(|_| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "A header name cannot be represented as clipboard text",
                    false,
                )
            })?;
            let mut line = format!("{name}: ");
            if field.is_redacted() {
                line.push_str("[redacted]");
            } else if snapshot.imported {
                crate::request_actions::append_escaped_header_bytes(&mut line, field.value());
            } else {
                let value = std::str::from_utf8(field.value()).map_err(|_| {
                    AppError::new(
                        ErrorCategory::Unavailable,
                        "A header value cannot be represented as clipboard text",
                        false,
                    )
                })?;
                line.push_str(value);
            }
            Ok(line)
        })
        .collect::<Result<Vec<_>, AppError>>()
        .map(|lines| lines.join("\r\n"))
}

/// Complete bounded safe inspector model for one retained exchange.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDetail {
    /// Selected-source hashes include full retained fields, independent of display truncation.
    pub auth_revisions: std::collections::BTreeMap<String, String>,
    /// Exact workspace admission number.
    pub request_number: String,
    /// Explicit original source number and its format provenance, when recorded.
    pub original_request_number: Option<String>,
    /// Meaning of the original number, independent of workspace order.
    pub original_request_number_provenance: Option<String>,
    /// Live or recorded WebSocket/SSE lifetime and counters.
    pub stream: Option<crate::StreamSummary>,
    /// Original captured request that supplied a manually sent Composer draft.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub composer_origin: Option<crate::ComposerOrigin>,
    /// Measured local milestones, actual protocols and shared transport facts.
    pub performance: transmog_core::performance::PerformanceEvidence,
    /// Direct association with the saved source's trace metadata.
    pub trace_id: Option<String>,
    /// Original source identifier, before viewer namespace assignment.
    pub original_id: Option<String>,
    /// Original saved timing and transport fields, without invented values.
    pub saved_evidence: std::collections::BTreeMap<String, String>,
    /// Pipe reuse observed in a SAZ source. Unlisted legs have no recorded value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saz_pipe_reuse: Option<std::collections::BTreeMap<String, bool>>,
    /// Whether the source explicitly recorded an opaque or decrypting CONNECT.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saz_blind_connect: Option<bool>,
    /// Remote client IP, omitted for loopback clients.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ip: Option<String>,
    /// Opaque session identifier.
    pub id: String,
    /// Start timestamp in Unix milliseconds, also used by batch review.
    pub started_at: u64,
    /// Best-effort caller identity captured when the connection opened.
    pub caller: ClientIdentityView,
    /// Request heads at original/effective boundaries.
    pub requests: Vec<HeadView>,
    /// Response heads at original/effective boundaries.
    pub responses: Vec<HeadView>,
    /// Retained body evidence.
    pub bodies: Vec<BodyView>,
    /// Product body-store metadata at original and effective boundaries.
    pub stored_bodies: Vec<StoredBodyMetadata>,
    /// Redaction-safe initialization diagnostics.
    pub diagnostics: Vec<String>,
    /// Centrally attributed hook effects.
    pub hook_effects: Vec<String>,
    /// Script-authored annotations and live diagnostics, with immutable revision attribution.
    pub script_reports: Vec<ScriptReportView>,
    /// Ephemeral callback outcomes, including silent successes and native skips.
    pub script_executions: Vec<ScriptExecutionView>,
    /// Observed head edits in exchange-local execution order, excluding header values.
    pub header_effects: Vec<HeaderEffectView>,
    /// Actual bounded response-body edit outcomes, without body content.
    pub body_edits: Vec<BodyEditView>,
    /// User-facing attribution when a local autoresponse won.
    pub auto_response: Option<AutoResponseMatchView>,
    /// Selected route and explanation.
    pub route_selection: Option<String>,
    /// Bounded route attempts.
    pub route_attempts: Vec<String>,
    /// The Raw data tab has additional retained text or rows.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub raw_data_truncated: bool,
    /// Terminal outcome detail.
    pub terminal: String,
    /// Stable exchange state, independent of the terminal explanation.
    pub terminal_state: &'static str,
    /// Bounded WebSocket terminal evidence.
    pub websocket: Option<String>,
    /// Missing observer sequence count for this exchange.
    pub sequence_loss: u64,
}

/// Stable user-facing attribution for a locally served autoresponse.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoResponseMatchView {
    /// Stable internal rule identity used only for navigation.
    pub rule_id: String,
    /// Friendly name captured with this exchange.
    pub rule_name: String,
    /// Immutable rule revision that made the decision.
    pub rule_revision: u64,
    /// One-based evaluation position captured with this exchange.
    pub position: usize,
    /// Exact immutable response asset reference.
    pub asset_reference: String,
    /// Locally generated response status.
    pub status: u16,
    /// Known response bytes, or zero for an unknown streaming length.
    pub body_bytes: usize,
    /// Exact local entity selected before any later response processing.
    pub snapshot: Option<transmog_core::intercept::LocalResponseSnapshot>,
}

/// Redacted historical header-edit attribution; current rules are never reread for this view.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderEffectView {
    /// Original exchange-local effect sequence.
    pub sequence: u64,
    /// Captured registration identity, including rule/script revision when present.
    pub hook_id: String,
    /// Captured display name.
    pub name: String,
    /// Request or response head phase.
    pub phase: &'static str,
    /// Whether canonical state changed at this step.
    pub changed: bool,
    /// Header names introduced, removed or changed; values are excluded.
    pub headers: transmog_core::intercept::HeaderChanges,
}

/// One recorded bounded response-body operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BodyEditView {
    /// Exchange-local operation sequence.
    pub sequence: u64,
    /// Captured immutable hook identity.
    pub hook_id: String,
    /// Captured display name.
    pub name: String,
    /// Actual operation result on decoded bytes.
    pub report: transmog_core::intercept::BodyEditReport,
}
pub(crate) fn body_edits(snapshot: &SessionSnapshot, limit: usize) -> Vec<BodyEditView> {
    snapshot
        .hook_effects
        .iter()
        .filter_map(|effect| {
            if let HookEffectAction::BodyEdit(report) = &effect.action {
                Some(BodyEditView {
                    sequence: effect.sequence,
                    hook_id: effect.interceptor.id.as_str().into(),
                    name: effect.interceptor.name.to_string(),
                    report: report.clone(),
                })
            } else {
                None
            }
        })
        .take(limit)
        .collect()
}

pub(crate) fn header_effects(snapshot: &SessionSnapshot, limit: usize) -> Vec<HeaderEffectView> {
    snapshot
        .hook_effects
        .iter()
        .filter_map(|effect| {
            let (phase, headers) = match &effect.action {
                HookEffectAction::ReplaceRequestHead(changes) => ("Request", &changes.headers),
                HookEffectAction::ReplaceResponseHead(changes) => ("Response", &changes.headers),
                _ => return None,
            };
            Some(HeaderEffectView {
                sequence: effect.sequence,
                hook_id: effect.interceptor.id.as_str().into(),
                name: effect.interceptor.name.to_string(),
                phase,
                changed: effect.changed,
                headers: headers.clone(),
            })
        })
        .take(limit)
        .collect()
}

/// Requested safe representation of retained body bytes.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BodyRepresentation {
    /// Choose formatted JSON, presentable text, or a bounded byte view.
    #[default]
    Auto,
    /// Preserve decoded Unicode text without reformatting.
    OriginalText,
    /// Preserve editable text or fall back to bytes, retaining exact decoded bytes.
    Editable,
    /// Apply a reviewed structured formatter, currently JSON only.
    Formatted,
    /// Render offset, hexadecimal, and ASCII columns.
    Bytes,
    /// Return metadata without body content.
    Metadata,
    /// Request a safe image preview token.
    Image,
}

/// Bounded body-inspection request accepted from presentation layers.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BodyInspectionRequest {
    /// Opaque session identifier returned by session queries.
    pub session_id: String,
    /// `upstream-response` or `client-response` by default; request boundaries
    /// are accepted only when request retention was explicitly enabled.
    pub boundary: String,
    /// Requested safe representation.
    #[serde(default)]
    pub representation: BodyRepresentation,
    /// Whether content codings should be decoded before presentation.
    #[serde(default)]
    pub decode_content: bool,
    /// Retained-byte offset for byte views.
    #[serde(default)]
    pub offset: u64,
    /// Maximum bytes to read, capped by the store's hard limit.
    pub max_bytes: Option<usize>,
}

/// Safe bounded body representation returned to a presentation layer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BodyInspection {
    /// Authoritative storage and representation metadata.
    pub metadata: StoredBodyMetadata,
    /// Representation actually returned.
    pub representation: &'static str,
    /// Whether content codings were decoded before rendering.
    pub decoded: bool,
    /// Character encoding used for a returned text representation.
    pub text_encoding: Option<&'static str>,
    /// Safe text or byte-dump content. Presentation layers must assign this to
    /// `textContent`, never HTML.
    pub display: String,
    /// The same bounded decoded text before formatting, independent of display
    /// normalization and original retained bytes. Present only for formatted views;
    /// original-text views already return this text in `display`.
    pub original_text: Option<String>,
    /// Exact displayed bytes for byte-aware selection and lossless copying.
    /// Present for byte views and editable views, including editable text.
    pub bytes_base64: Option<String>,
    /// Offset of the first displayed byte in the inspected representation.
    pub byte_offset: u64,
    /// Source bytes consumed to produce this view.
    pub display_bytes: usize,
    /// Whether additional bytes or representation detail were omitted.
    pub truncated: bool,
    /// Next retained-byte offset for a paged raw-byte view.
    pub next_offset: Option<u64>,
    /// Redaction-safe explanation of fallback or unavailability.
    pub warning: Option<String>,
    /// Opaque handle on the isolated preview origin, when available.
    pub preview_handle: Option<String>,
    /// Normalized preview MIME type, when available.
    pub preview_mime_type: Option<&'static str>,
}

#[allow(clippy::too_many_lines)]
pub(crate) fn session_detail(
    service: &ApplicationSessionService,
    body_store: Option<&BodyStore>,
    id: &str,
) -> Result<SessionDetail, AppError> {
    let numeric = parse_session_id(id)?;
    let snapshot = service
        .catalog()
        .get(transmog_core::intercept::ExchangeId(numeric))
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "session is unavailable or has been evicted",
                false,
            )
        })?;
    detail_from_snapshot(&snapshot, body_store)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn detail_from_snapshot(
    snapshot: &SessionSnapshot,
    body_store: Option<&BodyStore>,
) -> Result<SessionDetail, AppError> {
    let numeric = snapshot.exchange_id.0;
    if snapshot.terminal.is_some()
        && let Some(store) = body_store
    {
        store.flush().map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "response body metadata is temporarily unavailable",
                true,
            )
        })?;
    }

    let requests = snapshot
        .request_heads
        .iter()
        .map(|observed| {
            let url = crate::request_actions::url(&observed.head);
            let target = display_text(url.as_bytes());
            let method = display_text(observed.head.method.as_bytes());
            HeadView {
                boundary: boundary(observed.boundary),
                method_truncated: method.len() < observed.head.method.len(),
                method: Some(method),
                target_truncated: target.len() < url.len(),
                target: Some(target),
                request_target: (observed.head.target.path == "*").then(|| "*".into()),
                status: None,
                protocol: if observed.boundary == ExchangeBoundary::ClientRequest
                    && crate::composer_response::is_prepared_request(snapshot)
                {
                    "Unavailable".into()
                } else {
                    message_protocol(
                        &snapshot.performance,
                        &boundary(observed.boundary),
                        observed.head.source_version,
                    )
                },
                summary: header_summary(&observed.head.headers),
                headers: headers(&observed.head.headers),
            }
        })
        .collect();
    let responses = snapshot
        .response_heads
        .iter()
        .map(|observed| HeadView {
            boundary: boundary(observed.boundary),
            method: None,
            method_truncated: false,
            target: None,
            target_truncated: false,
            request_target: None,
            status: Some(observed.head.status),
            protocol: message_protocol(
                &snapshot.performance,
                &boundary(observed.boundary),
                observed.head.source_version,
            ),
            summary: header_summary(&observed.head.headers),
            headers: headers(&observed.head.headers),
        })
        .collect();
    let bodies = snapshot.bodies.iter().map(body).collect();
    let stored_bodies = body_store.map_or_else(Vec::new, |store| {
        store.metadata(transmog_core::intercept::ExchangeId(numeric))
    });
    let raw = raw_data(snapshot, true);
    Ok(SessionDetail {
        auth_revisions: [
            "client-request",
            "upstream-request",
            "upstream-response",
            "client-response",
        ]
        .into_iter()
        .filter_map(|boundary| {
            crate::auth::revision(snapshot, body_store, boundary)
                .ok()
                .map(|revision| (boundary.into(), revision))
        })
        .collect(),
        composer_origin: None,
        performance: snapshot.performance.clone(),
        trace_id: None,
        request_number: snapshot.request_number.to_string(),
        original_request_number: None,
        original_request_number_provenance: None,
        original_id: None,
        saved_evidence: std::collections::BTreeMap::new(),
        saz_pipe_reuse: None,
        saz_blind_connect: None,
        source_ip: {
            let ip = snapshot.metadata.client_addr.ip();
            let ip = match ip {
                std::net::IpAddr::V6(ip) => ip
                    .to_ipv4_mapped()
                    .map_or(std::net::IpAddr::V6(ip), std::net::IpAddr::V4),
                other @ std::net::IpAddr::V4(_) => other,
            };
            (!ip.is_loopback()).then(|| ip.to_string())
        },
        id: format!("{numeric:032x}"),
        started_at: u64::try_from(
            snapshot
                .metadata
                .started_at
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX),
        caller: client_identity_view(&snapshot.metadata.client_identity),
        requests,
        responses,
        bodies,
        stored_bodies,
        diagnostics: raw.diagnostics,
        hook_effects: raw.hook_effects,
        script_reports: snapshot
            .hook_effects
            .iter()
            .filter_map(|e| match &e.action {
                HookEffectAction::ScriptReport(report) if report.has_content() => {
                    Some(ScriptReportView {
                        logs: report.logs.clone(),
                        script: e.interceptor.id.as_str().to_owned(),
                        phase: format!("{:?}", e.phase),
                        annotations: report.annotations.clone(),
                        diagnostics: report.diagnostics.clone(),
                        exception: report.exception.clone(),
                        details_omitted: report.details_omitted,
                    })
                }
                _ => None,
            })
            .collect(),
        script_executions: snapshot
            .hook_effects
            .iter()
            .filter_map(|effect| match &effect.action {
                HookEffectAction::ScriptReport(report) => {
                    report
                        .execution
                        .clone()
                        .map(|execution| ScriptExecutionView {
                            script: effect.interceptor.id.as_str().to_owned(),
                            phase: format!("{:?}", effect.phase),
                            execution,
                        })
                }
                _ => None,
            })
            .collect(),
        header_effects: header_effects(snapshot, MAX_DIAGNOSTICS),
        body_edits: body_edits(snapshot, MAX_DIAGNOSTICS),
        auto_response: auto_response_match(snapshot),
        route_selection: raw.route,
        route_attempts: raw.attempts,
        raw_data_truncated: raw.truncated,
        terminal: raw.terminal,
        terminal_state: snapshot.state(),
        stream: crate::StreamSummary::from_snapshot(snapshot),
        websocket: snapshot.websocket.as_ref().map(bounded_debug),
        sequence_loss: snapshot.sequence_loss,
    })
}

/// Shared projection for the Raw data preview and paged desktop disclosure.
/// Hook actions use the same disclosure policy at both sizes.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawData {
    terminal: String,
    route: Option<String>,
    attempts: Vec<String>,
    hook_effects: Vec<String>,
    pub(crate) diagnostics: Vec<String>,
    sequence_loss: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) composer_source: Option<crate::ComposerOrigin>,
    #[serde(skip)]
    truncated: bool,
}

impl SessionDetail {
    pub(crate) fn append_recorded_diagnostics(&mut self, notes: Vec<String>) {
        self.raw_data_truncated |= notes.len() > MAX_DIAGNOSTICS;
        for note in notes.into_iter().take(MAX_DIAGNOSTICS) {
            let preview = display_text(note.as_bytes());
            self.raw_data_truncated |= preview.len() < note.len();
            self.diagnostics.push(preview);
        }
    }
}

pub(crate) fn raw_data(snapshot: &SessionSnapshot, preview: bool) -> RawData {
    let limit = if preview { MAX_DIAGNOSTICS } else { usize::MAX };
    let mut truncated = false;
    let mut text = |value: String| {
        if !preview || value.len() <= MAX_FIELD_CHARS {
            return value;
        }
        let prefix = display_text(value.as_bytes());
        truncated |= prefix.len() < value.len();
        prefix
    };
    let mut diagnostics: Vec<_> = snapshot
        .initialization_diagnostics
        .iter()
        .take(limit.saturating_add(1))
        .map(|item| text(format!("{item:?}")))
        .collect();
    let mut hook_effects: Vec<_> = snapshot
        .hook_effects
        .iter()
        .filter(|effect| !matches!(&effect.action, HookEffectAction::ScriptReport(report) if !report.has_content()))
        .take(limit.saturating_add(1))
        .map(|effect| {
            text(format!(
                "{} · {} · {:?} · {} · changed={}",
                effect.sequence,
                effect.interceptor.id.as_str(),
                effect.phase,
                hook_action_summary(&effect.action),
                effect.changed
            ))
        })
        .collect();
    let route_selection = snapshot
        .route_selection
        .as_ref()
        .map(|(policy, reason)| text(format!("{policy}: {reason}")));
    let route_attempts = snapshot
        .route_attempts
        .iter()
        .take(limit)
        .map(|attempt| text(format!("{:?}: {}", attempt.protocol, attempt.outcome)))
        .collect();
    let terminal = text(match &snapshot.terminal {
        Some(SessionTerminal::Completed(_)) => "completed".to_owned(),
        Some(SessionTerminal::BrowserLocalRedirect) => {
            "The browser followed a local redirect.".to_owned()
        }
        Some(SessionTerminal::Failed(failure))
            if failure.kind == transmog_core::intercept::ExchangeFailureKind::Cancelled =>
        {
            format!(
                "Cancelled. {} (stage: {:?}; request_committed={}; response_committed={})",
                failure.message,
                failure.stage,
                failure.request_committed,
                failure.response_committed
            )
        }
        Some(SessionTerminal::Failed(failure)) => format!(
            "failed at {:?}: {:?}; request_committed={}; response_committed={}; {}",
            failure.stage,
            failure.kind,
            failure.request_committed,
            failure.response_committed,
            failure.message
        ),
        None => "active".to_owned(),
    });
    truncated |= diagnostics.len() > limit
        || hook_effects.len() > limit
        || snapshot.route_attempts.len() > limit;
    diagnostics.truncate(limit);
    hook_effects.truncate(limit);
    RawData {
        terminal,
        route: route_selection,
        attempts: route_attempts,
        hook_effects,
        diagnostics,
        sequence_loss: snapshot.sequence_loss,
        composer_source: None,
        truncated,
    }
}

pub(crate) fn auto_response_match(snapshot: &SessionSnapshot) -> Option<AutoResponseMatchView> {
    snapshot.hook_effects.iter().find_map(|effect| {
        let HookEffectAction::Respond {
            status,
            body_bytes,
            snapshot: response_snapshot,
            ..
        } = &effect.action
        else {
            return None;
        };
        let identity = effect.interceptor.id.as_str();
        let encoded = identity.strip_prefix("automation/")?;
        let (rule, asset_reference) = encoded.split_once("/request/asset/")?;
        let (rule_id, revision) = rule.rsplit_once('@')?;
        Some(AutoResponseMatchView {
            rule_id: rule_id.to_owned(),
            rule_name: effect.interceptor.name.to_string(),
            rule_revision: revision.parse().ok()?,
            position: effect.interceptor.chain_position.saturating_add(1),
            asset_reference: asset_reference.to_owned(),
            status: *status,
            body_bytes: *body_bytes,
            snapshot: response_snapshot.clone(),
        })
    })
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn inspect_body(
    body_store: Option<&BodyStore>,
    request: BodyInspectionRequest,
) -> Result<BodyInspection, AppError> {
    let store = body_store.ok_or_else(|| {
        AppError::new(
            ErrorCategory::Unavailable,
            "response body retention is not configured",
            false,
        )
    })?;
    let exchange_id = transmog_core::intercept::ExchangeId(parse_session_id(&request.session_id)?);
    let boundary = parse_boundary(&request.boundary)?;
    let mut metadata = store
        .metadata(exchange_id)
        .into_iter()
        .find(|candidate| candidate.boundary == boundary_name(boundary))
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "body boundary is unavailable",
                false,
            )
        })?;
    if request.representation == BodyRepresentation::Metadata {
        return Ok(BodyInspection {
            metadata,
            representation: "metadata",
            decoded: false,
            text_encoding: None,
            display: String::new(),
            original_text: None,
            bytes_base64: None,
            byte_offset: request.offset,
            display_bytes: 0,
            truncated: false,
            next_offset: None,
            warning: None,
            preview_handle: None,
            preview_mime_type: None,
        });
    }
    if request.representation == BodyRepresentation::Image {
        return Ok(BodyInspection {
            metadata,
            representation: "unavailable",
            decoded: false,
            text_encoding: None,
            display: String::new(),
            original_text: None,
            bytes_base64: None,
            byte_offset: request.offset,
            display_bytes: 0,
            truncated: false,
            next_offset: None,
            warning: Some("safe image preview is unavailable for this body".to_owned()),
            preview_handle: None,
            preview_mime_type: None,
        });
    }
    if matches!(
        metadata.availability,
        BodyAvailability::Disabled | BodyAvailability::Evicted | BodyAvailability::QuotaOmitted
    ) || metadata.retained_bytes == 0
    {
        return Ok(BodyInspection {
            metadata,
            representation: "unavailable",
            decoded: false,
            text_encoding: None,
            display: String::new(),
            original_text: None,
            bytes_base64: None,
            byte_offset: request.offset,
            display_bytes: 0,
            truncated: false,
            next_offset: None,
            warning: Some("retained body bytes are unavailable".to_owned()),
            preview_handle: None,
            preview_mime_type: None,
        });
    }
    let max_bytes = request.max_bytes.unwrap_or(DEFAULT_BODY_READ_BYTES);
    if max_bytes == 0 || max_bytes > crate::body_store::MAX_BODY_READ_BYTES {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "body preview exceeds the 16 MiB hard limit",
            false,
        ));
    }
    if request.decode_content && request.offset != 0 {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "decoded body views must begin at offset zero",
            false,
        ));
    }
    let read_length = if request.decode_content && !metadata.content_codings.is_empty() {
        usize::try_from(metadata.retained_bytes)
            .ok()
            .filter(|length| *length <= crate::body_store::MAX_BODY_READ_BYTES)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Limit,
                    "encoded body is too large for bounded preview decoding",
                    false,
                )
            })?
    } else {
        max_bytes
    };
    let range = store
        .read_range(exchange_id, boundary, request.offset, read_length)
        .map_err(|error| AppError::new(ErrorCategory::Unavailable, error.to_string(), false))?;
    let mut bytes = range.bytes;
    metadata.retained_bytes = range.retained_bytes;
    if let Some(latest) = store
        .metadata(exchange_id)
        .into_iter()
        .find(|body| body.boundary == request.boundary)
    {
        metadata.length_known = latest.length_known;
        metadata.observed_bytes = latest.observed_bytes;
    }
    let mut decoded = false;
    if request.decode_content && !metadata.content_codings.is_empty() {
        if metadata.availability != BodyAvailability::Complete {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                incomplete_body_message(&metadata, "Content decoding"),
                false,
            ));
        }
        bytes = decode_content(&metadata.content_codings, bytes).await?;
        decoded = true;
    }
    let decoded_truncated = decoded && bytes.len() > max_bytes;
    if decoded_truncated {
        bytes.truncate(max_bytes);
    }
    let partial = decoded_truncated
        || (!decoded
            && request.offset.saturating_add(bytes.len() as u64) < metadata.retained_bytes);
    // A prefix isn't a JSON document. Keep the retained text available for paging.
    let partial_json = partial && request.representation == BodyRepresentation::Formatted;
    let requested = if partial_json {
        BodyRepresentation::OriginalText
    } else {
        request.representation
    };
    if partial
        && (requested == BodyRepresentation::OriginalText
            || requested == BodyRepresentation::Auto
                && metadata
                    .media_type
                    .as_deref()
                    .is_none_or(is_text_media_type))
    {
        trim_incomplete_scalar(&mut bytes, metadata.charset.as_deref());
    }
    let (representation, display, mut warning, text_encoding) = render_body(
        requested,
        &bytes,
        metadata.charset.as_deref(),
        metadata.media_type.as_deref(),
        request.offset,
    );
    if partial && bytes.is_empty() && representation == "original-text" {
        warning = Some("The preview is too short to show the first character.".into());
    } else if partial_json && representation == "original-text" {
        warning =
            Some("Formatting needs the complete JSON document. Showing the original text.".into());
    }
    let consumed = bytes.len();
    let original_text = (representation == "formatted-json")
        .then(|| decode_unicode(&bytes, metadata.charset.as_deref()))
        .flatten();
    // A tiny preview can end inside its first character. Expansion reads from
    // the beginning with a full page, so never return a non-advancing cursor.
    let next_offset = (!decoded && partial && consumed != 0)
        .then_some(request.offset.saturating_add(consumed as u64));
    Ok(BodyInspection {
        metadata,
        representation,
        decoded,
        text_encoding,
        display,
        original_text,
        bytes_base64: (representation == "bytes"
            || request.representation == BodyRepresentation::Editable)
            .then(|| STANDARD.encode(&bytes)),
        byte_offset: request.offset,
        display_bytes: consumed,
        truncated: partial,
        next_offset,
        warning,
        preview_handle: None,
        preview_mime_type: None,
    })
}

pub(crate) async fn image_source(
    body_store: Option<&BodyStore>,
    request: &BodyInspectionRequest,
) -> Result<(StoredBodyMetadata, Vec<u8>, bool), AppError> {
    if request.offset != 0 {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "image previews must begin at offset zero",
            false,
        ));
    }
    let store = body_store.ok_or_else(|| {
        AppError::new(
            ErrorCategory::Unavailable,
            "response body retention is not configured",
            false,
        )
    })?;
    let exchange_id = transmog_core::intercept::ExchangeId(parse_session_id(&request.session_id)?);
    let boundary = parse_boundary(&request.boundary)?;
    let metadata = store
        .metadata(exchange_id)
        .into_iter()
        .find(|candidate| candidate.boundary == boundary_name(boundary))
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "body boundary is unavailable",
                false,
            )
        })?;
    if metadata.availability != BodyAvailability::Complete {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            incomplete_body_message(&metadata, "Image preview"),
            false,
        ));
    }
    let length = usize::try_from(metadata.retained_bytes)
        .ok()
        .filter(|length| *length <= transmog_preview_worker::MAX_SOURCE_BYTES)
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Limit,
                "encoded image exceeds the sixteen MiB preview limit",
                false,
            )
        })?;
    let range = store
        .read_range(exchange_id, boundary, 0, length)
        .map_err(|error| AppError::new(ErrorCategory::Unavailable, error.to_string(), false))?;
    if range.bytes.len() != length {
        return Err(AppError::new(
            ErrorCategory::Unavailable,
            "complete image bytes are unavailable",
            false,
        ));
    }
    let decoded = !metadata.content_codings.is_empty();
    let bytes = if decoded {
        decode_content(&metadata.content_codings, range.bytes).await?
    } else {
        range.bytes
    };
    if bytes.len() > transmog_preview_worker::MAX_SOURCE_BYTES {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "decoded image exceeds the sixteen MiB preview limit",
            false,
        ));
    }
    Ok((metadata, bytes, decoded))
}

fn incomplete_body_message(metadata: &StoredBodyMetadata, operation: &str) -> String {
    if metadata.availability == BodyAvailability::Capturing && metadata.wire_body_bytes.is_some() {
        return format!(
            "The body is captured. {operation} becomes available after the exchange finishes."
        );
    }
    format!(
        "{operation} needs a complete body; capture status {:?}, {} of {} observed bytes retained. {}",
        metadata.availability,
        metadata.retained_bytes,
        metadata.observed_bytes,
        metadata
            .reason
            .as_deref()
            .unwrap_or("The body is still being captured or its terminal event was not received")
    )
}

pub(crate) fn parse_session_id(id: &str) -> Result<u128, AppError> {
    if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "session identifier is invalid",
            false,
        ));
    }
    u128::from_str_radix(id, 16).map_err(|_| {
        AppError::new(
            ErrorCategory::InvalidInput,
            "session identifier is invalid",
            false,
        )
    })
}

pub(crate) fn parse_boundary(value: &str) -> Result<ExchangeBoundary, AppError> {
    match value {
        "client-request" => Ok(ExchangeBoundary::ClientRequest),
        "upstream-request" => Ok(ExchangeBoundary::UpstreamRequest),
        "upstream-response" => Ok(ExchangeBoundary::UpstreamResponse),
        "client-response" => Ok(ExchangeBoundary::ClientResponse),
        _ => Err(AppError::new(
            ErrorCategory::InvalidInput,
            "body boundary is invalid",
            false,
        )),
    }
}

const fn boundary_name(value: ExchangeBoundary) -> &'static str {
    match value {
        ExchangeBoundary::ClientRequest => "client-request",
        ExchangeBoundary::UpstreamRequest => "upstream-request",
        ExchangeBoundary::UpstreamResponse => "upstream-response",
        ExchangeBoundary::ClientResponse => "client-response",
    }
}

pub(crate) async fn decode_content(
    codings: &[String],
    encoded: Vec<u8>,
) -> Result<Vec<u8>, AppError> {
    decode_content_with_limit(codings, encoded, MAX_BODY_READ_BYTES).await
}

pub(crate) async fn decode_content_with_limit(
    codings: &[String],
    encoded: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, AppError> {
    if codings.is_empty() {
        return Ok(encoded);
    }
    let field = HeaderField::try_new("content-encoding", codings.join(", ")).map_err(|_| {
        AppError::new(
            ErrorCategory::InvalidInput,
            "stored content-coding metadata is invalid",
            false,
        )
    })?;
    let headers = HeaderBlock::from_fields(vec![field]);
    let default_limits = ContentLimits::default();
    let preview_limit = NonZeroUsize::new(max_bytes).expect("the decoder hard limit is nonzero");
    let limits = ContentLimits::new(
        preview_limit,
        preview_limit,
        preview_limit,
        default_limits.max_decoder_window_bytes(),
        default_limits.max_expansion_ratio(),
        default_limits.expansion_slack_bytes(),
        default_limits.max_coding_layers(),
    )
    .with_work_limits(default_limits.work_limits());
    let stack = ContentCodingStack::from_headers(&headers, limits.max_coding_layers())
        .map_err(|error| AppError::new(ErrorCategory::InvalidInput, error.to_string(), false))?;
    let mut current = encoded;
    for coding in stack.decode_order() {
        let mut codec = ContentDecoder::with_options(coding, limits, INSPECTION_DECODER_OPTIONS)
            .map_err(|error| AppError::new(ErrorCategory::Unavailable, error.to_string(), false))?;
        let mut frames = codec
            .on_frame(BodyFrame::Data(Bytes::from(current)))
            .await
            .map_err(content_decode_error)?;
        frames.extend(codec.finish().await.map_err(content_decode_error)?);
        let mut decoded_bytes = Vec::new();
        for frame in frames {
            if let BodyFrame::Data(bytes) = frame {
                decoded_bytes.extend_from_slice(&bytes);
            }
        }
        current = decoded_bytes;
    }
    Ok(current)
}

pub(crate) async fn encode_content(
    codings: &[String],
    decoded: Vec<u8>,
) -> Result<Vec<u8>, AppError> {
    if codings.is_empty() {
        return Ok(decoded);
    }
    let field = HeaderField::try_new("content-encoding", codings.join(", ")).map_err(|_| {
        AppError::new(
            ErrorCategory::InvalidInput,
            "stored content-coding metadata is invalid",
            false,
        )
    })?;
    let headers = HeaderBlock::from_fields(vec![field]);
    let default_limits = ContentLimits::default();
    let edit_limit =
        NonZeroUsize::new(MAX_BODY_READ_BYTES).expect("the edit hard limit is nonzero");
    let limits = ContentLimits::new(
        edit_limit,
        edit_limit,
        edit_limit,
        default_limits.max_decoder_window_bytes(),
        default_limits.max_expansion_ratio(),
        default_limits.expansion_slack_bytes(),
        default_limits.max_coding_layers(),
    )
    .with_work_limits(default_limits.work_limits());
    let stack = ContentCodingStack::from_headers(&headers, limits.max_coding_layers())
        .map_err(|error| AppError::new(ErrorCategory::InvalidInput, error.to_string(), false))?;
    let mut current = decoded;
    for coding in stack.encode_order() {
        let mut codec = ContentEncoder::new(coding, limits)
            .map_err(|error| AppError::new(ErrorCategory::Unavailable, error.to_string(), false))?;
        let mut frames = codec
            .on_frame(BodyFrame::Data(Bytes::from(current)))
            .await
            .map_err(content_encode_error)?;
        frames.extend(codec.finish().await.map_err(content_encode_error)?);
        let mut encoded = Vec::new();
        for frame in frames {
            if let BodyFrame::Data(bytes) = frame {
                encoded.extend_from_slice(&bytes);
            }
        }
        current = encoded;
    }
    Ok(current)
}

#[allow(clippy::needless_pass_by_value)]
fn content_decode_error(error: transmog_content::ContentCodecError) -> AppError {
    AppError::new(
        ErrorCategory::InvalidInput,
        format!("content decoding failed: {error}"),
        false,
    )
}

#[allow(clippy::needless_pass_by_value)]
fn content_encode_error(error: transmog_content::ContentCodecError) -> AppError {
    AppError::new(
        ErrorCategory::InvalidInput,
        format!("content encoding failed: {error}"),
        false,
    )
}

pub(crate) fn render_body(
    requested: BodyRepresentation,
    bytes: &[u8],
    charset: Option<&str>,
    media_type: Option<&str>,
    offset: u64,
) -> (&'static str, String, Option<String>, Option<&'static str>) {
    let text = decode_unicode(bytes, charset);
    let text_encoding = text
        .as_ref()
        .and_then(|_| detect_unicode_encoding(bytes, charset));
    match requested {
        BodyRepresentation::Bytes => ("bytes", hex_dump(bytes, offset), None, None),
        BodyRepresentation::Editable => text.map_or_else(
            || ("bytes", hex_dump(bytes, offset), None, None),
            |text| ("original-text", text, None, text_encoding),
        ),
        BodyRepresentation::OriginalText => text.map_or_else(
            || {
                (
                    "unavailable",
                    String::new(),
                    Some("body is not valid presentable Unicode text".to_owned()),
                    None,
                )
            },
            |text| ("original-text", text, None, text_encoding),
        ),
        BodyRepresentation::Formatted => format_json(text.as_deref(), offset).map_or_else(
            || {
                (
                    "unavailable",
                    String::new(),
                    Some("no reviewed formatter accepts this body".to_owned()),
                    None,
                )
            },
            |(formatted, warning)| ("formatted-json", formatted, warning, text_encoding),
        ),
        BodyRepresentation::Auto => {
            if media_type.is_some_and(is_json_media_type)
                && let Some((formatted, warning)) = format_json(text.as_deref(), offset)
            {
                ("formatted-json", formatted, warning, text_encoding)
            } else if let Some(text) = text.filter(|_| media_type.is_none_or(is_text_media_type)) {
                ("original-text", text, None, text_encoding)
            } else {
                ("bytes", hex_dump(bytes, offset), None, None)
            }
        }
        BodyRepresentation::Metadata | BodyRepresentation::Image => unreachable!(),
    }
}

// Keep a split character for the next range without masking malformed
// sequences in the middle of the body or modifying byte/edits views.
fn trim_incomplete_scalar(bytes: &mut Vec<u8>, charset: Option<&str>) {
    let Some(encoding) = detect_unicode_encoding(bytes, charset) else {
        return;
    };
    let mut end = bytes.len();
    match encoding.trim_end_matches("-bom") {
        "utf-8" => {
            if let Err(error) = std::str::from_utf8(bytes)
                && error.error_len().is_none()
            {
                end = error.valid_up_to();
            }
        }
        "utf-16le" | "utf-16be" => {
            end -= end % 2;
            if end >= 2 {
                let pair = [bytes[end - 2], bytes[end - 1]];
                let last = if encoding.starts_with("utf-16le") {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                };
                if (0xd800..=0xdbff).contains(&last) {
                    end -= 2;
                }
            }
        }
        "utf-32le" | "utf-32be" => end -= end % 4,
        _ => {}
    }
    // A preview shorter than a UTF-16/32 byte order mark can have no
    // declared encoding. The full text page will have enough bytes to tell.
    if matches!(bytes.as_slice(), [0xff | 0xfe | 0] | [0, 0] | [0, 0, 0xfe]) {
        end = 0;
    }
    bytes.truncate(end);
}

pub(crate) fn detect_unicode_encoding(
    bytes: &[u8],
    declared: Option<&str>,
) -> Option<&'static str> {
    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        Some("utf-8-bom")
    } else if bytes.starts_with(&[0xff, 0xfe, 0x00, 0x00]) {
        Some("utf-32le-bom")
    } else if bytes.starts_with(&[0x00, 0x00, 0xfe, 0xff]) {
        Some("utf-32be-bom")
    } else if bytes.starts_with(&[0xff, 0xfe]) {
        Some("utf-16le-bom")
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        Some("utf-16be-bom")
    } else {
        match declared
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("utf-16" | "utf-16le") => Some("utf-16le"),
            Some("utf-16be") => Some("utf-16be"),
            Some("utf-32" | "utf-32le") => Some("utf-32le"),
            Some("utf-32be") => Some("utf-32be"),
            Some("us-ascii") => Some("us-ascii"),
            Some("utf-8") | None => Some("utf-8"),
            Some(_) => None,
        }
    }
}

fn is_json_media_type(media_type: &str) -> bool {
    media_type.eq_ignore_ascii_case("application/json")
        || media_type.to_ascii_lowercase().ends_with("+json")
}

pub(crate) fn is_text_media_type(media_type: &str) -> bool {
    let mime = media_type
        .split(';')
        .next()
        .unwrap_or(media_type)
        .trim()
        .to_ascii_lowercase();
    mime.starts_with("text/")
        || is_json_media_type(&mime)
        || mime.ends_with("+xml")
        || matches!(
            mime.as_str(),
            "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/x-www-form-urlencoded"
                | "application/yaml"
                | "application/x-yaml"
        )
}

fn format_json(text: Option<&str>, offset: u64) -> Option<(String, Option<String>)> {
    let text = text?;
    // LUCI pRPC and Angular use these exact anti-XSSI first lines. Only
    // recognize them at the start of the body, never in a later byte range.
    let json = if offset == 0 {
        text.strip_prefix(")]}'\n")
            .or_else(|| text.strip_prefix(")]}',\n"))
            .unwrap_or(text)
    } else {
        text
    };
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let formatted = serde_json::to_string_pretty(&value).ok()?;
    let warning = (json.len() != text.len()).then(|| {
        "XSSI prefix omitted from this formatted view; the original body is unchanged.".to_owned()
    });
    Some((formatted, warning))
}

fn hex_dump(bytes: &[u8], offset: u64) -> String {
    let mut output = String::with_capacity(bytes.len().saturating_mul(4));
    for (line, chunk) in bytes.chunks(16).enumerate() {
        let line_offset = offset.saturating_add((line * 16) as u64);
        let _ = write!(output, "{line_offset:08x}  ");
        for index in 0..16 {
            if let Some(byte) = chunk.get(index) {
                let _ = write!(output, "{byte:02x} ");
            } else {
                output.push_str("   ");
            }
            if index == 7 {
                output.push(' ');
            }
        }
        output.push_str(" |");
        for byte in chunk {
            output.push(if byte.is_ascii_graphic() || *byte == b' ' {
                char::from(*byte)
            } else {
                '.'
            });
        }
        output.push_str("|\n");
    }
    output
}

fn header_summary(block: &HeaderBlock) -> HeaderSummary {
    let total_fields = block.iter().count();
    let value_bytes = block.iter().try_fold(0_u64, |total, field| {
        total.checked_add(u64::try_from(field.original_value_bytes()?).ok()?)
    });
    let serialized_bytes = block.iter().try_fold(2_u64, |total, field| {
        total
            .checked_add(u64::try_from(field.name().len()).ok()?)?
            .checked_add(u64::try_from(field.original_value_bytes()?).ok()?)?
            .checked_add(4)
    });
    HeaderSummary {
        total_fields,
        value_bytes,
        serialized_bytes,
        authorization: if block.iter().any(|field| field.name_eq("authorization")) {
            "present"
        } else {
            "absent"
        },
        proxy_authorization: if block
            .iter()
            .any(|field| field.name_eq("proxy-authorization"))
        {
            "present"
        } else {
            "absent"
        },
    }
}
fn header_view(index: usize, field: &HeaderField) -> HeaderView {
    let (value, binary) = display_bytes(field.value());
    let name = display_text(field.name());
    HeaderView {
        truncated: name.len() < field.name().len()
            || (!field.is_redacted()
                && field.value().len()
                    > if binary {
                        MAX_DISPLAY_BYTES
                    } else {
                        value.len()
                    }),
        index,
        value_bytes: field.original_value_bytes(),
        field_bytes: field
            .original_value_bytes()
            .map(|bytes| field.name().len().saturating_add(bytes).saturating_add(4)),
        name,
        value,
        binary,
        sensitive: field.is_redacted(),
    }
}
fn headers(block: &HeaderBlock) -> Vec<HeaderView> {
    block
        .iter()
        .enumerate()
        .take(512)
        .map(|(index, field)| header_view(index, field))
        .collect()
}

fn body(body: &BodySnapshot) -> BodyView {
    let retained = body
        .retained_prefix
        .get(..body.retained_prefix.len().min(MAX_DISPLAY_BYTES))
        .unwrap_or_default();
    let (display, binary) = display_bytes(retained);
    BodyView {
        boundary: boundary(body.boundary),
        observed_bytes: body.observed_bytes,
        display,
        representation: if body.observed_bytes > 0 && retained.is_empty() {
            "missing"
        } else if binary {
            "hex"
        } else {
            "text"
        },
        truncated: body.truncated
            || body.retained_prefix.len() > MAX_DISPLAY_BYTES
            || body.observed_bytes > body.retained_prefix.len() as u64,
        trailers: body.trailers.as_ref().map_or_else(Vec::new, headers),
    }
}

fn printable(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes).ok().filter(|text| {
        text.chars()
            .all(|character| !character.is_control() || matches!(character, '\r' | '\n' | '\t'))
    })
}

fn hex_text(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len().saturating_mul(3));
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            output.push(' ');
        }
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn display_bytes(bytes: &[u8]) -> (String, bool) {
    if printable(bytes).is_some() {
        (display_text(bytes), false)
    } else {
        (hex_text(&bytes[..bytes.len().min(MAX_DISPLAY_BYTES)]), true)
    }
}

pub(crate) fn display_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .take(MAX_FIELD_CHARS)
        .collect()
}

fn bounded_debug(value: &impl std::fmt::Debug) -> String {
    display_text(format!("{value:?}").as_bytes())
}

pub(crate) fn boundary(value: ExchangeBoundary) -> String {
    match value {
        ExchangeBoundary::ClientRequest => "client-request",
        ExchangeBoundary::UpstreamRequest => "upstream-request",
        ExchangeBoundary::UpstreamResponse => "upstream-response",
        ExchangeBoundary::ClientResponse => "client-response",
    }
    .to_owned()
}

pub(crate) fn message_protocol(
    evidence: &transmog_core::performance::PerformanceEvidence,
    boundary: &str,
    fallback: transmog_core::HttpLegVersion,
) -> String {
    evidence
        .protocols
        .iter()
        .find(|item| item.boundary == boundary)
        .map_or_else(
            || {
                match fallback {
                    transmog_core::HttpLegVersion::Http1 => "HTTP/1.1",
                    transmog_core::HttpLegVersion::Http2 => "HTTP/2",
                    transmog_core::HttpLegVersion::Http3 => "HTTP/3",
                }
                .to_owned()
            },
            |item| item.version.clone(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use transmog_content::{ContentCoding, ContentEncoder};
    use transmog_core::HeaderField;

    #[test]
    fn hostile_text_and_binary_are_explicit_and_bounded() {
        assert_eq!(display_text(b"<script>\n"), "<script>\n");
        let (binary, is_binary) = display_bytes(&[0, 0xff, b'<']);
        assert!(is_binary);
        assert_eq!(binary, "00 ff 3c");
        let long = vec![b'a'; MAX_FIELD_CHARS * 2];
        assert_eq!(display_text(&long).len(), MAX_FIELD_CHARS);
    }

    #[test]
    fn duplicate_sensitive_headers_are_preserved_and_marked() {
        let mut block = HeaderBlock::from_fields(vec![
            HeaderField::try_new("cookie", "redacted").unwrap(),
            HeaderField::try_new("Cookie", "redacted-again").unwrap(),
        ]);
        block.redact_sensitive();
        let view = headers(&block);
        assert_eq!(view.len(), 2);
        assert!(view.iter().all(|field| field.sensitive));
        assert_eq!(view[0].value_bytes, Some(8));
        assert_eq!(view[1].value_bytes, Some(14));
        assert!(view.iter().all(|field| field.value.is_empty()));
    }

    #[test]
    fn retained_credentials_and_original_header_sizes_are_inspectable() {
        let block = HeaderBlock::from_fields(vec![
            HeaderField::try_new("Authorization", "Bearer secret").unwrap(),
        ]);
        let view = headers(&block);
        assert_eq!(view[0].value, "Bearer secret");
        assert!(!view[0].sensitive);
        assert_eq!(view[0].field_bytes, Some(13 + 13 + 4));
    }

    fn assert_converter_headers(snapshot: &SessionSnapshot) {
        let copied = copy_header_from_snapshot(snapshot, "client-request", 700).unwrap();
        assert_eq!(copied.name, "Cookie");
        assert_eq!(copied.value.unwrap(), "a".repeat(5000));
        assert_eq!(
            converter_header_from_snapshot(snapshot, "client-request", 700).unwrap(),
            "a".repeat(5000)
        );
        assert!(converter_header_from_snapshot(snapshot, "client-response", 700).is_err());
        assert!(converter_header_from_snapshot(snapshot, "client-request", 999).is_err());
        let mut changed = snapshot.clone();
        changed.request_heads[0].head.headers = HeaderBlock::from_fields(vec![
            HeaderField::try_new("X-Binary", [0x80, 0xff]).unwrap(),
        ]);
        let binary = copy_header_from_snapshot(&changed, "client-request", 0).unwrap();
        assert!(binary.binary);
        assert_eq!(binary.value.as_deref(), Some("80 FF"));
        changed.request_heads[0].head.headers = HeaderBlock::from_fields(vec![
            HeaderField::try_new("Authorization", "secret").unwrap(),
        ]);
        changed.request_heads[0].head.headers.redact_sensitive();
        let redacted = copy_header_from_snapshot(&changed, "client-request", 0).unwrap();
        assert_eq!(redacted.name, "Authorization");
        assert!(redacted.value.is_none());
    }

    #[tokio::test]
    async fn full_header_measurements_paging_sort_and_copy_cover_fields_after_the_preview() {
        use std::sync::Arc;
        use transmog_core::{
            ClientIdentity, ConnectionId, HttpLegVersion, RequestHead, SessionId, SessionMetadata,
            StreamId, Target,
            intercept::{ExchangeId, ExchangeMetadata},
            observe::{ObserverEvent, ObserverEventKind},
        };
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let mut fields = (0..700)
            .map(|index| HeaderField::try_new(format!("X-{index}"), "v").unwrap())
            .collect::<Vec<_>>();
        fields.push(HeaderField::try_new("Cookie", "a".repeat(5000)).unwrap());
        fields.push(HeaderField::try_new("Authorization", "Bearer secret").unwrap());
        fields.push(HeaderField::try_new("Proxy-Authorization", "Basic proxy-secret").unwrap());
        let block = HeaderBlock::from_fields(fields);
        let expected = block
            .iter()
            .map(|field| (field.name().len() + field.value().len() + 4) as u64)
            .sum::<u64>()
            + 2;
        let target = Target {
            scheme: "http".into(),
            authority: "example.invalid".into(),
            host: "example.invalid".into(),
            port: 80,
            path: "/".into(),
            query: Some(format!("value={}", "x".repeat(20_000))),
        };
        let metadata = Arc::new(ExchangeMetadata::from_session(
            &SessionMetadata {
                session_id: SessionId(1),
                downstream_connection_id: ConnectionId(1),
                stream_id: StreamId(1),
                client_addr: "127.0.0.1:1000".parse().unwrap(),
                client_identity: ClientIdentity::default(),
                proxy_addr: "127.0.0.1:8888".parse().unwrap(),
                ingress_version: HttpLegVersion::Http1,
                egress_version: Some(HttpLegVersion::Http1),
            },
            target.clone(),
        ));
        service.catalog().apply(ObserverEvent {
            exchange_id: ExchangeId(1),
            sequence: 1,
            kind: ObserverEventKind::ExchangeStarted { metadata },
        });
        service.catalog().apply(ObserverEvent {
            exchange_id: ExchangeId(1),
            sequence: 2,
            kind: ObserverEventKind::RequestHeadObserved {
                boundary: ExchangeBoundary::ClientRequest,
                head: RequestHead {
                    method: "GET".into(),
                    target,
                    headers: block.clone(),
                    source_version: HttpLegVersion::Http1,
                },
            },
        });
        let id = "00000000000000000000000000000001";
        assert_converter_headers(&service.catalog().get(ExchangeId(1)).unwrap());
        let full_url = copy_message_url(&service, id, "client-request").unwrap();
        assert_eq!(
            full_url,
            format!("http://example.invalid/?value={}", "x".repeat(20_000))
        );
        assert_eq!(
            copy_message_url(&service, id, "client-response").unwrap(),
            full_url
        );
        assert!(copy_message_url(&service, id, "upstream-response").is_err());
        let page = header_page(&service, id, "client-request", 0, false).unwrap();
        assert_eq!(page.headers.len(), 512);
        assert_eq!(page.summary.total_fields, 703);
        assert_eq!(page.summary.serialized_bytes, Some(expected));
        assert_eq!(page.summary.authorization, "present");
        assert_eq!(page.summary.proxy_authorization, "present");
        let next = header_page(
            &service,
            id,
            "client-request",
            page.next_offset.unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(next.headers.last().unwrap().name, "Proxy-Authorization");
        assert!(next.next_offset.is_none());
        let sorted = header_page(&service, id, "client-request", 0, true).unwrap();
        assert_eq!(sorted.headers[0].name, "Cookie");
        let copied = copy_message_headers(&service, id, "client-request").unwrap();
        assert!(copied.contains(&"a".repeat(5000)));
        assert!(copied.ends_with("Proxy-Authorization: Basic proxy-secret"));
        let mut redacted = block;
        redacted.redact_sensitive();
        assert_eq!(header_summary(&redacted).serialized_bytes, Some(expected));
    }

    #[test]
    fn quoted_header_values_are_escaped_only_by_json_serialization() {
        let block = HeaderBlock::from_fields(vec![
            HeaderField::try_new("sec-ch-ua-platform", r#""Windows""#).unwrap(),
            HeaderField::try_new(
                "sec-ch-ua",
                r#""Chromium";v="154", "Google Chrome";v="154""#,
            )
            .unwrap(),
        ]);
        let view = headers(&block);
        assert_eq!(view[0].value, r#""Windows""#);
        assert_eq!(
            view[1].value,
            r#""Chromium";v="154", "Google Chrome";v="154""#
        );
        let json = serde_json::to_string(&view).unwrap();
        assert!(json.contains(r#""value":"\"Windows\"""#));
        assert!(!json.contains(r#""value":"\\\"Windows\\\"""#));
    }

    #[test]
    fn head_boundaries_match_stored_body_boundary_identifiers() {
        assert_eq!(boundary(ExchangeBoundary::ClientRequest), "client-request");
        assert_eq!(
            boundary(ExchangeBoundary::UpstreamRequest),
            "upstream-request"
        );
        assert_eq!(
            boundary(ExchangeBoundary::UpstreamResponse),
            "upstream-response"
        );
        assert_eq!(
            boundary(ExchangeBoundary::ClientResponse),
            "client-response"
        );
    }

    #[test]
    fn utf_variants_json_and_byte_dump_are_explicit() {
        assert_eq!(
            decode_unicode(b"plain ASCII", None).as_deref(),
            Some("plain ASCII")
        );
        assert_eq!(
            decode_unicode(&[0xff, 0xfe, b'h', 0, b'i', 0], None).as_deref(),
            Some("hi")
        );
        assert_eq!(
            detect_unicode_encoding(&[0xff, 0xfe, b'h', 0], None),
            Some("utf-16le-bom")
        );
        assert_eq!(
            decode_unicode(&[0, 0, 0xfe, 0xff, 0, 0, 0, b'Z'], None).as_deref(),
            Some("Z")
        );
        let rendered = render_body(
            BodyRepresentation::Auto,
            br#"{"a":1}"#,
            Some("utf-8"),
            Some("application/json"),
            0,
        );
        assert_eq!(rendered.0, "formatted-json");
        assert!(rendered.1.contains('\n'));
        assert_eq!(rendered.3, Some("utf-8"));
        assert!(hex_dump(&[0, b'A', 0xff], 16).starts_with("00000010"));
    }

    #[test]
    fn automatic_viewer_respects_binary_and_text_content_types() {
        for (mime, expected) in [
            (Some("text/html; charset=utf-8"), "original-text"),
            (Some("application/problem+json"), "formatted-json"),
            (Some("application/octet-stream"), "bytes"),
            (None, "original-text"),
        ] {
            assert_eq!(
                render_body(
                    BodyRepresentation::Auto,
                    br#"{"ok":true}"#,
                    Some("utf-8"),
                    mime,
                    0
                )
                .0,
                expected
            );
        }
    }

    #[test]
    fn xssi_json_formats_only_known_prefixes_and_preserves_original_views() {
        for prefix in [")]}'\n", ")]}',\n"] {
            let body = format!("{prefix}{{\"ok\":true}}");
            for requested in [BodyRepresentation::Auto, BodyRepresentation::Formatted] {
                let rendered = render_body(
                    requested,
                    body.as_bytes(),
                    Some("utf-8"),
                    Some("application/json"),
                    0,
                );
                assert_eq!(rendered.0, "formatted-json");
                assert_eq!(rendered.1, "{\n  \"ok\": true\n}");
                assert!(
                    rendered
                        .2
                        .as_deref()
                        .unwrap()
                        .contains("XSSI prefix omitted")
                );
                assert_eq!(rendered.3, Some("utf-8"));
            }
            for requested in [
                BodyRepresentation::OriginalText,
                BodyRepresentation::Editable,
            ] {
                let rendered = render_body(requested, body.as_bytes(), None, None, 0);
                assert_eq!(rendered.0, "original-text");
                assert_eq!(rendered.1, body);
                assert_eq!(rendered.2, None);
            }
            let raw = render_body(BodyRepresentation::Bytes, body.as_bytes(), None, None, 0);
            assert_eq!(raw.1, hex_dump(body.as_bytes(), 0));
            assert_eq!(raw.2, None);
            for (mime, expected) in [
                (Some("application/problem+json"), "formatted-json"),
                (Some("text/plain"), "original-text"),
                (None, "original-text"),
                (Some("application/octet-stream"), "bytes"),
            ] {
                assert_eq!(
                    render_body(BodyRepresentation::Auto, body.as_bytes(), None, mime, 0).0,
                    expected
                );
            }
            assert_eq!(
                render_body(
                    BodyRepresentation::Formatted,
                    body.as_bytes(),
                    None,
                    None,
                    0
                )
                .0,
                "formatted-json"
            );
            assert_eq!(
                render_body(
                    BodyRepresentation::Auto,
                    body.as_bytes(),
                    None,
                    Some("application/json"),
                    1,
                )
                .0,
                "original-text"
            );
        }
    }

    #[test]
    fn xssi_json_formats_after_unicode_decoding() {
        let original = ")]}',\n[\"café\",true,null,42]";
        let mut utf8 = vec![0xef, 0xbb, 0xbf];
        utf8.extend_from_slice(original.as_bytes());
        let mut utf16 = vec![0xff, 0xfe];
        utf16.extend(original.encode_utf16().flat_map(u16::to_le_bytes));
        for (bytes, encoding) in [(utf8, "utf-8-bom"), (utf16, "utf-16le-bom")] {
            let rendered = render_body(
                BodyRepresentation::Auto,
                &bytes,
                None,
                Some("application/json"),
                0,
            );
            assert_eq!(rendered.0, "formatted-json");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&rendered.1).unwrap(),
                serde_json::json!(["café", true, null, 42])
            );
            assert!(rendered.2.is_some());
            assert_eq!(rendered.3, Some(encoding));
        }
    }

    #[test]
    fn xssi_json_rejects_near_matches_and_invalid_remainders() {
        for body in [
            ")]}'{}",
            ")]}'\r\n{}",
            ")]}',\r\n{}",
            " )]}'\n{}",
            "\n)]}'\n{}",
            ")]}' \n{}",
            "while(1);{}",
            "for(;;);{}",
            "callback({})",
            ")]}'\n)]}'\n{}",
            ")]}'\n",
            ")]}',\ninvalid",
            ")]}'\n{\"incomplete\":",
            ")]}'\n{} trailing",
            ")]}'\n{} {}",
        ] {
            let automatic = render_body(
                BodyRepresentation::Auto,
                body.as_bytes(),
                None,
                Some("application/json"),
                0,
            );
            assert_eq!(automatic.0, "original-text", "{body:?}");
            assert_eq!(automatic.1, body);
            assert_eq!(automatic.2, None);
            let explicit = render_body(
                BodyRepresentation::Formatted,
                body.as_bytes(),
                None,
                None,
                0,
            );
            assert_eq!(explicit.0, "unavailable", "{body:?}");
            assert_eq!(explicit.1, "");
            assert!(!explicit.2.unwrap().contains("XSSI"));
        }
        let plain = render_body(
            BodyRepresentation::Auto,
            br#"{"prefix":")]}'"}"#,
            None,
            Some("application/json"),
            0,
        );
        assert_eq!(plain.0, "formatted-json");
        assert_eq!(plain.2, None);
    }

    #[tokio::test]
    async fn preview_decoder_supports_every_content_coding() {
        for coding in [
            ContentCoding::Gzip,
            ContentCoding::Deflate,
            ContentCoding::Brotli,
            ContentCoding::Zstd,
        ] {
            let mut codec = ContentEncoder::new(coding, ContentLimits::default()).unwrap();
            let mut frames = codec
                .on_frame(BodyFrame::Data(Bytes::from_static(b"encoded preview")))
                .await
                .unwrap();
            frames.extend(codec.finish().await.unwrap());
            let encoded_bytes = frames
                .into_iter()
                .filter_map(|frame| match frame {
                    BodyFrame::Data(bytes) => Some(bytes),
                    BodyFrame::Trailers(_) => None,
                })
                .flatten()
                .collect::<Vec<_>>();
            assert_eq!(
                decode_content(&[coding.as_str().to_owned()], encoded_bytes)
                    .await
                    .unwrap(),
                b"encoded preview"
            );
        }
    }

    #[tokio::test]
    async fn preview_decoder_accepts_raw_deflate_and_coding_stacks() {
        // Raw RFC 1951 stream, as sent by OneCollector with Content-Encoding: deflate.
        let raw = vec![0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
        assert_eq!(
            decode_content(&["deflate".into()], raw.clone())
                .await
                .unwrap(),
            b"hello"
        );
        let stacked = encode_content(&["gzip".into()], raw).await.unwrap();
        assert_eq!(
            decode_content(&["deflate".into(), "gzip".into()], stacked)
                .await
                .unwrap(),
            b"hello"
        );
    }

    #[tokio::test]
    async fn preview_decoder_rejects_damaged_deflate_streams() {
        for invalid in [
            vec![0xcb, 0x48, 0xcd],             // Truncated raw stream.
            vec![0x78, 0x9c, 0xcb, 0x48, 0xcd], // Truncated zlib stream.
            vec![
                0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0, 0, 0, 0,
            ], // Bad checksum.
            vec![0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0xff], // Trailing data.
        ] {
            assert!(decode_content(&["deflate".into()], invalid).await.is_err());
        }
    }

    #[tokio::test]
    async fn identity_decoding_keeps_bytes_without_an_encoding_header() {
        for bytes in [vec![], vec![0, 255, 72, 0, 105, 0]] {
            assert_eq!(decode_content(&[], bytes.clone()).await.unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn autoresponse_edits_restore_every_original_content_coding() {
        for coding in ["gzip", "deflate", "br", "zstd"] {
            let encoded = encode_content(&[coding.to_owned()], b"edited response".to_vec())
                .await
                .unwrap();
            assert_ne!(encoded, b"edited response");
            assert_eq!(
                decode_content(&[coding.to_owned()], encoded).await.unwrap(),
                b"edited response"
            );
        }
    }
}
