#![deny(missing_docs)]

//! Bounded Session Archive Zip import and export adapters.
//!
//! Strict mode emits the conventional OPC content-types member, a legacy HTML
//! index, an explicit `raw/` directory, three `raw/<id>_{c,s,m}` files per HTTP
//! exchange, and `raw/<id>_w.txt` frame lists for established `WebSockets`.
//! Missing heads use labeled compatibility placeholders without altering evidence.
//! The native format remains authoritative because SAZ cannot represent every
//! proxy boundary or hook effect.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io::{Seek, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use serde::Serialize;
use thiserror::Error;
use transmog_capture::{
    CaptureExporter, CaptureRecordKind, CapturedHeader, ExportReport, RecoveredCapture,
};
use transmog_core::observe::ExchangeBoundary;
use zip::{
    CompressionMethod, ZipWriter,
    write::{FileOptions, SimpleFileOptions},
};

mod connections;
mod evidence;
mod import;
mod metadata;
mod tls;
mod websocket;
mod websocket_import;
#[cfg(test)]
mod websocket_tests;
mod xml_text;
pub use evidence::{FailureEvidence, SessionEvidence};
pub use import::{
    ArchiveBody, ArchiveMessage, ArchiveMetadata, ArchiveSession, ArchiveWebSocket, SazArchive,
    SazImportLimits, SazIndex, SazIssue, recorded_asterisk_target, retained_transfer_codings,
};
pub use tls::{
    tls_alps, tls_http3_alps, tls_negotiation_details, tls_negotiation_details_for_capture,
    tls_network_profile,
};

/// Label for the recorded Fiddler certificate policy result in TLS details.
pub const FIDDLER_CERTIFICATE_POLICY: &str = "Fiddler server certificate policy errors";
/// Label for the source CONNECT reference in TLS details.
pub const FIDDLER_CONNECT_SESSION: &str = "Fiddler CONNECT session";
/// Saved evidence field for the source CONNECT number independent of TLS.
pub const FIDDLER_CONNECT_SESSION_EVIDENCE: &str = "FiddlerConnectSession";
/// Namespaced flag preserving the original CONNECT number when a SAZ is renumbered.
pub const ORIGINAL_FIDDLER_CONNECT_FLAG: &str = "x-transmog-fiddler-source-connect";
/// Namespaced flag preserving a session's source number when a SAZ is renumbered.
pub const ORIGINAL_SAZ_SESSION_FLAG: &str = "x-transmog-original-saz-session";
/// Prefix identifying Fiddler CONNECT text in saved session diagnostics.
pub const FIDDLER_CONNECT_DIAGNOSTIC: &str = "Fiddler CONNECT diagnostic";
/// Conventional SAZ flag preserving proxy diagnostic text outside the HTTP entity.
pub const FIDDLER_CONNECT_DIAGNOSTIC_FLAG: &str = "x-transmog-fiddler-connect-diagnostic";
/// Count of WebSocket observations that were incomplete or unavailable at export.
pub const WEBSOCKET_OMITTED_FLAG: &str = "x-transmog-websocket-omitted";
/// Marker for missing history whose original observation count is unknown.
pub const WEBSOCKET_HISTORY_UNAVAILABLE_FLAG: &str = "x-transmog-websocket-history-unavailable";
/// Indicates that the conventional request head is a projected WebSocket CONNECT.
pub const WEBSOCKET_REQUEST_PROJECTION_FLAG: &str = "x-transmog-websocket-request-projected";

const CONTENT_TYPES: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
    "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">",
    "<Default Extension=\"txt\" ContentType=\"text/plain\"/>",
    "<Default Extension=\"xml\" ContentType=\"text/xml\"/>",
    "<Default Extension=\"htm\" ContentType=\"text/html\"/>",
    "</Types>"
);

/// SAZ compatibility profile.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SazMode {
    /// Emit conventional SAZ members only.
    #[default]
    Strict,
    /// Also emit a namespaced fidelity manifest.
    Extended,
}

/// SAZ conversion limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SazLimits {
    /// Maximum exchanges scanned from one native capture.
    pub max_sessions: usize,
    /// Maximum retained request or response body per exchange.
    pub max_body_bytes_per_direction: usize,
    /// Maximum ZIP members emitted.
    pub max_entries: usize,
}

impl Default for SazLimits {
    fn default() -> Self {
        Self {
            max_sessions: 1_000_000,
            max_body_bytes_per_direction: 256 * 1024 * 1024,
            max_entries: 4_000_003,
        }
    }
}

impl SazLimits {
    /// Export local evidence without a separate session, body or member quota.
    #[must_use]
    pub const fn format_maximum() -> Self {
        Self {
            max_sessions: usize::MAX,
            max_body_bytes_per_direction: usize::MAX,
            max_entries: usize::MAX,
        }
    }

    fn metadata_bytes(self) -> usize {
        if self == Self::format_maximum() {
            usize::MAX
        } else {
            SazImportLimits::default().max_metadata_bytes
        }
    }

    fn validate(self) -> Result<Self, SazError> {
        if self.max_sessions == 0 || self.max_body_bytes_per_direction == 0 || self.max_entries < 5
        {
            return Err(SazError::InvalidLimits);
        }
        Ok(self)
    }
}

/// Detailed conversion result.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SazReport {
    /// Sessions emitted, including sessions with placeholder heads.
    pub sessions: usize,
    /// Sessions with an explicitly labeled placeholder for an uncaptured head.
    pub placeholder_sessions: usize,
    /// Generated CONNECT connection-context rows, independent of captured exchanges.
    pub connection_sessions: usize,
    /// Emitted sessions whose retained body was incomplete.
    pub incomplete_bodies: usize,
    /// ZIP members emitted.
    pub entries: usize,
    /// Final archive length.
    pub bytes: u64,
}

/// SAZ exporter requiring a seekable destination for ZIP finalization.
pub struct SazExporter<W> {
    output: Option<W>,
    mode: SazMode,
    limits: SazLimits,
    report: Option<SazReport>,
    password: Option<transmog_capture::CapturePassword>,
}

impl<W: Write + Seek> SazExporter<W> {
    /// Creates a strict compatibility exporter.
    ///
    /// # Errors
    ///
    /// Returns [`SazError::InvalidLimits`] for zero or inconsistent bounds.
    pub fn new(output: W, mode: SazMode, limits: SazLimits) -> Result<Self, SazError> {
        Ok(Self {
            output: Some(output),
            mode,
            limits: limits.validate()?,
            report: None,
            password: None,
        })
    }

    /// Opt in to AES-256 encryption of every file member in the new archive.
    ///
    /// # Errors
    /// Rejects empty passwords before writing any archive bytes.
    pub fn encrypted(
        mut self,
        password: transmog_capture::CapturePassword,
    ) -> Result<Self, SazError> {
        if password.bytes().is_empty() {
            return Err(SazError::InvalidPassword);
        }
        self.password = Some(password);
        Ok(self)
    }

    fn file_options(&self) -> FileOptions<'_, '_, ()> {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .large_file(true);
        self.password.as_ref().map_or(options, |password| {
            options.with_aes_encryption_bytes(zip::AesMode::Aes256, password.bytes())
        })
    }

    /// Returns the report after a successful export.
    pub fn report(&self) -> Option<SazReport> {
        self.report
    }

    /// Returns the finalized destination.
    ///
    /// # Errors
    ///
    /// Returns [`SazError::NotExported`] before a successful export.
    pub fn into_inner(self) -> Result<W, SazError> {
        if self.report.is_none() {
            return Err(SazError::NotExported);
        }
        self.output.ok_or(SazError::NotExported)
    }
}

impl<W: Write + Seek> CaptureExporter for SazExporter<W> {
    type Error = SazError;

    fn export(&mut self, capture: &RecoveredCapture) -> Result<ExportReport, Self::Error> {
        self.export_with_progress(capture, |_, _| {})
    }
}

impl<W: Write + Seek> SazExporter<W> {
    /// Exports every exchange, reporting completed sessions while writing.
    /// Missing heads use labeled compatibility placeholders, never captured evidence.
    ///
    /// # Errors
    /// Returns the same storage, framing and limit errors as [`CaptureExporter::export`].
    #[allow(clippy::too_many_lines)] // Keep the ZIP transaction and its finalization in one owned pipeline.
    pub fn export_with_progress(
        &mut self,
        capture: &RecoveredCapture,
        progress: impl Fn(usize, usize),
    ) -> Result<ExportReport, SazError> {
        if self.report.is_some() {
            return Err(SazError::AlreadyExported);
        }
        let mut output = self.output.take().ok_or(SazError::AlreadyExported)?;
        let starting_position = output.stream_position()?;
        let sessions = collect_sessions(capture, self.limits, self.mode)?;
        let connections = connections::summaries(&sessions);
        let total = sessions.len().saturating_add(connections.len());
        if total > self.limits.max_sessions {
            return Err(SazError::SessionLimitExceeded);
        }
        let mut ordered = sessions
            .into_iter()
            .map(|(id, session)| (Some(id), session))
            .chain(connections.into_iter().map(|session| (None, session)))
            .collect::<Vec<_>>();
        ordered.sort_by_key(|(_, session)| {
            let time = ordering_time(session);
            (
                time.is_none(),
                time.unwrap_or_default(),
                u8::from(time.is_some() && session.kind == SessionKind::Captured),
            )
        });
        let reused_connect_sessions = mapped_connect_sessions(&ordered);
        progress(0, total);
        let mut writer = ZipWriter::new(output);
        let options = self.file_options();
        write_member(
            &mut writer,
            "[Content_Types].xml",
            CONTENT_TYPES.as_bytes(),
            options,
        )?;
        // Fiddler validates this directory entry before scanning request files;
        // file names with a raw/ prefix do not satisfy that archive check.
        writer.add_directory("raw/", SimpleFileOptions::default())?;
        let mut report = SazReport {
            entries: 2,
            ..SazReport::default()
        };
        let metadata_bytes = self.limits.metadata_bytes();
        report.entries += write_trace_context(
            &mut writer,
            capture,
            options,
            self.limits.max_entries.saturating_sub(report.entries),
            metadata_bytes,
        )?;
        if self.mode == SazMode::Extended {
            report.entries += evidence::write_sources(
                &mut writer,
                capture,
                options,
                self.limits.max_entries.saturating_sub(report.entries),
                metadata_bytes,
            )?;
        }
        let mut manifest = Vec::new();
        for ((exchange_id, session), reused_connect_session) in
            ordered.iter_mut().zip(reused_connect_sessions)
        {
            session.projected_connect_id = reused_connect_session;
            if exchange_id.is_some() && (session.request.is_none() || session.response.is_none()) {
                report.placeholder_sessions = report.placeholder_sessions.saturating_add(1);
            }
            let session_id = report.sessions.saturating_add(1);
            let (incomplete, certificate_summaries_written) = write_http_session(
                &mut writer,
                session_id,
                session,
                self.mode,
                options,
                self.limits.max_entries.saturating_sub(report.entries),
                metadata_bytes,
            )?;
            report.sessions += 1;
            report.entries += 3;
            if websocket::has_frame_list(session) {
                if report.entries >= self.limits.max_entries {
                    return Err(SazError::EntryLimitExceeded);
                }
                writer.start_file(format!("raw/{session_id}_w.txt"), options)?;
                websocket::write_messages(&mut writer, &session.websocket_messages)?;
                report.entries += 1;
            }
            if let Some(exchange_id) = exchange_id {
                if self.mode == SazMode::Extended {
                    report.entries += evidence::write_session(
                        &mut writer,
                        session,
                        *exchange_id,
                        session_id,
                        options,
                        self.limits.max_entries.saturating_sub(report.entries),
                        certificate_summaries_written,
                        metadata_bytes,
                    )?;
                }
                report.incomplete_bodies += usize::from(incomplete);
                manifest.push(ManifestSession {
                    saz_id: session_id,
                    native_exchange_id: exchange_id.to_string(),
                    incomplete,
                });
            } else {
                report.connection_sessions += 1;
            }
            progress(report.sessions, total);
        }
        if self.mode == SazMode::Extended {
            if report.entries >= self.limits.max_entries {
                return Err(SazError::EntryLimitExceeded);
            }
            let manifest = serde_json::to_vec_pretty(&Manifest {
                format: "transmog-saz-extension-v1",
                source_sealed: capture.sealed,
                source_truncated_tail: capture.truncated_tail,
                sessions: &manifest,
            })?;
            if manifest.len() > metadata_bytes {
                return Err(SazError::MetadataLimitExceeded);
            }
            write_member(&mut writer, "transmog/manifest.json", &manifest, options)?;
            report.entries = report.entries.saturating_add(1);
        }
        if report.entries < self.limits.max_entries {
            writer.start_file("_index.htm", options)?;
            write_legacy_index(&mut writer, &ordered)?;
            report.entries += 1;
        }
        let mut output = writer.finish()?;
        output.flush()?;
        report.bytes = output.stream_position()?.saturating_sub(starting_position);
        self.output = Some(output);
        self.report = Some(report);
        Ok(ExportReport {
            records: report.sessions,
            bytes: report.bytes,
        })
    }
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // Independent stream, body completeness and loss evidence.
struct Session<'a> {
    stream: Option<transmog_core::stream::StreamProtocol>,
    started_authority: Option<String>,
    websocket_messages: Vec<transmog_core::stream::StreamMessage>,
    websocket_omitted: usize,
    kind: SessionKind,
    projected_connect_id: Option<usize>,
    evidence: SessionEvidence,
    route_diagnostics: Vec<String>,
    client_ip_without_port: Option<IpAddr>,
    client_body_length: Option<u64>,
    upstream_response_head: Option<(String, bool)>,
    request_method_missing: bool,
    request_headers_missing: bool,
    request_body_utf8: bool,
    response_body_utf8: bool,
    saz_response_flattened: bool,
    request_ended_before_breakpoints: bool,
    breakpoint_effects: transmog_capture::BreakpointPreviewEffects,
    breakpoint_request_body: transmog_capture::BreakpointRequestBodyEvidence,
    extended_websocket_handshake: bool,
    started_unix_nanos: Option<u128>,
    ordering_unix_nanos: Option<u128>,
    request: Option<CapturedRequest>,
    response: Option<CapturedResponse>,
    request_body: HttpBody<'a>,
    response_body: HttpBody<'a>,
    request_body_completion: BodyCompletion,
    response_body_completion: BodyCompletion,
    loss: bool,
    terminal: TerminalState,
    request_representation: Option<serde_json::Value>,
    response_representation: Option<serde_json::Value>,
}

fn mapped_connect_sessions(ordered: &[(Option<u128>, Session)]) -> Vec<Option<usize>> {
    use serde_json::Value;
    fn source<'a>(session: &'a Session<'_>) -> Option<(&'a str, &'a Value)> {
        let source = session.evidence.provenance.as_ref()?.get("source")?;
        Some((source.get("traceId")?.as_str()?, source.get("sazSource")?))
    }
    let mut parents = BTreeMap::new();
    for (position, (exchange, session)) in ordered.iter().enumerate() {
        if exchange.is_some()
            && session
                .request
                .as_ref()
                .is_some_and(|head| head.method == "CONNECT")
            && let Some((trace, reference)) = source(session)
            && let Some(number) = reference.get("session").and_then(Value::as_u64)
        {
            parents
                .entry((trace, number))
                .and_modify(|assigned| *assigned = None)
                .or_insert(Some(position + 1));
        }
    }
    ordered
        .iter()
        .map(|(_, session)| {
            let (trace, reference) = source(session)?;
            let parent = reference.get("connectSession")?.as_u64()?;
            parents.get(&(trace, parent)).copied().flatten()
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum SessionKind {
    #[default]
    Captured,
    ConnectionContext,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum TerminalState {
    #[default]
    Open,
    Completed,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum BodyCompletion {
    #[default]
    Pending,
    Complete,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum BodySamples {
    #[default]
    Intact,
    // The source flags truncation but supplied every observed byte so far.
    Truncated,
    // Later samples would create false adjacency in the single SAZ entity.
    Gap,
}

#[derive(Default)]
struct HttpBody<'a> {
    parts: Vec<Cow<'a, [u8]>>,
    len: usize,
    samples: BodySamples,
}

impl From<Vec<u8>> for HttpBody<'_> {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            len: bytes.len(),
            parts: vec![Cow::Owned(bytes)],
            samples: BodySamples::Intact,
        }
    }
}

impl<'a> HttpBody<'a> {
    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn observe(
        &mut self,
        bytes: &'a [u8],
        observed: usize,
        truncated: bool,
        closed: bool,
        limit: usize,
    ) -> Result<(), SazError> {
        if bytes.len() > observed {
            return Err(SazError::InvalidArchive);
        }
        if closed || self.samples == BodySamples::Gap {
            self.samples = BodySamples::Gap;
            return Ok(());
        }
        if bytes.len() < observed {
            self.samples = BodySamples::Gap;
        } else if truncated {
            self.samples = BodySamples::Truncated;
        }
        if bytes.is_empty() {
            return Ok(());
        }
        self.len = self
            .len
            .checked_add(bytes.len())
            .filter(|&len| len <= limit)
            .ok_or(SazError::BodyLimitExceeded)?;
        // Borrow the recovered samples. Coalesce tiny fragments to bound
        // descriptor overhead and the number of calls into the ZIP writer.
        if bytes.len() < 1024
            && let Some(last) = self.parts.last_mut()
            && (last.len() < 1024
                || matches!(last, Cow::Owned(_)) && last.len() + bytes.len() <= 8192)
        {
            last.to_mut().extend_from_slice(bytes);
        } else {
            self.parts.push(Cow::Borrowed(bytes));
        }
        Ok(())
    }
}

#[derive(Clone)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: Vec<CapturedHeader>,
}

#[derive(Clone)]
struct CapturedResponse {
    status: u16,
    headers: Vec<CapturedHeader>,
}

#[derive(Serialize)]
struct Manifest<'a> {
    format: &'static str,
    source_sealed: bool,
    source_truncated_tail: bool,
    sessions: &'a [ManifestSession],
}

#[derive(Serialize)]
struct ManifestSession {
    saz_id: usize,
    native_exchange_id: String,
    incomplete: bool,
}

#[allow(clippy::too_many_lines)]
fn collect_sessions(
    capture: &RecoveredCapture,
    limits: SazLimits,
    mode: SazMode,
) -> Result<BTreeMap<u128, Session<'_>>, SazError> {
    let mut sessions = BTreeMap::<u128, Session>::new();
    let mut head_terminated = BTreeSet::new();
    let mut upstream_responses = BTreeMap::new();
    let mut bodyless_upstream_requests = BTreeSet::new();
    for record in &capture.records {
        if record.exchange_id == 0 {
            continue;
        }
        if !sessions.contains_key(&record.exchange_id) && sessions.len() >= limits.max_sessions {
            return Err(SazError::SessionLimitExceeded);
        }
        let session = sessions.entry(record.exchange_id).or_default();
        session.breakpoint_request_body.observe(&record.kind);
        match &record.kind {
            CaptureRecordKind::StreamState(state) => {
                session.stream = Some(state.protocol);
            }
            CaptureRecordKind::StreamMessage(message) => {
                if matches!(message.kind.as_str(), "event" | "heartbeat" | "fields")
                    || session.stream == Some(transmog_core::stream::StreamProtocol::Sse)
                {
                    session.stream = Some(transmog_core::stream::StreamProtocol::Sse);
                } else {
                    session
                        .stream
                        .get_or_insert(transmog_core::stream::StreamProtocol::WebSocket);
                    session.websocket_messages.push(message.clone());
                }
            }
            CaptureRecordKind::ExchangeStarted {
                client_addr,
                client_identity,
                authority,
                started_unix_nanos,
                ..
            } => {
                // Imported capture records historically used this endpoint when the client was unknown.
                if !client_addr.parse::<SocketAddr>().is_ok_and(|addr| {
                    addr.ip().is_unspecified()
                        || (addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST) && addr.port() == 0)
                }) {
                    session.evidence.client_addr = Some(client_addr.clone());
                }
                session.evidence.client_identity = Some(client_identity.clone());
                session.started_authority = Some(authority.clone());
                session.started_unix_nanos = Some(*started_unix_nanos);
            }
            CaptureRecordKind::Performance(performance) => {
                session.evidence.performance.merge_recorded(performance);
            }
            CaptureRecordKind::RouteAttempt { protocol, outcome }
                if mode == SazMode::Extended && limits == SazLimits::format_maximum() =>
            {
                session
                    .route_diagnostics
                    .push(format!("Saved upstream attempt {protocol}: {outcome}"));
            }
            CaptureRecordKind::Unknown { kind, payload } if kind == "entry-provenance" => {
                session.evidence.provenance = Some(payload.clone());
            }
            CaptureRecordKind::Unknown { kind, payload }
                if kind == transmog_capture::BREAKPOINT_PREVIEW_EVIDENCE_KIND
                    && payload["version"].as_u64() == Some(1) =>
            {
                let gaps = &payload["requestHeadGaps"];
                session.request_method_missing = gaps["method"].as_bool() == Some(true);
                session.request_headers_missing = gaps["headers"].as_bool() == Some(true);
                session.request_body_utf8 |= payload["requestBodyUtf8"].as_bool() == Some(true);
                session.response_body_utf8 |= payload["responseBodyUtf8"].as_bool() == Some(true);
                session.saz_response_flattened |=
                    payload["sazResponseFlattened"].as_bool() == Some(true);
                session.request_ended_before_breakpoints |=
                    payload["requestEndedBeforeBreakpoints"].as_bool() == Some(true);
                session.extended_websocket_handshake |=
                    payload["extendedWebsocketHandshake"].as_bool() == Some(true);
            }
            kind @ CaptureRecordKind::HookEffect { .. }
                if transmog_capture::request_ended_before_breakpoints(kind) =>
            {
                session.request_ended_before_breakpoints = true;
            }
            CaptureRecordKind::Unknown { kind, payload }
                if kind == transmog_capture::BREAKPOINT_PREVIEW_EFFECTS_KIND =>
            {
                if let Some(effects) =
                    transmog_capture::BreakpointPreviewEffects::from_payload(payload)
                {
                    session.breakpoint_effects.merge(effects);
                }
            }
            CaptureRecordKind::Unknown { kind, payload }
                if kind == "observed-client-ip" && payload["version"].as_u64() == Some(1) =>
            {
                session.client_ip_without_port = payload["ip"]
                    .as_str()
                    .and_then(|ip| ip.parse::<IpAddr>().ok())
                    .filter(|ip| !ip.is_unspecified());
            }
            CaptureRecordKind::Unknown { kind, payload }
                if kind == "message-admission" && payload["version"].as_u64() == Some(1) =>
            {
                session.client_body_length = payload["clientBodyLength"]
                    .as_u64()
                    .or(session.client_body_length);
                if mode == SazMode::Extended
                    && payload["upstreamResponseEndedAtHeaders"].as_bool() == Some(true)
                {
                    head_terminated.insert(record.exchange_id);
                }
            }
            CaptureRecordKind::Unknown { kind, payload } if kind == "request-order" => {
                if payload["version"].as_u64() == Some(1) {
                    session.evidence.request_order = payload["ordinal"].as_str().map(str::to_owned);
                }
            }
            CaptureRecordKind::Unknown { kind, payload } if kind == "body-representation" => {
                match payload["boundary"].as_str() {
                    Some("client-request") => {
                        session.request_representation = Some(payload.clone());
                    }
                    Some("client-response") => {
                        session.response_representation = Some(payload.clone());
                    }
                    _ => {}
                }
            }
            CaptureRecordKind::Unknown { kind, payload } if kind == "body-completed" => {
                match payload["boundary"].as_str() {
                    Some("client-request") => {
                        session.request_body_completion = BodyCompletion::Complete;
                    }
                    Some("client-response") => {
                        session.response_body_completion = BodyCompletion::Complete;
                    }
                    Some("upstream-request" | "upstream-response") => {}
                    _ => return Err(SazError::InvalidArchive),
                }
            }
            CaptureRecordKind::Trailers {
                boundary: ExchangeBoundary::ClientRequest,
                headers,
            } => session.evidence.request_trailers.clone_from(headers),
            CaptureRecordKind::Trailers {
                boundary: ExchangeBoundary::ClientResponse,
                headers,
            } => session.evidence.response_trailers.clone_from(headers),
            CaptureRecordKind::RequestHead {
                boundary: ExchangeBoundary::ClientRequest,
                method,
                target,
                headers,
            } => {
                session.request = Some(CapturedRequest {
                    method: method.clone(),
                    target: target.clone(),
                    headers: headers.clone(),
                });
            }
            CaptureRecordKind::RequestHead {
                boundary: ExchangeBoundary::UpstreamRequest,
                method,
                ..
            } if mode == SazMode::Extended => {
                if method.eq_ignore_ascii_case("HEAD") || method.eq_ignore_ascii_case("CONNECT") {
                    bodyless_upstream_requests.insert(record.exchange_id);
                } else {
                    bodyless_upstream_requests.remove(&record.exchange_id);
                }
            }
            CaptureRecordKind::ResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                status,
                headers,
            } => {
                session.response = Some(CapturedResponse {
                    status: *status,
                    headers: headers.clone(),
                });
            }
            CaptureRecordKind::ResponseHead {
                boundary: ExchangeBoundary::UpstreamResponse,
                status,
                headers,
            } if mode == SazMode::Extended => {
                upstream_responses.insert(record.exchange_id, (*status, headers.as_slice()));
            }
            CaptureRecordKind::BodySegment {
                boundary,
                byte_count,
                bytes,
                truncated,
            } => {
                let (body, completed) = match boundary {
                    ExchangeBoundary::ClientRequest => {
                        (&mut session.request_body, session.request_body_completion)
                    }
                    ExchangeBoundary::ClientResponse => {
                        (&mut session.response_body, session.response_body_completion)
                    }
                    ExchangeBoundary::UpstreamRequest | ExchangeBoundary::UpstreamResponse => {
                        continue;
                    }
                };
                body.observe(
                    bytes.as_deref().unwrap_or_default(),
                    *byte_count,
                    *truncated,
                    session.loss || completed == BodyCompletion::Complete,
                    limits.max_body_bytes_per_direction,
                )?;
            }
            CaptureRecordKind::Loss { count, .. } => session.loss |= *count != 0,
            CaptureRecordKind::Completed => session.terminal = TerminalState::Completed,
            CaptureRecordKind::Failed { category, message } => {
                session.terminal = TerminalState::Failed;
                session.evidence.failure = Some(FailureEvidence {
                    category: category.clone(),
                    message: message.clone(),
                });
            }
            _ => {}
        }
    }
    for (exchange_id, session) in &mut sessions {
        // Extended SAZ has no standalone route records. Use its existing
        // provenance diagnostics after collecting records in either order.
        if !session.route_diagnostics.is_empty()
            && let Some(notes) = session
                .evidence
                .provenance
                .as_mut()
                .and_then(|entry| entry.pointer_mut("/source/diagnostics"))
                .and_then(serde_json::Value::as_array_mut)
        {
            notes.extend(
                session
                    .route_diagnostics
                    .drain(..)
                    .map(serde_json::Value::String),
            );
        }
        if let Some(request) = &mut session.request
            && let Some(target) = recorded_asterisk_target(
                &request.method,
                &request.target,
                session.started_authority.as_deref(),
            )
        {
            request.target = transmog_capture::recorded_request_target(&target);
        }
        websocket::validate(session)?;
        session.breakpoint_effects.request_body_changed |=
            session.breakpoint_request_body.changed();
        if let Some((status, headers)) = upstream_responses.get(exchange_id)
            && let Some(version) = session
                .evidence
                .performance
                .protocols
                .iter()
                .find(|item| item.boundary == "upstream-response")
                .and_then(|item| match item.version.as_str() {
                    "HTTP/1.0" | "HTTP/1.1" => Some(transmog_core::HttpLegVersion::Http1),
                    "HTTP/2" | "HTTP/2.0" => Some(transmog_core::HttpLegVersion::Http2),
                    "HTTP/3" | "HTTP/3.0" => Some(transmog_core::HttpLegVersion::Http3),
                    _ => None,
                })
        {
            let ended_at_headers = version != transmog_core::HttpLegVersion::Http1
                && head_terminated.contains(exchange_id)
                && !bodyless_upstream_requests.contains(exchange_id);
            session.upstream_response_head =
                evidence::UpstreamResponseEvidence::encode(*status, version, headers, limits)
                    .map(|encoded| (encoded, ended_at_headers));
        }
    }
    Ok(sessions)
}

fn apply_representation(
    headers: &mut Vec<CapturedHeader>,
    representation: &serde_json::Value,
    bytes: usize,
) {
    let codings = representation["contentCodings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect::<Vec<_>>();
    let preserve_codings = content_codings_match(headers, &codings);
    let has_framing = headers.iter().any(|field| {
        field.name.eq_ignore_ascii_case(b"content-length")
            || field.name.eq_ignore_ascii_case(b"transfer-encoding")
    });
    headers.retain(|field| {
        if field.name.eq_ignore_ascii_case(b"content-encoding") {
            return preserve_codings;
        }
        ![
            b"content-type".as_slice(),
            b"content-length",
            b"transfer-encoding",
        ]
        .iter()
        .any(|name| field.name.eq_ignore_ascii_case(name))
    });
    let mut add = |name: &str, value: String| {
        headers.push(CapturedHeader {
            name: name.as_bytes().to_vec(),
            value: Some(value.into_bytes()),
            original_value_bytes: None,
        });
    };
    if let Some(media) = representation["mediaType"].as_str() {
        add(
            "Content-Type",
            representation["charset"].as_str().map_or_else(
                || media.into(),
                |charset| format!("{media}; charset={charset}"),
            ),
        );
    }
    if !preserve_codings && !codings.is_empty() {
        add("Content-Encoding", codings.join(", "));
    }
    if bytes != 0 || has_framing {
        add("Content-Length", bytes.to_string());
    }
}

fn content_codings_match(headers: &[CapturedHeader], codings: &[&str]) -> bool {
    let mut expected = codings.iter();
    for field in headers
        .iter()
        .filter(|field| field.name.eq_ignore_ascii_case(b"content-encoding"))
    {
        let Some(value) = field
            .value
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
        else {
            return false;
        };
        for coding in value
            .split(',')
            .map(str::trim)
            .filter(|coding| !coding.is_empty() && !coding.eq_ignore_ascii_case("identity"))
        {
            if expected
                .next()
                .is_none_or(|expected| !coding.eq_ignore_ascii_case(expected))
            {
                return false;
            }
        }
    }
    expected.next().is_none()
}

fn body_finished(
    representation: Option<&serde_json::Value>,
    completion: BodyCompletion,
    terminal: TerminalState,
    retained_bytes: usize,
) -> bool {
    representation.map_or(
        completion == BodyCompletion::Complete || terminal == TerminalState::Completed,
        |saved| {
            saved["complete"].as_bool() == Some(true)
                && saved["retainedBytes"].as_u64() == u64::try_from(retained_bytes).ok()
        },
    )
}

fn response_has_no_entity(request_method: &str, status: u16) -> bool {
    status == 304
        || request_method == "HEAD"
        || request_method == "CONNECT" && (200..300).contains(&status)
}

fn render_request<'a>(
    request: &CapturedRequest,
    body: &'a HttpBody<'a>,
    trailers: &[CapturedHeader],
    protocol: &str,
    chunked: Option<&[CapturedHeader]>,
) -> Result<(WireMessage<'a>, bool), SazError> {
    validate_line_component(request.method.as_bytes())?;
    validate_line_component(request.target.as_bytes())?;
    let asterisk = import::saved_asterisk_target(&request.method, &request.target);
    let target = if asterisk.is_some() {
        "*".into()
    } else if request.method == "CONNECT" {
        let uri = import::request_uri(&request.target).map_err(|_| SazError::UnsafeWireField)?;
        let authority = uri.authority().ok_or(SazError::UnsafeWireField)?;
        format!(
            "{}:{}",
            authority.host(),
            authority.port_u16().unwrap_or(443)
        )
    } else {
        request.target.clone()
    };
    let mut output = Vec::new();
    output.extend_from_slice(request.method.as_bytes());
    output.push(b' ');
    output.extend_from_slice(target.as_bytes());
    output.extend_from_slice(format!(" {protocol}\r\n").as_bytes());
    let generated_host = (protocol == "HTTP/1.1" || asterisk.is_some())
        && !request
            .headers
            .iter()
            .any(|header| header.value.is_some() && header.name.eq_ignore_ascii_case(b"host"));
    if generated_host {
        let authority = if let Some((_, authority)) = asterisk {
            std::borrow::Cow::Borrowed(authority)
        } else if request.method == "CONNECT" {
            std::borrow::Cow::Borrowed(target.as_str())
        } else {
            let uri =
                import::request_uri(&request.target).map_err(|_| SazError::UnsafeWireField)?;
            std::borrow::Cow::Owned(
                uri.authority()
                    .ok_or(SazError::UnsafeWireField)?
                    .as_str()
                    .to_owned(),
            )
        };
        if authority.contains('@') {
            return Err(SazError::UnsafeWireField);
        }
        validate_line_component(authority.as_bytes())?;
        output.extend_from_slice(b"Host: ");
        output.extend_from_slice(authority.as_bytes());
        output.extend_from_slice(b"\r\n");
    }
    let wire = render_entity(output, &request.headers, body, trailers, chunked)?;
    Ok((wire, generated_host))
}

fn render_response<'a>(
    response: &CapturedResponse,
    body: &'a HttpBody<'a>,
    trailers: &[CapturedHeader],
    protocol: &str,
    reason: &str,
    bodyless: bool,
) -> Result<WireMessage<'a>, SazError> {
    if !(100..=999).contains(&response.status) {
        return Err(SazError::UnsafeWireField);
    }
    let output = format!("{protocol} {} {reason}\r\n", response.status).into_bytes();
    if reason.contains(['\r', '\n']) {
        return Err(SazError::UnsafeWireField);
    }
    let headers = cache_headers_first(&response.headers);
    // Framing headers on a bodyless response are evidence about another
    // representation. They do not require a chunk terminator or an entity.
    let chunked = if bodyless {
        None
    } else {
        chunked_headers(&headers, trailers)
    };
    render_entity(output, &headers, body, trailers, chunked.as_deref())
}

fn cache_headers_first(headers: &[CapturedHeader]) -> std::borrow::Cow<'_, [CapturedHeader]> {
    let positions = headers
        .iter()
        .enumerate()
        .filter_map(|(index, field)| {
            (field.name.eq_ignore_ascii_case(b"cache-control")
                || field.name.eq_ignore_ascii_case(b"expires"))
            .then_some(index)
        })
        .collect::<Vec<_>>();
    let mut expiry_seen = false;
    let needs_ordering = positions.iter().any(|&index| {
        if headers[index].name.eq_ignore_ascii_case(b"expires") {
            expiry_seen = true;
            false
        } else {
            expiry_seen
        }
    });
    if !needs_ordering {
        return std::borrow::Cow::Borrowed(headers);
    }
    let ordered = positions
        .iter()
        .filter(|&&index| headers[index].name.eq_ignore_ascii_case(b"cache-control"))
        .chain(
            positions
                .iter()
                .filter(|&&index| headers[index].name.eq_ignore_ascii_case(b"expires")),
        )
        .map(|&index| headers[index].clone());
    let mut result = headers.to_vec();
    for (index, field) in positions.iter().copied().zip(ordered) {
        result[index] = field;
    }
    std::borrow::Cow::Owned(result)
}

fn render_headers(output: &mut Vec<u8>, headers: &[CapturedHeader]) -> Result<(), SazError> {
    for header in headers {
        let Some(value) = &header.value else {
            continue;
        };
        if header.name.contains(&b'\r')
            || header.name.contains(&b'\n')
            || value.contains(&b'\r')
            || value.contains(&b'\n')
        {
            return Err(SazError::UnsafeWireField);
        }
        output.extend_from_slice(&header.name);
        output.extend_from_slice(b": ");
        output.extend_from_slice(value);
        output.extend_from_slice(b"\r\n");
    }
    Ok(())
}

fn validate_line_component(value: &[u8]) -> Result<(), SazError> {
    if value.is_empty() || value.contains(&b'\r') || value.contains(&b'\n') {
        return Err(SazError::UnsafeWireField);
    }
    Ok(())
}

fn chunked_headers(
    headers: &[CapturedHeader],
    trailers: &[CapturedHeader],
) -> Option<Vec<CapturedHeader>> {
    // Native segments contain entity bytes, never HTTP chunk framing. Normalize
    // framing only when captured Transfer-Encoding or actual trailers require it.
    if trailers.is_empty()
        && !headers
            .iter()
            .any(|field| field.name.eq_ignore_ascii_case(b"transfer-encoding"))
    {
        return None;
    }
    let mut fields = headers
        .iter()
        .filter(|field| {
            ![
                b"transfer-encoding".as_slice(),
                b"content-length",
                b"trailer",
            ]
            .iter()
            .any(|name| field.name.eq_ignore_ascii_case(name))
        })
        .cloned()
        .collect::<Vec<_>>();
    fields.push(connections::header("Transfer-Encoding", "chunked"));
    Some(fields)
}

// Validate the framing before starting a member, then stream the retained prefix.
struct WireMessage<'a> {
    prefix: Vec<u8>,
    body: &'a HttpBody<'a>,
    suffix: Vec<u8>,
}

impl WireMessage<'_> {
    fn write_to<W: Write + Seek>(
        &self,
        writer: &mut ZipWriter<W>,
        name: &str,
        options: FileOptions<'_, '_, ()>,
    ) -> Result<(), SazError> {
        writer.start_file(name, options)?;
        writer.write_all(&self.prefix)?;
        for part in &self.body.parts {
            writer.write_all(part)?;
        }
        writer.write_all(&self.suffix)?;
        Ok(())
    }
}

fn render_entity<'a>(
    mut prefix: Vec<u8>,
    headers: &[CapturedHeader],
    body: &'a HttpBody<'a>,
    trailers: &[CapturedHeader],
    chunked: Option<&[CapturedHeader]>,
) -> Result<WireMessage<'a>, SazError> {
    render_headers(&mut prefix, chunked.unwrap_or(headers))?;
    prefix.extend_from_slice(b"\r\n");
    let mut suffix = Vec::new();
    if chunked.is_some() {
        if !body.is_empty() {
            write!(&mut prefix, "{:X}\r\n", body.len())?;
            suffix.extend_from_slice(b"\r\n");
        }
        suffix.extend_from_slice(b"0\r\n");
        render_headers(&mut suffix, trailers)?;
        suffix.extend_from_slice(b"\r\n");
    }
    Ok(WireMessage {
        prefix,
        body,
        suffix,
    })
}

fn request_headers_lost(original: &[CapturedHeader], archived: &[CapturedHeader]) -> bool {
    fn by_name(headers: &[CapturedHeader]) -> BTreeMap<Vec<u8>, Vec<Option<&[u8]>>> {
        let mut by_name = BTreeMap::<_, Vec<_>>::new();
        for field in headers {
            by_name
                .entry(field.name.to_ascii_lowercase())
                .or_default()
                .push(field.value.as_deref());
        }
        by_name
    }

    // Wire members omit redacted fields and parsing trims surrounding whitespace.
    original.iter().any(|field| {
        field
            .value
            .as_deref()
            .is_none_or(|value| value != value.trim_ascii())
    }) || (original != archived && by_name(original) != by_name(archived))
}

fn write_legacy_index(
    output: &mut impl Write,
    sessions: &[(Option<u128>, Session)],
) -> std::io::Result<()> {
    output.write_all(b"<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Session archive</title></head><body><table><thead><tr><th>Session</th><th>Files</th><th>Method</th><th>Target</th><th>Status</th></tr></thead><tbody>\n")?;
    let mut row = String::new();
    for (position, (_, session)) in sessions.iter().enumerate() {
        let id = position + 1;
        row.clear();
        write!(row, "<tr><td>{id}</td><td><a href='raw/{id}_c.txt'>C</a>&nbsp;<a href='raw/{id}_s.txt'>S</a>&nbsp;<a href='raw/{id}_m.xml'>M</a>").expect("string formatting");
        if websocket::has_frame_list(session) {
            write!(row, "&nbsp;<a href='raw/{id}_w.txt'>W</a>").expect("string formatting");
        }
        row.push_str("</td><td>");
        if let Some(request) = &session.request {
            index_text(&mut row, &request.method);
        }
        row.push_str("</td><td>");
        if let Some(request) = &session.request {
            index_text(&mut row, &request.target);
        }
        row.push_str("</td><td>");
        if let Some(response) = &session.response {
            write!(row, "{}", response.status).expect("string formatting");
        }
        row.push_str("</td></tr>\n");
        output.write_all(row.as_bytes())?;
    }
    output.write_all(b"</tbody></table></body></html>\n")
}

fn index_text(output: &mut String, value: &str) {
    let mut chars = value.chars();
    for ch in chars.by_ref().take(512) {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            ch if ch.is_control() => output.push('\u{fffd}'),
            ch => output.push(ch),
        }
    }
    if chars.next().is_some() {
        output.push('…');
    }
}

const fn reason_phrase(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Content Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

fn connection_reason(session: &Session) -> &'static str {
    use transmog_core::performance::TransportOutcome;

    match session
        .evidence
        .performance
        .transports
        .iter()
        .find(|transport| transport.leg == "upstream")
        .map_or_default(|transport| transport.outcome)
    {
        TransportOutcome::Connected => "Connection Established",
        TransportOutcome::DnsFailed => "Transmog - DNS Lookup Failed",
        TransportOutcome::TcpFailed => "Transmog - Connection Failed",
        TransportOutcome::TlsFailed => "Transmog - TLS Handshake Failed",
        TransportOutcome::PolicyRejected => "Transmog - Connection Rejected",
        TransportOutcome::Unavailable => "Transmog - Upstream outcome unavailable",
    }
}

fn response_reason<'a>(
    session: &'a Session,
    response: &CapturedResponse,
    websocket_handshake: bool,
    diagnostic_reason: &'a str,
) -> &'a str {
    if session.response.is_none() {
        diagnostic_reason
    } else if websocket_handshake {
        "Switching Protocols"
    } else if session.kind == SessionKind::ConnectionContext {
        connection_reason(session)
    } else if session
        .request
        .as_ref()
        .is_some_and(|request| request.method == "CONNECT")
        && response.status == 200
        && metadata::reason(session).is_none_or(|reason| reason == "OK")
    {
        "Connection Established"
    } else {
        metadata::reason(session).unwrap_or_else(|| reason_phrase(response.status))
    }
}

#[allow(clippy::too_many_lines)] // Keep each conventional HTTP triplet and its metadata together.
fn write_http_session<W: Write + Seek>(
    writer: &mut ZipWriter<W>,
    id: usize,
    session: &Session,
    mode: SazMode,
    options: FileOptions<'_, '_, ()>,
    remaining: usize,
    metadata_bytes: usize,
) -> Result<(bool, bool), SazError> {
    if remaining < 3 {
        return Err(SazError::EntryLimitExceeded);
    }
    let placeholder_request = CapturedRequest {
        method: "GET".into(),
        target: "http://transmog.invalid/uncaptured-request".into(),
        headers: vec![
            placeholder_header("Request headers were not captured"),
            length_header(session.request_body.len()),
        ],
    };
    let diagnostic = response_diagnostic(session);
    let placeholder_response = CapturedResponse {
        status: diagnostic.0,
        headers: vec![
            placeholder_header("Response headers were not captured"),
            connections::header(
                "X-Transmog-Generated",
                "SAZ diagnostic; not a server response",
            ),
        ],
    };
    let original_request = session.request.as_ref().unwrap_or(&placeholder_request);
    let represented = session
        .request_representation
        .as_ref()
        .zip(session.request.as_ref())
        .map(|(representation, request)| {
            let mut request = request.clone();
            apply_representation(
                &mut request.headers,
                representation,
                session.request_body.len(),
            );
            request
        });
    let request = represented.as_ref().unwrap_or(original_request);
    let websocket_request = websocket::request(session, request);
    let request = websocket_request.as_ref().unwrap_or(request);
    let request_incomplete = session.request_body.samples != BodySamples::Intact
        || session.loss
        || (session.request_representation.is_none()
            && session
                .client_body_length
                .is_some_and(|length| length != session.request_body.len() as u64))
        || !body_finished(
            session.request_representation.as_ref(),
            session.request_body_completion,
            session.terminal,
            session.request_body.len(),
        );
    let response_incomplete = session.response_body.samples != BodySamples::Intact
        || session.loss
        || !body_finished(
            session.response_representation.as_ref(),
            session.response_body_completion,
            session.terminal,
            session.response_body.len(),
        );
    let request_trailers = &session.evidence.request_trailers;
    let chunked = chunked_headers(&request.headers, request_trailers);
    let request_headers_projected = mode == SazMode::Strict
        && session.request.is_some()
        && request_headers_lost(
            &original_request.headers,
            chunked.as_deref().unwrap_or(&request.headers),
        );
    let (request_wire, generated_host) = render_request(
        request,
        &session.request_body,
        request_trailers,
        &metadata::protocol(session, "client-request"),
        chunked.as_deref(),
    )?;
    // Preserve retained bytes even when their head is missing. Only an empty,
    // uncaptured response gets explanatory text for ordinary Fiddler inspectors.
    let diagnostic_body;
    let response_body = if session.response.is_none() && session.response_body.is_empty() {
        diagnostic_body = HttpBody::from(diagnostic.2.into_bytes());
        &diagnostic_body
    } else {
        &session.response_body
    };
    let mut placeholder_response = placeholder_response;
    placeholder_response
        .headers
        .push(length_header(response_body.len()));
    if session.response_body.is_empty() {
        placeholder_response.headers.push(CapturedHeader {
            name: b"Content-Type".to_vec(),
            value: Some(b"text/plain; charset=utf-8".to_vec()),
            original_value_bytes: None,
        });
    }
    let bodyless = response_body.is_empty()
        && session.evidence.response_trailers.is_empty()
        && session.response.as_ref().is_some_and(|response| {
            response_has_no_entity(&original_request.method, response.status)
        });
    let represented = session
        .response_representation
        .as_ref()
        .zip(session.response.as_ref())
        .filter(|_| !bodyless)
        .map(|(representation, response)| {
            let mut response = response.clone();
            apply_representation(
                &mut response.headers,
                representation,
                session.response_body.len(),
            );
            response
        });
    let response_before_connect_diagnostics = represented
        .as_ref()
        .or(session.response.as_ref())
        .unwrap_or(&placeholder_response);
    let opaque_response =
        connections::opaque_response(session, response_before_connect_diagnostics);
    let response = opaque_response
        .as_ref()
        .unwrap_or(response_before_connect_diagnostics);
    let websocket_response = websocket::response(session, response);
    let response = websocket_response.as_ref().unwrap_or(response);
    let reason = response_reason(
        session,
        response,
        websocket_response.is_some(),
        diagnostic.1,
    );
    let response_protocol = metadata::protocol(session, "client-response");
    let render = |response| {
        render_response(
            response,
            response_body,
            &session.evidence.response_trailers,
            &response_protocol,
            reason,
            bodyless,
        )
    };
    let mut response_wire = render(response)?;
    let metadata = metadata::render(
        session,
        id,
        request_incomplete,
        response_incomplete,
        metadata::RequestProjection {
            headers_missing: request_headers_projected,
            generated_host,
            asterisk_authority: import::saved_asterisk_target(&request.method, &request.target)
                .map(|(_, authority)| authority),
        },
        mode,
        metadata_bytes,
    )?;
    if opaque_response.is_some()
        && websocket_response.is_none()
        && import::check_rendered_response_head(&response_wire.prefix, &metadata, &request.method)
            .is_err()
    {
        // The CONNECT details also live in metadata. Keep the original head
        // readable if adding those display fields would exceed its budget.
        response_wire = render(response_before_connect_diagnostics)?;
    }
    request_wire.write_to(writer, &format!("raw/{id}_c.txt"), options)?;
    response_wire.write_to(writer, &format!("raw/{id}_s.txt"), options)?;
    write_member(
        writer,
        &format!("raw/{id}_m.xml"),
        metadata.as_bytes(),
        options,
    )?;
    Ok((
        request_incomplete || response_incomplete,
        metadata.contains("<CertificateChainInfo>"),
    ))
}

fn ordering_time(session: &Session) -> Option<u128> {
    session
        .started_unix_nanos
        .or_else(|| {
            session
                .evidence
                .performance
                .points
                .iter()
                .find(|point| {
                    point.milestone == transmog_core::performance::Milestone::RequestHeaders
                })
                .map(|point| u128::from(point.unix_millis) * 1_000_000)
        })
        .or(session.ordering_unix_nanos)
}

fn response_diagnostic(session: &Session) -> (u16, &'static str, String) {
    use transmog_core::performance::TransportOutcome;
    let outcome = session
        .evidence
        .performance
        .transports
        .iter()
        .rev()
        .find(|transport| transport.leg == "upstream")
        .map(|transport| transport.outcome);
    let (status, reason, explanation) = match outcome {
        Some(TransportOutcome::DnsFailed) => (
            502,
            "Transmog - DNS Lookup Failed",
            "DNS lookup failed while opening the upstream connection.",
        ),
        Some(TransportOutcome::TcpFailed) => (
            502,
            "Transmog - Connection Failed",
            "The upstream TCP connection could not be opened.",
        ),
        Some(TransportOutcome::TlsFailed) => (
            502,
            "Transmog - TLS Handshake Failed",
            "Upstream TLS negotiation or certificate verification failed.",
        ),
        _ if pending_at_save(session) => (
            599,
            "Transmog - Request still active at save",
            "This exchange was still active when the trace was saved.",
        ),
        _ => (
            599,
            "Transmog response not captured",
            "Response headers were not captured.",
        ),
    };
    let target = session
        .request
        .as_ref()
        .map_or("Unavailable", |request| request.target.as_str());
    let mut body = format!("[Transmog] {explanation}\r\nTarget: {target}\r\n");
    if let Some(failure) = &session.evidence.failure {
        use std::fmt::Write as _;
        let _ = write!(
            body,
            "Recorded failure ({}): {}\r\n",
            failure.category, failure.message
        );
    }
    body.push_str(
        "\r\nThis is not a server response. This diagnostic was generated for SAZ export.\r\n",
    );
    (status, reason, body)
}

fn pending_at_save(session: &Session) -> bool {
    let message = "This exchange was still active when the trace was saved.";
    session
        .evidence
        .failure
        .as_ref()
        .is_some_and(|failure| failure.category == "incomplete" || failure.message == message)
        || session
            .evidence
            .provenance
            .as_ref()
            .and_then(|entry| entry["source"]["diagnostics"].as_array())
            .is_some_and(|notes| {
                notes.iter().any(|note| {
                    note.as_str() == Some(&format!("Saved failure (incomplete): {message}"))
                })
            })
}

fn placeholder_header(message: &str) -> CapturedHeader {
    CapturedHeader {
        name: b"X-Transmog-Placeholder".to_vec(),
        value: Some(message.as_bytes().to_vec()),
        original_value_bytes: None,
    }
}

fn length_header(bytes: usize) -> CapturedHeader {
    CapturedHeader {
        name: b"Content-Length".to_vec(),
        value: Some(bytes.to_string().into_bytes()),
        original_value_bytes: None,
    }
}

fn write_trace_context<W: Write + Seek>(
    writer: &mut ZipWriter<W>,
    capture: &RecoveredCapture,
    options: FileOptions<'_, '_, ()>,
    remaining: usize,
    metadata_bytes: usize,
) -> Result<usize, SazError> {
    let metadata = capture
        .records
        .iter()
        .rev()
        .find_map(|record| match &record.kind {
            CaptureRecordKind::Unknown { kind, payload }
                if record.exchange_id == 0 && kind == "trace-metadata" =>
            {
                Some(payload)
            }
            _ => None,
        });
    let Some(metadata) = metadata else {
        return Ok(0);
    };
    if remaining == 0 {
        return Err(SazError::EntryLimitExceeded);
    }
    let bytes = serde_json::to_vec(metadata)?;
    if bytes.len() > metadata_bytes {
        return Err(SazError::MetadataLimitExceeded);
    }
    write_member(writer, "transmog/trace-metadata.json", &bytes, options)?;
    Ok(1)
}

fn write_member<W: Write + Seek>(
    writer: &mut ZipWriter<W>,
    name: &str,
    bytes: &[u8],
    options: FileOptions<'_, '_, ()>,
) -> Result<(), SazError> {
    writer.start_file(name, options)?;
    writer.write_all(bytes)?;
    Ok(())
}

/// SAZ conversion failure.
#[derive(Debug, Error)]
pub enum SazError {
    /// Encrypted archive requires a transient password.
    #[error("This SAZ archive requires a password")]
    PasswordRequired,
    /// Supplied password was rejected by the ZIP encryption reader.
    #[error("The SAZ password is incorrect")]
    InvalidPassword,
    /// Archive member names collide or escape the archive namespace.
    #[error("SAZ contains an unsafe or duplicate member name")]
    UnsafeMember,
    /// Archive content uses an unsupported compression or encryption method.
    #[error("SAZ member compression or encryption is unsupported")]
    UnsupportedMember,
    /// Malformed HTTP framing or session metadata.
    #[error("SAZ contains malformed HTTP or metadata")]
    InvalidArchive,
    /// A finite import byte or metadata bound was exceeded.
    #[error("SAZ import resource limit exceeded")]
    ImportLimitExceeded,
    /// Caller canceled the bounded import.
    #[error("SAZ import canceled")]
    Canceled,
    /// Limits were zero or inconsistent.
    #[error("SAZ limits are invalid")]
    InvalidLimits,
    /// Exporter was already consumed.
    #[error("SAZ exporter has already produced an archive")]
    AlreadyExported,
    /// Destination was requested before export.
    #[error("SAZ exporter has not produced an archive")]
    NotExported,
    /// Session count exceeded its finite bound.
    #[error("SAZ session limit exceeded")]
    SessionLimitExceeded,
    /// ZIP member count exceeded its finite bound.
    #[error("SAZ entry limit exceeded")]
    EntryLimitExceeded,
    /// Capture context exceeds the bounded importer-compatible metadata size.
    #[error("SAZ trace metadata exceeds its four MiB limit")]
    MetadataLimitExceeded,
    /// Retained body bytes exceeded the per-direction bound.
    #[error("SAZ body limit exceeded")]
    BodyLimitExceeded,
    /// Captured values could inject or corrupt raw HTTP wire rendering.
    #[error("SAZ capture contains an unsafe HTTP wire field")]
    UnsafeWireField,
    /// ZIP writer failed.
    #[error("SAZ ZIP failure: {0}")]
    Zip(#[from] zip::result::ZipError),
    /// Destination I/O failed.
    #[error("SAZ I/O failure: {0}")]
    Io(#[from] std::io::Error),
    /// Extended manifest serialization failed.
    #[error("SAZ manifest failure: {0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use transmog_capture::CaptureRecord;

    use super::*;

    #[test]
    fn connect_exports_an_authority_form_destination_instead_of_a_url() {
        for (target, authority) in [
            ("https://example.test:8443/", "example.test:8443"),
            ("https://[::1]:443/", "[::1]:443"),
            ("https://example.test/", "example.test:443"),
        ] {
            let request = CapturedRequest {
                method: "CONNECT".into(),
                target: target.into(),
                headers: Vec::new(),
            };
            let empty = HttpBody::default();
            let (bytes, _) = render_request(&request, &empty, &[], "HTTP/1.1", None).unwrap();
            assert!(
                bytes
                    .prefix
                    .starts_with(format!("CONNECT {authority} HTTP/1.1\r\n").as_bytes())
            );
        }
    }

    #[test]
    fn conventional_export_keeps_native_heads_above_the_saz_viewer_field_limit() {
        let mut source = capture(true, true);
        let field_count = import::MAX_CAPTURED_HEADER_FIELDS + 1;
        for record in &mut source.records {
            if let CaptureRecordKind::RequestHead { headers, .. }
            | CaptureRecordKind::ResponseHead { headers, .. } = &mut record.kind
            {
                headers.extend(std::iter::repeat_n(
                    connections::header("X-Fixture", "synthetic"),
                    field_count,
                ));
            }
        }
        for mode in [SazMode::Strict, SazMode::Extended] {
            let (bytes, report) = export(mode, &source);
            assert_eq!(report.sessions, 1);
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
            for name in ["raw/1_c.txt", "raw/1_s.txt"] {
                let wire = String::from_utf8(member(&mut archive, name)).unwrap();
                assert_eq!(
                    wire.lines()
                        .filter(|line| *line == "X-Fixture: synthetic")
                        .count(),
                    field_count
                );
            }
        }
    }

    #[test]
    fn encrypted_saz_round_trips_and_produces_interop_fixtures() {
        let password = transmog_capture::CapturePassword::new("Transmog-interop-password".into());
        let capture = capture(true, true);
        for (name, mode) in [("strict", SazMode::Strict), ("extended", SazMode::Extended)] {
            let mut exporter =
                SazExporter::new(Cursor::new(Vec::new()), mode, SazLimits::default())
                    .unwrap()
                    .encrypted(password.clone())
                    .unwrap();
            exporter.export(&capture).unwrap();
            let bytes = exporter.into_inner().unwrap().into_inner();
            assert!(matches!(
                SazArchive::open(Cursor::new(bytes.clone()), SazImportLimits::default()),
                Err(SazError::PasswordRequired)
            ));
            let mut wrong = SazArchive::with_password(
                Cursor::new(bytes.clone()),
                SazImportLimits::default(),
                Some(transmog_capture::CapturePassword::new("incorrect".into())),
            )
            .unwrap();
            assert!(matches!(
                wrong.index(|_, _| {}, || false),
                Err(SazError::InvalidPassword)
            ));
            let mut archive = SazArchive::with_password(
                Cursor::new(bytes.clone()),
                SazImportLimits::default(),
                Some(password.clone()),
            )
            .unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            assert_eq!(index.sessions.len(), 1);
            let mut body = Vec::new();
            archive
                .copy_body(
                    &index.sessions[0].request.as_ref().unwrap().body,
                    &mut body,
                    || false,
                )
                .unwrap();
            assert_eq!(body, b"req");
            if let Some(directory) = std::env::var_os("TRANSMOG_SAZ_INTEROP_DIR") {
                let root = std::path::PathBuf::from(directory);
                std::fs::write(root.join(format!("{name}-encrypted.saz")), bytes).unwrap();
                std::fs::write(
                    root.join(format!("{name}-plain.saz")),
                    export(mode, &capture).0,
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn external_zipcrypto_imports_exact_binary_without_extraction() {
        let Some(directory) = std::env::var_os("TRANSMOG_SAZ_INTEROP_DIR") else {
            return;
        };
        let bytes =
            std::fs::read(std::path::PathBuf::from(directory).join("external-zipcrypto.saz"))
                .unwrap();
        let mut archive = SazArchive::with_password(
            Cursor::new(bytes),
            SazImportLimits::default(),
            Some(transmog_capture::CapturePassword::new(
                "Transmog-interop-password".into(),
            )),
        )
        .unwrap();
        let index = archive.index(|_, _| {}, || false).unwrap();
        let mut body = Vec::new();
        archive
            .copy_body(
                &index.sessions[0].request.as_ref().unwrap().body,
                &mut body,
                || false,
            )
            .unwrap();
        assert_eq!(body.len(), 262_144);
        assert!(
            body.iter()
                .enumerate()
                .all(|(index, byte)| usize::from(*byte) == index % 256)
        );
    }

    #[test]
    fn aes_128_192_and_256_archives_import_without_extraction() {
        for mode in [
            zip::AesMode::Aes128,
            zip::AesMode::Aes192,
            zip::AesMode::Aes256,
        ] {
            let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
            writer
                .start_file(
                    "raw/1_c.txt",
                    SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated)
                        .with_aes_encryption(mode, "password"),
                )
                .unwrap();
            writer
                .write_all(
                    b"POST https://example.test/upload HTTP/1.1\r\nContent-Length: 3\r\n\r\nreq",
                )
                .unwrap();
            let bytes = writer.finish().unwrap().into_inner();
            let mut archive = SazArchive::with_password(
                Cursor::new(bytes),
                SazImportLimits::default(),
                Some(transmog_capture::CapturePassword::new("password".into())),
            )
            .unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let mut body = Vec::new();
            archive
                .copy_body(
                    &index.sessions[0].request.as_ref().unwrap().body,
                    &mut body,
                    || false,
                )
                .unwrap();
            assert_eq!(body, b"req");
        }
    }

    fn capture(include_response: bool, include_body: bool) -> RecoveredCapture {
        let headers = vec![
            CapturedHeader {
                name: b"host".to_vec(),
                value: Some(b"example.test".to_vec()),
                original_value_bytes: None,
            },
            CapturedHeader {
                name: b"authorization".to_vec(),
                value: None,
                original_value_bytes: None,
            },
        ];
        let mut records = vec![CaptureRecord {
            sequence: 1,
            exchange_id: 42,
            kind: CaptureRecordKind::RequestHead {
                boundary: ExchangeBoundary::ClientRequest,
                method: "POST".to_owned(),
                target: "https://example.test/upload".to_owned(),
                headers: headers.clone(),
            },
        }];
        if include_body {
            records.push(CaptureRecord {
                sequence: 2,
                exchange_id: 42,
                kind: CaptureRecordKind::BodySegment {
                    boundary: ExchangeBoundary::ClientRequest,
                    byte_count: 3,
                    bytes: Some(b"req".to_vec()),
                    truncated: false,
                },
            });
        } else {
            records.push(CaptureRecord {
                sequence: 2,
                exchange_id: 42,
                kind: CaptureRecordKind::BodySegment {
                    boundary: ExchangeBoundary::ClientRequest,
                    byte_count: 3,
                    bytes: None,
                    truncated: true,
                },
            });
        }
        if include_response {
            records.extend([
                CaptureRecord {
                    sequence: 3,
                    exchange_id: 42,
                    kind: CaptureRecordKind::ResponseHead {
                        boundary: ExchangeBoundary::ClientResponse,
                        status: 200,
                        headers: vec![CapturedHeader {
                            name: b"content-type".to_vec(),
                            value: Some(b"text/plain".to_vec()),
                            original_value_bytes: None,
                        }],
                    },
                },
                CaptureRecord {
                    sequence: 4,
                    exchange_id: 42,
                    kind: CaptureRecordKind::BodySegment {
                        boundary: ExchangeBoundary::ClientResponse,
                        byte_count: 3,
                        bytes: Some(b"res".to_vec()),
                        truncated: false,
                    },
                },
                CaptureRecord {
                    sequence: 5,
                    exchange_id: 42,
                    kind: CaptureRecordKind::Completed,
                },
            ]);
        }
        RecoveredCapture {
            records,
            valid_bytes: 0,
            truncated_tail: false,
            sealed: true,
        }
    }

    fn export(mode: SazMode, capture: &RecoveredCapture) -> (Vec<u8>, SazReport) {
        export_with_limits(mode, capture, SazLimits::default())
    }

    fn export_with_limits(
        mode: SazMode,
        capture: &RecoveredCapture,
        limits: SazLimits,
    ) -> (Vec<u8>, SazReport) {
        let mut exporter = SazExporter::new(Cursor::new(Vec::new()), mode, limits).unwrap();
        exporter.export(capture).unwrap();
        let report = exporter.report().unwrap();
        let bytes = exporter.into_inner().unwrap().into_inner();
        (bytes, report)
    }

    #[test]
    fn local_asterisk_requests_keep_the_long_original_authority() {
        let host = "a".repeat(70_000);
        let authority = format!("{}:443", host.to_ascii_uppercase());
        let mut source = capture(true, false);
        source.records[0].kind = CaptureRecordKind::RequestHead {
            boundary: ExchangeBoundary::ClientRequest,
            method: "OPTIONS".into(),
            target: format!(
                "https://{authority}{}",
                transmog_capture::ASTERISK_TARGET_SUFFIX
            ),
            headers: vec![connections::header("Host", &host)],
        };
        for mode in [SazMode::Strict, SazMode::Extended] {
            let (bytes, _) = export_with_limits(mode, &source, SazLimits::format_maximum());
            let mut archive =
                SazArchive::open(Cursor::new(bytes), SazImportLimits::format_maximum()).unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let session = &index.sessions[0];
            let head = session
                .request
                .as_ref()
                .unwrap()
                .request_head(&session.metadata)
                .unwrap();
            assert_eq!(head.target.path, "*");
            assert_eq!(head.target.authority, authority);
        }
    }

    #[test]
    fn direct_export_recovers_a_legacy_native_asterisk_target() {
        let mut source = capture(true, false);
        source.records[0].kind = CaptureRecordKind::RequestHead {
            boundary: ExchangeBoundary::ClientRequest,
            method: "OPTIONS".into(),
            target: "https://legacy.example.test:8443*".into(),
            headers: Vec::new(),
        };
        source.records.insert(
            0,
            CaptureRecord {
                sequence: 0,
                exchange_id: 42,
                kind: CaptureRecordKind::ExchangeStarted {
                    client_addr: "127.0.0.1:1234".into(),
                    client_identity: transmog_core::ClientIdentity::LocalUnknown,
                    listener_addr: "127.0.0.1:8888".into(),
                    authority: "legacy.example.test:8443".into(),
                    started_unix_nanos: 0,
                },
            },
        );
        for mode in [SazMode::Strict, SazMode::Extended] {
            let (bytes, _) = export(mode, &source);
            let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
            let request = member(&mut zip, "raw/1_c.txt");
            assert!(
                request.starts_with(b"OPTIONS * HTTP/1.1\r\nHost: legacy.example.test:8443\r\n")
            );
        }
    }

    #[test]
    fn saved_message_admission_is_bounded_and_preserves_header_redaction() {
        use transmog_core::performance::{PerformanceEvidence, ProtocolObservation};

        for (mode, version, value_bytes, expected_end, split_admission, local) in [
            (SazMode::Strict, "HTTP/2.0", 4, None, false, false),
            (SazMode::Strict, "HTTP/2.0", 4, None, true, false),
            (SazMode::Extended, "HTTP/2.0", 4, Some(true), false, false),
            (SazMode::Extended, "HTTP/2.0", 4, Some(true), true, false),
            (SazMode::Extended, "HTTP/1.1", 4, Some(false), false, false),
            (
                SazMode::Extended,
                "HTTP/2.0",
                import::MAX_XML_ATTRIBUTE_BYTES / 2,
                None,
                false,
                false,
            ),
            (
                SazMode::Extended,
                "HTTP/2.0",
                import::MAX_XML_ATTRIBUTE_BYTES / 2,
                Some(true),
                false,
                true,
            ),
        ] {
            let mut source = capture(true, true);
            let mut evidence = vec![
                transmog_capture::message_admission_record_kind(Some(3), !split_admission).unwrap(),
                CaptureRecordKind::ResponseHead {
                    boundary: ExchangeBoundary::UpstreamResponse,
                    status: 202,
                    headers: vec![
                        CapturedHeader {
                            name: b"Set-Cookie".to_vec(),
                            value: None,
                            original_value_bytes: Some(11),
                        },
                        CapturedHeader {
                            name: b"X-Opaque".to_vec(),
                            value: Some(vec![0xff; value_bytes]),
                            original_value_bytes: None,
                        },
                    ],
                },
            ];
            if split_admission {
                evidence.push(transmog_capture::message_admission_record_kind(None, true).unwrap());
            }
            evidence.push(CaptureRecordKind::Performance(PerformanceEvidence {
                protocols: vec![ProtocolObservation {
                    boundary: "upstream-response".into(),
                    version: version.into(),
                    reason: None,
                }],
                ..Default::default()
            }));
            source
                .records
                .extend((6..).zip(evidence).map(|(sequence, kind)| CaptureRecord {
                    sequence,
                    exchange_id: 42,
                    kind,
                }));
            let (write, read) = if local {
                (
                    SazLimits::format_maximum(),
                    SazImportLimits::format_maximum(),
                )
            } else {
                (SazLimits::default(), SazImportLimits::default())
            };
            let (bytes, _) = export_with_limits(mode, &source, write);
            let mut archive = SazArchive::open(Cursor::new(bytes), read).unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let metadata = &index.sessions[0].metadata;
            assert_eq!(metadata.client_request_body_length(), Some(3));
            let head = metadata.upstream_response_head();
            assert_eq!(head.as_ref().map(|(_, ended)| *ended), expected_end);
            if let Some((head, _)) = head {
                assert_eq!(head.status, 202);
                let mut headers = head.headers.iter();
                let cookie = headers.next().unwrap();
                assert!(cookie.is_redacted());
                assert_eq!(cookie.original_value_bytes(), Some(11));
                assert_eq!(headers.next().unwrap().value(), &vec![0xff; value_bytes]);
            }
        }
    }

    fn member(archive: &mut zip::ZipArchive<Cursor<Vec<u8>>>, name: &str) -> Vec<u8> {
        let mut file = archive.by_name(name).unwrap();
        let mut value = Vec::new();
        file.read_to_end(&mut value).unwrap();
        value
    }

    #[test]
    fn recorded_process_identity_survives_both_saz_profiles() {
        use transmog_core::ClientIdentity;
        let long_process = ClientIdentity::LocalProcess {
            pid: 42,
            name: Some("n".repeat(16 * 1024)),
        };
        for identity in [
            long_process.clone(),
            ClientIdentity::LocalProcess {
                pid: 42,
                name: Some("browser & helper.exe".into()),
            },
            ClientIdentity::LocalProcess {
                pid: 42,
                name: None,
            },
            ClientIdentity::LocalUnknown,
            ClientIdentity::Remote,
        ] {
            for mode in [SazMode::Strict, SazMode::Extended] {
                let mut source = capture(true, true);
                source.records.insert(
                    0,
                    CaptureRecord {
                        sequence: 0,
                        exchange_id: 42,
                        kind: CaptureRecordKind::ExchangeStarted {
                            client_addr: "127.0.0.1:1234".into(),
                            client_identity: identity.clone(),
                            listener_addr: "127.0.0.1:8888".into(),
                            authority: "example.test".into(),
                            started_unix_nanos: 1_800_000_000_000_000_000,
                        },
                    },
                );
                let (write, read) = if identity == long_process {
                    (
                        SazLimits::format_maximum(),
                        SazImportLimits::format_maximum(),
                    )
                } else {
                    (SazLimits::default(), SazImportLimits::default())
                };
                let (bytes, _) = export_with_limits(mode, &source, write);
                let mut archive = SazArchive::open(Cursor::new(bytes), read).unwrap();
                let index = archive.index(|_, _| {}, || false).unwrap();
                let session = &index.sessions[0];
                let expected = if let ClientIdentity::LocalProcess { pid, name } = &identity {
                    assert_eq!(
                        session.metadata.flags["x-processinfo"],
                        format!("{}:{pid}", name.as_deref().unwrap_or_default())
                    );
                    Some(identity.clone())
                } else {
                    assert!(!session.metadata.flags.contains_key("x-processinfo"));
                    None
                };
                assert_eq!(session.metadata.client_identity_with_limits(read), expected);
                if identity == long_process {
                    assert!(session.metadata.client_identity().is_none());
                }
                if mode == SazMode::Extended {
                    assert_eq!(
                        session.evidence.as_ref().unwrap().client_identity.as_ref(),
                        Some(&identity)
                    );
                }
            }
        }
    }

    #[test]
    fn cache_control_precedes_expires_without_changing_values_or_extended_headers() {
        let mut source = capture(true, true);
        if let CaptureRecordKind::ResponseHead { headers, .. } = &mut source.records[2].kind {
            headers.extend([
                connections::header("Expires", "Thu, 01 Jan 1970 00:00:00 GMT"),
                connections::header("Cache-Control", "private, must-revalidate, max-age=0"),
                connections::header(
                    "Set-Cookie",
                    "fixture=value; Expires=Sun, 11 Oct 2026 00:00:00 GMT",
                ),
                connections::header("Cache-Control", "no-transform"),
            ]);
        }
        for mode in [SazMode::Strict, SazMode::Extended] {
            let (bytes, _) = export(mode, &source);
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
            let raw = String::from_utf8(member(&mut archive, "raw/1_s.txt")).unwrap();
            assert!(
                raw.find("Cache-Control: private").unwrap() < raw.find("Expires: Thu").unwrap()
            );
            assert!(
                raw.find("Cache-Control: no-transform").unwrap()
                    < raw.find("Expires: Thu").unwrap()
            );
            assert!(raw.contains("Set-Cookie: fixture=value; Expires=Sun"));
            if mode == SazMode::Extended {
                let evidence: SessionEvidence =
                    serde_json::from_slice(&member(&mut archive, "transmog/session-1.json"))
                        .unwrap();
                let fields = evidence.response_headers.unwrap();
                assert_eq!(fields[1].name, b"Expires");
                assert_eq!(fields[2].name, b"Cache-Control");
            }
        }
    }

    #[test]
    fn generated_connections_use_http_tunnel_flags_and_no_fiddler_attribution() {
        for mode in [SazMode::Strict, SazMode::Extended] {
            let mut source = capture(true, true);
            source.records.push(CaptureRecord {
                sequence: 6,
                exchange_id: 42,
                kind: CaptureRecordKind::Performance(connections::tests::evidence()),
            });
            let (bytes, report) = export(mode, &source);
            assert_eq!(report.sessions, 2);
            assert_eq!(report.connection_sessions, 1);
            let mut archive =
                SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let summary = &index.sessions[1];
            assert_eq!(
                summary.request.as_ref().unwrap().start_line,
                "CONNECT example.test:443 HTTP/1.1"
            );
            assert_eq!(
                summary.response.as_ref().unwrap().start_line,
                "HTTP/1.1 200 Connection Established"
            );
            assert_eq!(summary.metadata.bit_flags, 0x2400);
            assert_eq!(
                summary.metadata.flags["x-transmog-connection-context"],
                "true"
            );
            assert!(!summary.request.as_ref().unwrap().body.dropped);
            assert!(!summary.response.as_ref().unwrap().body.dropped);
            assert!(
                summary
                    .response
                    .as_ref()
                    .unwrap()
                    .headers
                    .values("Content-Type")
                    .next()
                    .is_none()
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // Verify wire ordering, metadata, manifest association and headers together.
    fn connection_attempts_are_separate_chronological_rows_with_recorded_outcomes() {
        use transmog_core::performance::{
            ConnectionTiming, Milestone, TimingPoint, TransportOutcome,
        };
        for mode in [SazMode::Strict, SazMode::Extended] {
            let mut source = capture(true, true);
            let mut performance = connections::tests::evidence();
            performance.points.push(TimingPoint {
                milestone: Milestone::RequestHeaders,
                unix_millis: 1_800_000_000_000,
                offset_micros: 0,
            });
            let mut first = performance.transports[1].clone();
            first.setup_timings = vec![ConnectionTiming {
                phase: "tcp".into(),
                began_offset_micros: -3000,
                ended_offset_micros: -2000,
                request_wait_micros: 0,
            }];
            first.sampled_offset_micros = 500;
            first.bytes_read = Some(11);
            first.bytes_written = Some(22);
            let mut failed = first.clone();
            failed.connection_id = "failed-origin".into();
            failed.outcome = TransportOutcome::DnsFailed;
            failed.setup_timings[0].began_offset_micros = -1000;
            failed.setup_timings[0].ended_offset_micros = -500;
            performance.transports[1] = first;
            performance.transports.push(failed);
            source.records.push(CaptureRecord {
                sequence: 6,
                exchange_id: 42,
                kind: CaptureRecordKind::Performance(performance),
            });
            let (bytes, report) = export(mode, &source);
            assert_eq!((report.sessions, report.connection_sessions), (3, 2));
            let mut archive =
                SazArchive::open(Cursor::new(bytes.clone()), SazImportLimits::default()).unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let first = &index.sessions[0];
            let failed = &index.sessions[1];
            let request = &index.sessions[2];
            assert!(
                first
                    .request
                    .as_ref()
                    .unwrap()
                    .start_line
                    .starts_with("CONNECT ")
            );
            assert!(
                request
                    .request
                    .as_ref()
                    .unwrap()
                    .start_line
                    .starts_with("POST ")
            );
            assert_eq!(
                first.response.as_ref().unwrap().start_line,
                "HTTP/1.1 200 Connection Established"
            );
            assert_eq!(
                failed.response.as_ref().unwrap().start_line,
                "HTTP/1.1 502 Transmog - DNS Lookup Failed"
            );
            assert_eq!(failed.metadata.bit_flags, 0x400);
            for entry in [first, failed] {
                let response = entry.response.as_ref().unwrap();
                assert!(response.headers.values("Content-Type").next().is_none());
                assert!(response.headers.values("EndTime").next().is_none());
                assert_eq!(
                    response.headers.values("ClientToServerBytes").next(),
                    Some(b"22".as_slice())
                );
                assert_eq!(
                    response.headers.values("ServerToClientBytes").next(),
                    Some(b"11".as_slice())
                );
                assert_eq!(
                    response.headers.values("Transmog-Time-Zone").next(),
                    Some(b"UTC".as_slice())
                );
            }
            assert!(
                first.metadata.timers["ClientBeginRequest"]
                    < failed.metadata.timers["ClientBeginRequest"]
            );
            assert!(
                failed.metadata.timers["ClientBeginRequest"]
                    < request.metadata.timers["ClientBeginRequest"]
            );
            assert!(
                failed
                    .response
                    .as_ref()
                    .unwrap()
                    .headers
                    .values("Timestamp")
                    .next()
                    .is_some()
            );
            let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
            for id in 1..=2 {
                let raw = String::from_utf8(member(&mut zip, &format!("raw/{id}_s.txt"))).unwrap();
                assert_eq!(raw.matches("== Capturing proxy to origin ==").count(), 1);
            }
            if mode == SazMode::Extended {
                let manifest: serde_json::Value =
                    serde_json::from_slice(&member(&mut zip, "transmog/manifest.json")).unwrap();
                assert_eq!(manifest["sessions"][0]["saz_id"], 3);
                assert!(zip.by_name("transmog/session-3.json").is_ok());
            }
        }
    }

    fn failed_capture(saved: bool) -> RecoveredCapture {
        let mut source = capture(true, true);
        let mut records = Vec::new();
        for mut record in source.records {
            if let CaptureRecordKind::BodySegment { boundary, .. } = record.kind {
                let name = match boundary {
                    ExchangeBoundary::ClientRequest => "client-request",
                    ExchangeBoundary::ClientResponse => "client-response",
                    _ => unreachable!(),
                };
                if saved {
                    records.push(CaptureRecord {
                        exchange_id: 42,
                        sequence: 0,
                        kind: CaptureRecordKind::Unknown {
                            kind: "body-representation".into(),
                            payload: serde_json::json!({
                                "boundary":name,"complete":true,"observedBytes":3,
                                "retainedBytes":3,"mediaType":"text/plain","charset":null,
                                "contentCodings":[]
                            }),
                        },
                    });
                }
                records.push(record);
                if !saved {
                    records.push(CaptureRecord {
                        exchange_id: 42,
                        sequence: 0,
                        kind: CaptureRecordKind::Unknown {
                            kind: "body-completed".into(),
                            payload: serde_json::json!({"boundary":name}),
                        },
                    });
                }
                continue;
            }
            if matches!(record.kind, CaptureRecordKind::Completed) {
                record.kind = CaptureRecordKind::Failed {
                    category: "Body".into(),
                    message: "downstream response-body consumer closed".into(),
                };
            }
            records.push(record);
        }
        for (index, record) in records.iter_mut().enumerate() {
            record.sequence = index as u64 + 1;
        }
        source.records = records;
        source
    }

    #[test]
    fn legacy_failure_categories_and_long_explanations_export_without_field_caps() {
        use transmog_core::intercept::{ExchangeFailureKind, HookAbort};
        let category = format!(
            "{:?}",
            ExchangeFailureKind::HookAborted(HookAbort::Policy("policy explanation ".repeat(100)))
        );
        let message = "拒否された <policy> explanation.\r\n\tNext line & details.\n".repeat(400);
        assert!(category.len() > 512 && message.len() > 8192);
        let mut source = capture(true, true);
        source.records.last_mut().unwrap().kind = CaptureRecordKind::Failed {
            category: category.clone(),
            message: message.clone(),
        };
        for mode in [SazMode::Strict, SazMode::Extended] {
            let (bytes, report) = export(mode, &source);
            assert_eq!(report.sessions, 1);
            let mut archive =
                SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            assert_eq!(
                index.sessions[0].metadata.flags["x-transmog-failure-category"],
                category
            );
            assert_eq!(
                index.sessions[0].metadata.flags["x-transmog-failure-message"],
                message
            );
            if let Some(evidence) = &index.sessions[0].evidence {
                let failure = evidence.failure.as_ref().unwrap();
                assert_eq!(failure.category, category);
                assert_eq!(failure.message, message);
            }
        }
    }

    #[test]
    fn failed_exchanges_keep_complete_bodies_in_both_saz_profiles() {
        for (evidence, saved) in [("saved", true), ("recorded", false)] {
            for (profile, mode) in [("strict", SazMode::Strict), ("extended", SazMode::Extended)] {
                let (bytes, report) = export(mode, &failed_capture(saved));
                assert_eq!(report.incomplete_bodies, 0, "{profile}/{evidence}");
                if let Some(directory) = std::env::var_os("TRANSMOG_SAZ_INTEROP_DIR") {
                    std::fs::write(
                        std::path::PathBuf::from(directory)
                            .join(format!("{profile}-failed-{evidence}-plain.saz")),
                        &bytes,
                    )
                    .unwrap();
                }
                let mut archive =
                    SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
                let index = archive.index(|_, _| {}, || false).unwrap();
                let session = &index.sessions[0];
                assert_eq!(session.metadata.flags["x-transmog-terminal"], "failed");
                for (message, expected) in [
                    (session.request.as_ref().unwrap(), b"req"),
                    (session.response.as_ref().unwrap(), b"res"),
                ] {
                    assert!(!message.body.dropped, "{profile}/{evidence}");
                    let mut retained = Vec::new();
                    archive
                        .copy_body(&message.body, &mut retained, || false)
                        .unwrap();
                    assert_eq!(retained, expected);
                }
            }
        }
    }

    #[test]
    #[ignore = "synthetic TMCap to SAZ export benchmark, run in release mode"]
    fn measure_large_body_export() {
        const SIZE: usize = 32 * 1024 * 1024;
        let mut source = capture(true, true);
        for record in &mut source.records {
            if let CaptureRecordKind::BodySegment {
                byte_count, bytes, ..
            } = &mut record.kind
            {
                *byte_count = SIZE;
                *bytes = Some(vec![42; SIZE]);
            }
        }
        let start = std::time::Instant::now();
        let (bytes, report) = export(SazMode::Strict, &source);
        eprintln!(
            "export_us={} archive_bytes={}",
            start.elapsed().as_micros(),
            bytes.len()
        );
        assert_eq!(report.incomplete_bodies, 0);
        let mut archive =
            SazArchive::open(Cursor::new(bytes), SazImportLimits::format_maximum()).unwrap();
        let index = archive.index(|_, _| {}, || false).unwrap();
        let row = &index.sessions[0];
        for message in [
            row.request.as_ref().unwrap(),
            row.response.as_ref().unwrap(),
        ] {
            assert_eq!(
                archive
                    .copy_body(&message.body, &mut std::io::sink(), || false)
                    .unwrap(),
                SIZE as u64
            );
        }
    }

    #[test]
    fn fragmented_entity_preserves_order_framing_and_aggregate_limit() {
        let mut source = capture(true, true);
        let mut expected = vec![42; 4096];
        let boundary = ExchangeBoundary::ClientRequest;
        let chunk = |bytes: Vec<u8>| CaptureRecordKind::BodySegment {
            boundary,
            byte_count: bytes.len(),
            bytes: Some(bytes),
            truncated: false,
        };
        let mut parts = vec![chunk(expected.clone()), chunk(Vec::new())];
        for value in (0..=255u8).cycle().take(10_000) {
            expected.push(value);
            parts.push(chunk(vec![value]));
        }
        parts.push(CaptureRecordKind::Trailers {
            boundary,
            headers: vec![connections::header("X-End", "complete")],
        });
        source.records.splice(
            1..2,
            parts.into_iter().map(|kind| CaptureRecord {
                exchange_id: 42,
                sequence: 0,
                kind,
            }),
        );
        for (i, record) in source.records.iter_mut().enumerate() {
            record.sequence = i as u64 + 1;
        }
        let mut limits = SazLimits {
            max_body_bytes_per_direction: expected.len(),
            ..SazLimits::default()
        };
        let sessions = collect_sessions(&source, limits, SazMode::Strict).unwrap();
        let body = &sessions[&42].request_body;
        assert!(matches!(body.parts[0], Cow::Borrowed(_)));
        assert_eq!(body.parts.len(), 3);
        for mode in [SazMode::Strict, SazMode::Extended] {
            let (bytes, report) = export_with_limits(mode, &source, limits);
            assert_eq!(report.incomplete_bodies, 0);
            let mut archive =
                SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let body = &index.sessions[0].request.as_ref().unwrap().body;
            let mut data = Vec::new();
            let (_, trailers) = archive
                .copy_body_with_trailers(body, &mut data, || false)
                .unwrap();
            assert_eq!(data, expected);
            assert!(
                trailers
                    .iter()
                    .any(|field| field.name_eq("X-End") && field.value() == b"complete")
            );
        }
        limits.max_body_bytes_per_direction -= 1;
        assert!(matches!(
            collect_sessions(&source, limits, SazMode::Strict),
            Err(SazError::BodyLimitExceeded)
        ));
    }

    #[test]
    fn conversion_keeps_only_contiguous_prefixes_across_missing_samples() {
        for boundary in [
            ExchangeBoundary::ClientRequest,
            ExchangeBoundary::ClientResponse,
        ] {
            let request = boundary == ExchangeBoundary::ClientRequest;
            for first in [None, Some(b"ab".to_vec())] {
                let mut source = capture(true, true);
                let index = if request { 1 } else { 3 };
                source.records[index].kind = CaptureRecordKind::BodySegment {
                    boundary,
                    byte_count: 3,
                    bytes: first.clone(),
                    truncated: true,
                };
                source.records.insert(
                    index + 1,
                    CaptureRecord {
                        exchange_id: 42,
                        sequence: 0,
                        kind: CaptureRecordKind::BodySegment {
                            boundary,
                            byte_count: 4,
                            bytes: Some(b"late".to_vec()),
                            truncated: false,
                        },
                    },
                );
                for (i, record) in source.records.iter_mut().enumerate() {
                    record.sequence = i as u64 + 1;
                }
                for mode in [SazMode::Strict, SazMode::Extended] {
                    let (bytes, report) = export(mode, &source);
                    assert_eq!(report.incomplete_bodies, 1);
                    let mut archive =
                        SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
                    let index = archive.index(|_, _| {}, || false).unwrap();
                    let row = &index.sessions[0];
                    let client = &row.request.as_ref().unwrap().body;
                    let server = &row.response.as_ref().unwrap().body;
                    let (body, other) = if request {
                        (client, server)
                    } else {
                        (server, client)
                    };
                    assert!(body.dropped);
                    assert!(!other.dropped);
                    assert_eq!(
                        body.wire_bytes,
                        first.as_ref().map_or(0, |bytes| bytes.len() as u64)
                    );
                    if let Some(expected) = &first {
                        let mut prefix = Vec::new();
                        archive
                            .copy_retained_prefix(body, &mut prefix, || false)
                            .unwrap();
                        assert_eq!(&prefix, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn admitted_size_detects_omitted_request_bytes_in_both_profiles() {
        let mut source = capture(true, true);
        source.records.insert(
            0,
            CaptureRecord {
                exchange_id: 42,
                sequence: 0,
                kind: transmog_capture::message_admission_record_kind(Some(8), false).unwrap(),
            },
        );
        for mode in [SazMode::Strict, SazMode::Extended] {
            let (bytes, report) = export(mode, &source);
            assert_eq!(report.incomplete_bodies, 1);
            let mut archive =
                SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let row = &index.sessions[0];
            assert!(row.request.as_ref().unwrap().body.dropped);
            assert!(!row.response.as_ref().unwrap().body.dropped);
        }
    }

    #[test]
    fn conversion_stops_both_prefixes_at_observer_loss() {
        for mode in [SazMode::Strict, SazMode::Extended] {
            let mut source = capture(true, true);
            for record in &mut source.records[2..] {
                record.sequence += 1;
            }
            source
                .records
                .insert(2, transmog_capture::loss_record(42, 3, 1, "gap"));
            let (bytes, report) = export(mode, &source);
            assert_eq!(report.incomplete_bodies, 1);
            let mut archive =
                SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let row = &index.sessions[0];
            let mut prefix = Vec::new();
            archive
                .copy_retained_prefix(&row.request.as_ref().unwrap().body, &mut prefix, || false)
                .unwrap();
            assert_eq!(prefix, b"req");
            let response = &row.response.as_ref().unwrap().body;
            assert!(response.dropped);
            assert_eq!(response.wire_bytes, 0);
        }
    }

    #[test]
    fn completion_evidence_does_not_hide_incomplete_bodies() {
        for case in [
            "wrong-length",
            "unfinished",
            "truncated",
            "loss",
            "omitted",
            "no-marker",
            "late-data",
        ] {
            let mut source = failed_capture(!matches!(case, "no-marker" | "late-data"));
            if case == "no-marker" {
                source.records.retain(|record| {
                    !matches!(&record.kind,
                        CaptureRecordKind::Unknown { kind, payload }
                            if kind == "body-completed" && payload["boundary"] == "client-response"
                    )
                });
            }
            for record in &mut source.records {
                match &mut record.kind {
                    CaptureRecordKind::Unknown { kind, payload }
                        if kind == "body-representation"
                            && payload["boundary"] == "client-response" =>
                    {
                        if case == "wrong-length" {
                            payload["retainedBytes"] = serde_json::json!(4);
                        } else if case == "unfinished" {
                            payload["complete"] = serde_json::json!(false);
                        }
                    }
                    CaptureRecordKind::BodySegment {
                        boundary: ExchangeBoundary::ClientResponse,
                        bytes,
                        truncated,
                        ..
                    } => {
                        if case == "truncated" {
                            *truncated = true;
                        }
                        if case == "omitted" {
                            *bytes = None;
                        }
                    }
                    _ => {}
                }
            }
            if case == "loss" {
                source.records.push(CaptureRecord {
                    exchange_id: 42,
                    sequence: 9,
                    kind: CaptureRecordKind::Loss {
                        first_missing_sequence: 3,
                        count: 1,
                        reason: "observer delivery gap".into(),
                    },
                });
            } else if case == "late-data" {
                source.records.insert(
                    source.records.len() - 1,
                    CaptureRecord {
                        exchange_id: 42,
                        sequence: 9,
                        kind: CaptureRecordKind::BodySegment {
                            boundary: ExchangeBoundary::ClientResponse,
                            byte_count: 4,
                            bytes: Some(b"late".to_vec()),
                            truncated: false,
                        },
                    },
                );
            }
            for (profile, mode) in [("strict", SazMode::Strict), ("extended", SazMode::Extended)] {
                let (bytes, report) = export(mode, &source);
                assert_eq!(report.incomplete_bodies, 1, "{profile}/{case}");
                if case == "unfinished"
                    && let Some(directory) = std::env::var_os("TRANSMOG_SAZ_INTEROP_DIR")
                {
                    std::fs::write(
                        std::path::PathBuf::from(directory)
                            .join(format!("{profile}-failed-unfinished-plain.saz")),
                        &bytes,
                    )
                    .unwrap();
                }
                let mut archive =
                    SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
                let index = archive.index(|_, _| {}, || false).unwrap();
                assert!(
                    index.sessions[0].response.as_ref().unwrap().body.dropped,
                    "{profile}/{case}"
                );
                assert_eq!(
                    index.sessions[0].request.as_ref().unwrap().body.dropped,
                    case == "loss",
                    "{profile}/{case}"
                );
            }
        }
    }

    #[test]
    fn classic_metadata_required_dates_preserve_unavailable_and_original_times() {
        use transmog_core::performance::{Milestone, PerformanceEvidence, TimingPoint};

        for case in ["missing", "partial", "imported"] {
            let mut source = capture(true, true);
            if case != "missing" {
                source.records.push(CaptureRecord {
                    sequence: 6,
                    exchange_id: 42,
                    kind: CaptureRecordKind::Performance(PerformanceEvidence {
                        points: vec![
                            TimingPoint {
                                milestone: Milestone::RequestHeaders,
                                unix_millis: 1_800_000_000_000,
                                offset_micros: 0,
                            },
                            TimingPoint {
                                milestone: Milestone::ExchangeDone,
                                unix_millis: 1_800_000_000_015,
                                offset_micros: 15_000,
                            },
                        ],
                        ..PerformanceEvidence::default()
                    }),
                });
            }
            let original = serde_json::json!({
                "ClientConnected": "2026-10-08T23:23:35.3381234-07:00",
                "ClientBeginRequest": "2026-10-08T23:23:35.339-07:00",
                "ServerGotRequest": "2026-10-08T23:23:35.340-07:00",
                "ClientDoneRequest": "0001-01-01T00:00:00",
                "DNSTime": "12",
                "CustomTimer": "original & unavailable"
            });
            if case == "imported" {
                source.records.push(CaptureRecord {
                    sequence: 7,
                    exchange_id: 42,
                    kind: CaptureRecordKind::Unknown {
                        kind: "entry-provenance".into(),
                        payload: serde_json::json!({"source": {"timings": original}}),
                    },
                });
            }
            for (profile, mode) in [("strict", SazMode::Strict), ("extended", SazMode::Extended)] {
                let (bytes, _) = export(mode, &source);
                if let Some(directory) = std::env::var_os("TRANSMOG_SAZ_INTEROP_DIR") {
                    std::fs::write(
                        std::path::PathBuf::from(directory)
                            .join(format!("{profile}-{case}-plain.saz")),
                        &bytes,
                    )
                    .unwrap();
                }
                let mut archive =
                    SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
                let index = archive.index(|_, _| {}, || false).unwrap();
                let timers = &index.sessions[0].metadata.timers;
                for name in [
                    "ClientConnected",
                    "ClientDoneRequest",
                    "ServerGotRequest",
                    "ServerDoneResponse",
                    "ClientBeginResponse",
                    "ClientDoneResponse",
                ] {
                    let expected = if case == "imported" && original.get(name).is_some() {
                        original[name].as_str().unwrap()
                    } else if case != "missing" && name == "ClientDoneResponse" {
                        "2027-01-15T08:00:00.015Z"
                    } else {
                        "0001-01-01T00:00:00"
                    };
                    assert_eq!(timers[name], expected, "{profile}/{case}/{name}");
                }
                assert!(!timers.contains_key("ServerBeginResponse"));
                assert!(!timers.contains_key("TCPConnectTime"));
                if case == "imported" {
                    for (name, value) in original.as_object().unwrap() {
                        assert_eq!(&timers[name], value.as_str().unwrap());
                    }
                    if mode == SazMode::Extended {
                        assert_eq!(
                            index.sessions[0]
                                .evidence
                                .as_ref()
                                .unwrap()
                                .provenance
                                .as_ref()
                                .unwrap()["source"]["timings"],
                            original
                        );
                    }
                } else if case == "partial" {
                    assert_eq!(timers["ClientBeginRequest"], "2027-01-15T08:00:00.000Z");
                    assert_eq!(timers["GotRequestHeaders"], timers["ClientBeginRequest"]);
                } else {
                    assert_eq!(timers.len(), 6);
                }
            }
        }
    }

    #[test]
    fn original_optional_trace_context_survives_both_saz_profiles() {
        for mode in [SazMode::Strict, SazMode::Extended] {
            let mut source = capture(true, true);
            let context = serde_json::json!({"networkContext":{"platform":"fixture","output":"original adapter context"}});
            source.records.insert(
                0,
                CaptureRecord {
                    sequence: 0,
                    exchange_id: 0,
                    kind: CaptureRecordKind::Unknown {
                        kind: "trace-metadata".into(),
                        payload: context.clone(),
                    },
                },
            );
            let (bytes, _) = export(mode, &source);
            let mut archive =
                crate::SazArchive::open(Cursor::new(bytes), crate::SazImportLimits::default())
                    .unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            assert_eq!(index.trace_metadata, Some(context));
        }
    }

    #[test]
    fn extended_evidence_timers_protocol_reason_and_trailers_round_trip() {
        use transmog_core::performance::{
            Milestone, PerformanceEvidence, ProtocolObservation, TimingPoint,
        };
        let mut source = capture(true, true);
        let performance = PerformanceEvidence {
            points: vec![
                TimingPoint {
                    milestone: Milestone::RequestHeaders,
                    unix_millis: 1_800_000_000_000,
                    offset_micros: 0,
                },
                TimingPoint {
                    milestone: Milestone::ExchangeDone,
                    unix_millis: 1_800_000_000_015,
                    offset_micros: 15500,
                },
            ],
            protocols: vec![
                ProtocolObservation {
                    boundary: "client-request".into(),
                    version: "HTTP/2".into(),
                    reason: None,
                },
                ProtocolObservation {
                    boundary: "client-response".into(),
                    version: "HTTP/1.0".into(),
                    reason: Some("Custom & reason".into()),
                },
            ],
            ..PerformanceEvidence::default()
        };
        let trailer = CapturedHeader {
            name: b"X-Checksum".to_vec(),
            value: Some(b"original".to_vec()),
            original_value_bytes: Some(8),
        };
        source.records.extend([
            CaptureRecord {
                exchange_id: 42,
                sequence: 6,
                kind: CaptureRecordKind::Performance(performance.clone()),
            },
            CaptureRecord {
                exchange_id: 42,
                sequence: 7,
                kind: CaptureRecordKind::Trailers {
                    boundary: ExchangeBoundary::ClientResponse,
                    headers: vec![trailer.clone()],
                },
            },
        ]);
        for mode in [SazMode::Strict, SazMode::Extended] {
            let (bytes, _) = export(mode, &source);
            let mut archive =
                SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let session = &index.sessions[0];
            assert_eq!(
                session.metadata.flags["x-transmog-original-request-protocol"],
                "HTTP/2"
            );
            assert_eq!(
                session.metadata.timers["ClientDoneResponse"]
                    .rsplit('.')
                    .next(),
                Some("015Z")
            );
            assert_eq!(
                session.response.as_ref().unwrap().start_line,
                "HTTP/1.0 200 Custom & reason"
            );
            let mut body = Vec::new();
            let (length, trailers) = archive
                .copy_body_with_trailers(
                    &session.response.as_ref().unwrap().body,
                    &mut body,
                    || false,
                )
                .unwrap();
            assert_eq!((length, body), (3, b"res".to_vec()));
            assert_eq!(
                trailers.values("X-Checksum").next(),
                Some(b"original".as_slice())
            );
            if mode == SazMode::Extended {
                let evidence = session.evidence.as_ref().unwrap();
                assert_eq!(evidence.performance, performance);
                assert_eq!(evidence.response_trailers, vec![trailer.clone()]);
                assert!(
                    evidence
                        .request_headers
                        .as_ref()
                        .unwrap()
                        .iter()
                        .any(|field| field.name == b"authorization" && field.value.is_none())
                );
            }
        }
    }

    #[test]
    fn strict_archive_has_conventional_triplet_and_wire_bytes() {
        let source = capture(true, true);
        let (bytes, report) = export(SazMode::Strict, &source);
        let (second, _) = export(SazMode::Strict, &source);
        assert_eq!(bytes, second, "strict SAZ output must be deterministic");
        assert_eq!(report.sessions, 1);
        assert_eq!(report.entries, 6);
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert_eq!(archive.len(), 6);
        let index = String::from_utf8(member(&mut archive, "_index.htm")).unwrap();
        for part in [
            "raw/1_c.txt",
            "raw/1_s.txt",
            "raw/1_m.xml",
            "https://example.test/upload",
        ] {
            assert!(index.contains(part));
        }
        let mut escaped = String::new();
        index_text(&mut escaped, "<b>&\"'");
        assert_eq!(escaped, "&lt;b&gt;&amp;&quot;&#39;");
        assert_eq!(
            member(&mut archive, "[Content_Types].xml"),
            CONTENT_TYPES.as_bytes()
        );
        let request = member(&mut archive, "raw/1_c.txt");
        assert_eq!(
            request,
            b"POST https://example.test/upload HTTP/1.1\r\nhost: example.test\r\n\r\nreq"
        );
        let response = member(&mut archive, "raw/1_s.txt");
        assert_eq!(
            response,
            b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\n\r\nres"
        );
        let metadata = String::from_utf8(member(&mut archive, "raw/1_m.xml")).unwrap();
        assert!(!metadata.contains("log-drop-request-body"));
        assert!(!metadata.contains("log-drop-response-body"));
        assert!(archive.by_name("transmog/manifest.json").is_err());
    }

    #[test]
    fn opaque_connect_exports_limited_context_and_dns_failure_without_inventing_tls() {
        use transmog_core::performance::{
            PerformanceEvidence, TransportObservation, TransportOutcome,
        };
        for mode in [SazMode::Strict, SazMode::Extended] {
            for failed in [false, true] {
                let mut source = capture(!failed, true);
                source
                    .records
                    .retain(|record| !matches!(record.kind, CaptureRecordKind::BodySegment { .. }));
                for record in &mut source.records {
                    if let CaptureRecordKind::RequestHead { method, target, .. } = &mut record.kind
                    {
                        *method = "CONNECT".into();
                        *target = "https://example.test:443/".into();
                    }
                }
                source.records.push(CaptureRecord {
                    sequence: 10,
                    exchange_id: 42,
                    kind: CaptureRecordKind::Performance(PerformanceEvidence {
                        transports: vec![TransportObservation {
                            leg: "upstream".into(),
                            connection_id: "opaque".into(),
                            tunnel_destination: Some("example.test:443".into()),
                            peer: (!failed).then(|| "192.0.2.1:443".into()),
                            outcome: if failed {
                                TransportOutcome::DnsFailed
                            } else {
                                TransportOutcome::Connected
                            },
                            bytes_read: Some(123),
                            bytes_written: Some(456),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                });
                if failed {
                    source.records.push(CaptureRecord {
                        sequence: 11,
                        exchange_id: 42,
                        kind: CaptureRecordKind::Failed {
                            category: "Upstream".into(),
                            message: "Recorded name lookup failed".into(),
                        },
                    });
                }
                let (bytes, report) = export(mode, &source);
                assert_eq!(report.sessions, 1);
                assert_eq!(report.connection_sessions, 0);
                let mut zip = zip::ZipArchive::new(Cursor::new(bytes.clone())).unwrap();
                let response_wire = member(&mut zip, "raw/1_s.txt");
                drop(zip);
                let mut archive =
                    SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
                let index = archive.index(|_, _| {}, || false).unwrap();
                let session = &index.sessions[0];
                assert_eq!(
                    session.request.as_ref().unwrap().start_line,
                    "CONNECT example.test:443 HTTP/1.1"
                );
                let response = session.response.as_ref().unwrap();
                assert!(!String::from_utf8_lossy(&response.raw_head).contains("Fiddler"));
                assert!(!String::from_utf8_lossy(&response.raw_head).contains("TLSv"));
                if failed {
                    assert_eq!(
                        response.start_line,
                        "HTTP/1.1 502 Transmog - DNS Lookup Failed"
                    );
                    assert_eq!(session.metadata.bit_flags & 0x1100, 0);
                    assert_eq!(
                        session.metadata.flags["x-transmog-failure-message"],
                        "Recorded name lookup failed"
                    );
                    assert!(
                        String::from_utf8_lossy(&response_wire)
                            .contains("Recorded name lookup failed")
                    );
                } else {
                    assert_eq!(response.start_line, "HTTP/1.1 200 Connection Established");
                    assert_eq!(session.metadata.bit_flags & 0x1001, 0x1000);
                    assert_eq!(session.metadata.tunnel_info["BytesIngress"], "123");
                    assert_eq!(session.metadata.tunnel_info["BytesEgress"], "456");
                    assert!(
                        response
                            .headers
                            .values("Transmog-Tunnel")
                            .next()
                            .unwrap()
                            .starts_with(b"Opaque CONNECT")
                    );
                }
            }
        }
    }

    #[test]
    fn all_profiles_include_explicit_raw_directory_even_without_sessions() {
        for mode in [SazMode::Strict, SazMode::Extended] {
            for include_response in [false, true] {
                let (bytes, report) = export(mode, &capture(include_response, true));
                let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
                let raw = archive
                    .by_name("raw/")
                    .expect("Fiddler requires a raw/ entry");
                assert!(raw.is_dir());
                assert_eq!(raw.size(), 0);
                drop(raw);
                assert_eq!(report.entries, archive.len());
                assert_eq!(
                    report.entries,
                    3 + 3 * report.sessions
                        + usize::from(mode == SazMode::Extended) * (1 + report.sessions)
                );
            }
        }
    }

    #[test]
    fn incomplete_bodies_are_disclosed_and_missing_heads_use_placeholders() {
        let (bytes, report) = export(SazMode::Extended, &capture(true, false));
        assert_eq!(report.incomplete_bodies, 1);
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let metadata = String::from_utf8(member(&mut archive, "raw/1_m.xml")).unwrap();
        assert!(metadata.contains("log-drop-request-body"));
        let manifest: serde_json::Value =
            serde_json::from_slice(&member(&mut archive, "transmog/manifest.json")).unwrap();
        assert_eq!(manifest["sessions"][0]["native_exchange_id"], "42");

        let (bytes, report) = export(SazMode::Strict, &capture(false, true));
        assert_eq!(report.sessions, 1);
        assert_eq!(report.placeholder_sessions, 1);
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let response = String::from_utf8(member(&mut archive, "raw/1_s.txt")).unwrap();
        assert!(response.starts_with("HTTP/1.1 599 Transmog response not captured\r\n"));
        assert!(response.contains("This is not a server response."));
        let metadata = String::from_utf8(member(&mut archive, "raw/1_m.xml")).unwrap();
        assert!(metadata.contains("ui-comments"));
        assert!(metadata.contains("x-transmog-missing-response-head"));
    }

    #[test]
    fn missing_heads_preserve_neighboring_messages_and_retained_body_bytes() {
        for mode in [SazMode::Strict, SazMode::Extended] {
            for boundary in [
                ExchangeBoundary::ClientRequest,
                ExchangeBoundary::ClientResponse,
            ] {
                let mut capture = capture(true, true);
                capture.records.retain(|record| !matches!(&record.kind,
                    CaptureRecordKind::RequestHead { boundary: head, .. } | CaptureRecordKind::ResponseHead { boundary: head, .. } if *head == boundary));
                let (bytes, report) = export(mode, &capture);
                assert_eq!(report.sessions, 1);
                assert_eq!(report.placeholder_sessions, 1);
                let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
                let request = member(&mut archive, "raw/1_c.txt");
                let response = member(&mut archive, "raw/1_s.txt");
                assert!(request.ends_with(b"req"));
                assert!(response.ends_with(b"res"));
                let missing = if boundary == ExchangeBoundary::ClientRequest {
                    &request
                } else {
                    &response
                };
                let present = if boundary == ExchangeBoundary::ClientRequest {
                    &response
                } else {
                    &request
                };
                assert!(String::from_utf8_lossy(missing).contains("X-Transmog-Placeholder"));
                assert!(!String::from_utf8_lossy(present).contains("X-Transmog-Placeholder"));
                if mode == SazMode::Extended {
                    let evidence: SessionEvidence =
                        serde_json::from_slice(&member(&mut archive, "transmog/session-1.json"))
                            .unwrap();
                    if boundary == ExchangeBoundary::ClientRequest {
                        assert!(evidence.request_headers.is_none());
                    } else {
                        assert!(evidence.response_headers.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn body_and_entry_limits_fail_before_unbounded_growth() {
        let limits = SazLimits {
            max_sessions: 1,
            max_body_bytes_per_direction: 2,
            max_entries: 5,
        };
        let mut exporter =
            SazExporter::new(Cursor::new(Vec::new()), SazMode::Strict, limits).unwrap();
        assert!(matches!(
            exporter.export(&capture(true, true)),
            Err(SazError::BodyLimitExceeded)
        ));
    }

    #[test]
    fn entry_limits_count_the_raw_directory_and_extended_manifest() {
        let limits = SazLimits {
            max_entries: 5,
            ..SazLimits::default()
        };
        let mut strict =
            SazExporter::new(Cursor::new(Vec::new()), SazMode::Strict, limits).unwrap();
        strict.export(&capture(true, true)).unwrap();
        assert_eq!(strict.report().unwrap().entries, 5);

        let mut extended =
            SazExporter::new(Cursor::new(Vec::new()), SazMode::Extended, limits).unwrap();
        assert!(matches!(
            extended.export(&capture(true, true)),
            Err(SazError::EntryLimitExceeded)
        ));

        assert!(matches!(
            SazExporter::new(
                Cursor::new(Vec::new()),
                SazMode::Strict,
                SazLimits {
                    max_entries: 4,
                    ..limits
                }
            ),
            Err(SazError::InvalidLimits)
        ));
    }

    #[test]
    fn unsafe_raw_http_fields_fail_closed() {
        let mut capture = capture(true, true);
        let CaptureRecordKind::RequestHead { method, .. } = &mut capture.records[0].kind else {
            panic!("expected request head");
        };
        *method = "GET\r\ninjected: true".to_owned();
        let mut exporter = SazExporter::new(
            Cursor::new(Vec::new()),
            SazMode::Strict,
            SazLimits::default(),
        )
        .unwrap();
        assert!(matches!(
            exporter.export(&capture),
            Err(SazError::UnsafeWireField)
        ));
    }
}
