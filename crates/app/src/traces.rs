use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use transmog_capture::{
    BREAKPOINT_LOCAL_RESPONSE_KIND, BREAKPOINT_PREVIEW_EFFECTS_KIND,
    BREAKPOINT_PREVIEW_EVIDENCE_KIND, BreakpointPreviewEffects, BreakpointRequestBodyEvidence,
    CaptureLimits, CaptureReader, CaptureRecordKind, CapturedHeader, MESSAGE_ADMISSION_KIND,
};
use transmog_core::{
    ClientIdentity, ConnectionId, HeaderBlock, HeaderField, HttpLegVersion, RequestHead,
    ResponseHead, SessionId, SessionMetadata, StreamId, Target,
    intercept::{
        CompletedExchange, ExchangeFailure, ExchangeFailureKind, ExchangeId, ExchangeMetadata,
        ExchangeStage,
    },
    observe::{ExchangeBoundary, ObservedBreakpointLocalResponse},
};
use transmog_saz::{SazArchive, SazImportLimits};
use transmog_session::{
    ApplicationSessionService, BodySnapshot, ObservedRequestHead, ObservedResponseHead,
    SessionSnapshot, SessionTerminal,
};

use crate::{
    AppError, BodyStore, ErrorCategory,
    body_store::SavedBodySource,
    trace_body::{EmptySavedBody, NativeBodyPiece, NativeBodySource, SazBodySource, SourceReader},
};

#[path = "trace_json.rs"]
pub(crate) mod json;

#[path = "trace_netlog_access.rs"]
mod netlog_access;

#[path = "trace_archive_picker.rs"]
mod archive_picker;

#[path = "trace_saz_transport.rs"]
mod saz_transport;

#[cfg(test)]
#[path = "trace_native_review_tests.rs"]
mod native_review_tests;

const fn no_file_limit() -> u64 {
    u64::MAX
}

const MAX_SESSIONS: usize = 100_000;
const MAX_HEAD_BYTES: usize = 256 * 1024 * 1024;
/// The desktop can materialize the entire capture, including native evidence
/// embedded in a case. Prepared agent imports keep their own budgets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ImportLimits {
    #[default]
    Local,
    Restricted,
}

impl ImportLimits {
    const fn sessions(self) -> usize {
        match self {
            Self::Local => usize::MAX,
            Self::Restricted => MAX_SESSIONS,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Local => usize::MAX,
            Self::Restricted => MAX_HEAD_BYTES,
        }
    }
}

const MAX_SAZ_RAW_HEADERS_BYTES: usize = 2 * 1024 * 1024 + 6;
const MAX_SAVED_TIMERS: usize = 512;
const MAX_SAVED_EVIDENCE_NAME_BYTES: usize = 255;
const MAX_SAVED_EVIDENCE_VALUE_BYTES: usize = 8192;
const MAX_SAVED_DIAGNOSTICS: usize = 64;
// Conventional metrics are XML attributes on export. Leave room for escaping
// and the other fields in the bounded SAZ session metadata member.
const MAX_SAVED_SAZ_METRICS: usize = 256;
const MAX_SAVED_SAZ_METRIC_BYTES: usize = 256 * 1024;

/// Saved trace import, independent of live proxy capture and settings.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TraceImportRequest {
    /// Transient password for encrypted native or SAZ traffic.
    #[serde(default)]
    pub password: Option<transmog_capture::CapturePassword>,
    /// User-selected original source file.
    pub path: PathBuf,
    /// Caller-generated operation key used for cancellation and stale results.
    pub operation_id: String,
    /// Explicit source byte limit; omission means no file-size maximum.
    #[serde(default = "no_file_limit")]
    pub max_file_bytes: u64,
}

/// An opened source retained across password retries. No filename is reopened.
#[derive(Clone, Debug)]
pub struct PreparedTraceImport {
    request: TraceImportRequest,
    reader: SourceReader,
    options: ImportOptions,
}

#[derive(Clone, Debug, Default)]
struct ImportOptions {
    archive_member: Option<String>,
    archive_member_required: Arc<AtomicBool>,
    index_limit: Option<u64>,
    require_sealed_native: bool,
}
impl PreparedTraceImport {
    /// Selects a browser log by its full path inside a ZIP archive.
    #[must_use]
    pub fn with_archive_member(mut self, member: String) -> Self {
        self.options.archive_member = Some(member);
        self
    }

    /// Indicates that a prepared import attempt found multiple browser logs.
    #[must_use]
    pub fn archive_member_required(&self) -> bool {
        self.options.archive_member_required.load(Ordering::Acquire)
    }

    /// Bounds this import's combined source metadata and evidence index before publication.
    #[must_use]
    pub fn with_index_limit(mut self, bytes: u64) -> Self {
        self.options.index_limit = Some(bytes);
        self
    }

    /// Requires a complete native capture before publishing any recovered evidence.
    #[must_use]
    pub const fn require_sealed_native(mut self) -> Self {
        self.options.require_sealed_native = true;
        self
    }
    pub(crate) fn open(mut request: TraceImportRequest) -> Result<Self, AppError> {
        request.path = std::path::absolute(&request.path)
            .map_err(|_| invalid("Trace path could not be resolved"))?;
        let file = File::open(&request.path)
            .map_err(|_| invalid("The selected trace file is unreadable"))?;
        Self::from_file(request, file)
    }

    /// Prepares a capture from an already-open file. The request path identifies the
    /// source in trace metadata and is never reopened.
    ///
    /// # Errors
    /// Rejects unreadable, unsupported or oversized files.
    pub fn from_file(request: TraceImportRequest, file: File) -> Result<Self, AppError> {
        let metadata = file
            .metadata()
            .map_err(|_| invalid("The selected trace file is unreadable"))?;
        if !metadata.is_file() || metadata.len() > request.max_file_bytes {
            return Err(invalid(
                "Choose a supported capture file within the import size limit",
            ));
        }
        let reader =
            SourceReader::new(file).map_err(|_| unavailable("Trace source could not be opened"))?;
        if crate::trace_format::detect_trace_format_from(&request.path, reader.clone()).is_none() {
            return Err(invalid("Choose a supported capture file"));
        }
        Ok(Self {
            request,
            reader,
            options: ImportOptions::default(),
        })
    }
}

/// Import progress for one explicitly named operation.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceImportProgress {
    /// Operation key, independent of request selection.
    pub operation_id: String,
    /// Completed bytes or indexing units.
    pub completed: u64,
    /// Total indexing units or input bytes.
    pub total: u64,
}

/// Per-source trace context, never replaced with the importing machine's state.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceMetadataView {
    /// Namespace shared by every entry imported from this source.
    pub id: String,
    /// Human-readable source filename.
    pub name: String,
    /// `native`, `saz`, `har` or `netlog`.
    pub format: &'static str,
    /// Source path explicitly selected by the user.
    pub path: PathBuf,
    /// Saved-session count.
    pub sessions: usize,
    /// Import completion time in Unix milliseconds.
    pub imported_at: u64,
    /// Original capture-level metadata, including optional network context.
    pub context: Value,
    /// True only on a desktop preview with additional context available on demand.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub context_truncated: bool,
    /// Bounded source-fidelity and recovery notes.
    pub notes: Vec<String>,
}

impl TraceMetadataView {
    /// Capture details for the desktop viewer with paged metadata previews.
    #[must_use]
    pub fn desktop_preview(&self) -> Self {
        let mut notes = self.notes.clone();
        let context = metadata_preview(&self.context, &mut notes);
        Self {
            id: self.id.clone(),
            name: self.name.clone(),
            format: self.format,
            path: self.path.clone(),
            sessions: self.sessions,
            imported_at: self.imported_at,
            context_truncated: context.is_some() || self.context_truncated,
            context: context.unwrap_or_else(|| self.context.clone()),
            notes,
        }
    }

    /// Prepares capture details for the desktop viewer.
    #[must_use]
    pub fn into_desktop_preview(mut self) -> Self {
        if let Some(context) = metadata_preview(&self.context, &mut self.notes) {
            self.context = context;
            self.context_truncated = true;
        }
        self
    }

    pub(crate) fn is_requestless_netlog(&self) -> bool {
        self.sessions == 0 && self.context["netlog"].is_object()
    }

    pub(crate) fn has_flat_response(&self) -> bool {
        matches!(self.format, "har" | "netlog" | "saz")
    }
}

/// Completed import report. Source files are unchanged.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceImportResult {
    /// Direct navigation to this source's metadata.
    pub trace: TraceMetadataView,
    /// Bounded missing/malformed evidence descriptions.
    pub issues: Vec<String>,
}

/// Read-only inspection of a saved trace and its original source metadata.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceInspection {
    /// Absolute path of the inspected file.
    pub path: PathBuf,
    /// Detected trace format.
    pub format: &'static str,
    /// Number of saved exchanges.
    pub sessions: usize,
    /// Original file size in bytes.
    pub bytes: u64,
    /// Original capture-level context.
    pub context: Value,
    /// Original sources preserved by a merged trace.
    pub sources: Vec<TraceMetadataView>,
    /// Recovery and fidelity notes.
    pub notes: Vec<String>,
    /// Snapshot identifier when the desktop inspector displays a shortened result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inspection_id: Option<String>,
    /// First part of the formatted inspector text for large results.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

impl TraceInspection {
    fn from_import(data: ImportData, mut trace: TraceMetadataView, bytes: u64) -> Self {
        if let Some(summary) = trace
            .context
            .get_mut("netlog")
            .and_then(Value::as_object_mut)
        {
            summary.remove("originalEventsAvailable");
        }
        Self {
            path: trace.path,
            format: trace.format,
            sessions: trace.sessions,
            bytes,
            context: trace.context,
            sources: data.sources.into_values().collect(),
            notes: trace.notes,
            inspection_id: None,
            preview: None,
        }
    }
}

pub(crate) async fn inspect(
    request: crate::ImportRequest,
    member: Option<String>,
) -> Result<TraceInspection, AppError> {
    tokio::task::spawn_blocking(move || {
        let request = TraceImportRequest {
            path: request.path,
            password: request.password,
            max_file_bytes: request.max_file_bytes,
            operation_id: "metadata-inspection".into(),
        };
        let source = PreparedTraceImport::open(request)?;
        let (data, trace, bytes) = TraceRegistry::read_source(
            &source.request,
            source.reader,
            source.request.path.clone(),
            json::SourceOptions {
                member: member.as_deref(),
                ..Default::default()
            },
            &AtomicBool::new(false),
            &|_| {},
        )?;
        Ok(TraceInspection::from_import(data, trace, bytes))
    })
    .await
    .map_err(|_| unavailable("Trace metadata inspection failed"))?
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)] // Independent source and breakpoint evidence.
pub(crate) struct TraceEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_anchor: Option<String>,
    pub trace_id: String,
    pub original_id: String,
    /// Explicit source number, never inferred from an opaque exchange ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_number: Option<SourceRequestNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saz_source: Option<SazSource>,
    pub raw_headers: Option<SazRawHeaders>,
    pub timings: BTreeMap<String, String>,
    pub protocol_known: bool,
    pub target_known: bool,
    /// Original exchange authority when a missing or rewritten head cannot supply it.
    /// Saved in `ExchangeStarted`, separately from the displayed request target.
    #[serde(skip)]
    pub started_authority: Option<Box<str>>,
    #[serde(skip)]
    pub request_head_gaps: RequestHeadGaps,
    /// The retained UTF-8 request representation does not establish the original body size.
    #[serde(skip)]
    pub request_body_utf8: bool,
    /// The retained UTF-8 response representation does not establish the original body size.
    #[serde(skip)]
    pub response_body_utf8: bool,
    #[serde(skip)]
    pub saz_response_flattened: bool,
    #[serde(skip)]
    pub request_ended_before_breakpoints: bool,
    #[serde(skip)]
    pub breakpoint_effects: BreakpointPreviewEffects,
    #[serde(skip)]
    pub client_ip: Option<IpAddr>,
    pub diagnostics: Vec<String>,
}

impl TraceEntry {
    pub(crate) fn followed_browser_redirect(&self) -> bool {
        self.timings
            .get("NetLog completion")
            .is_some_and(|value| value == crate::netlog_evidence::FOLLOWED_BROWSER_REDIRECT)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum SazRawHeaders {
    Text(String),
    Binary { base64: String },
}

impl SazRawHeaders {
    fn from_blocks(blocks: &[Vec<u8>]) -> Self {
        let raw = blocks.join(b"\r\n\r\n\r\n".as_slice());
        match String::from_utf8(raw) {
            Ok(text) => Self::Text(text),
            Err(error) => Self::Binary {
                base64: STANDARD.encode(error.as_bytes()),
            },
        }
    }

    fn stored_len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Binary { base64 } => base64.len(),
        }
    }

    fn valid(&self, local: bool) -> bool {
        match self {
            Self::Text(text) => local || text.len() <= MAX_SAZ_RAW_HEADERS_BYTES,
            Self::Binary { base64 } => {
                (local || base64.len() <= MAX_SAZ_RAW_HEADERS_BYTES.div_ceil(3) * 4)
                    && STANDARD
                        .decode(base64)
                        .is_ok_and(|bytes| local || bytes.len() <= MAX_SAZ_RAW_HEADERS_BYTES)
            }
        }
    }

    pub(crate) fn into_display(self) -> Result<String, AppError> {
        match self {
            Self::Text(text) => Ok(text),
            Self::Binary { base64 } => {
                let raw = STANDARD
                    .decode(base64)
                    .map_err(|_| invalid("Saved trace contains invalid original headers"))?;
                let mut text = String::with_capacity(raw.len());
                crate::request_actions::append_escaped_header_bytes(&mut text, &raw);
                Ok(text)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestHeadGaps {
    pub method: bool,
    pub headers: bool,
}

impl RequestHeadGaps {
    pub(crate) fn is_empty(self) -> bool {
        !self.method && !self.headers
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SourceRequestNumber {
    pub version: u8,
    pub value: String,
    pub provenance: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SazSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connect_session: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) client_pipe_reused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) server_pipe_reused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) blind_connect: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) metrics: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    annotations: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    websocket_omitted: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    websocket_history_unavailable: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    websocket_archive_evidence: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) metrics_only: bool,
}

impl SazSource {
    pub(crate) fn pipe_reuse_only(&self) -> Self {
        Self {
            client_pipe_reused: self.client_pipe_reused,
            server_pipe_reused: self.server_pipe_reused,
            ..Self::default()
        }
    }
}

fn bound_saz_evidence(
    fields: &mut BTreeMap<String, String>,
    max_count: usize,
    max_bytes: usize,
) -> bool {
    let original_count = fields.len();
    let (mut count, mut bytes) = (0, 0);
    fields.retain(|name, value| {
        let size = name.len() + value.len();
        if name.len() > MAX_SAVED_EVIDENCE_NAME_BYTES
            || value.len() > MAX_SAVED_EVIDENCE_VALUE_BYTES
            || count == max_count
            || size > max_bytes - bytes
        {
            return false;
        }
        count += 1;
        bytes += size;
        true
    });
    fields.len() < original_count
}

#[derive(Default)]
struct State {
    viewer_closed: bool,
    keep_group_sources: bool,
    groups: HashMap<String, (Vec<ExchangeId>, Vec<String>)>,
    marker_reviews: BTreeMap<String, crate::incidents::MarkerReviewState>,
    marker_draft_dirty: bool,
    marker_undo: std::collections::VecDeque<(String, crate::incidents::MarkerSnapshot)>,
    index_bytes: usize,
    stream_index_bytes: usize,
    // Keep each import's full charge until its last entry is released. An
    // even split would undercount a large surviving entry after partial Clear.
    index_batches: Vec<ImportCharge>,
    metadata_bytes: usize,
    unbounded_metadata_charges: HashMap<String, usize>,
    metadata: BTreeMap<String, TraceMetadataView>,
    entries: HashMap<String, TraceEntry>,
    operations: HashMap<String, Arc<AtomicBool>>,
    archive_choices: HashMap<String, archive_picker::ArchiveChoice>,
    artifacts: HashMap<String, ArtifactOrigin>,
    occurrences: HashMap<String, u64>,
}

impl State {
    fn bounded_metadata_bytes(&self) -> usize {
        self.unbounded_metadata_charges
            .values()
            .fold(self.metadata_bytes, |total, bytes| {
                total.saturating_sub(*bytes)
            })
    }

    fn bounded_index_bytes(&self) -> usize {
        self.index_batches
            .iter()
            .filter(|batch| batch.unbounded)
            .fold(
                self.index_bytes.saturating_sub(self.stream_index_bytes),
                |total, batch| total.saturating_sub(batch.bytes.saturating_sub(batch.stream_bytes)),
            )
    }

    fn recount_metadata_bytes(&mut self) {
        self.unbounded_metadata_charges
            .retain(|id, _| self.metadata.contains_key(id));
        self.metadata_bytes = self.metadata.iter().fold(0usize, |total, (id, source)| {
            let bytes = trace_metadata_bytes(source).unwrap_or(MAX_HEAD_BYTES);
            if let Some(charge) = self.unbounded_metadata_charges.get_mut(id) {
                *charge = bytes;
            }
            total.saturating_add(bytes)
        });
    }

    fn cancel_imports(&mut self) {
        for canceled in self.operations.values() {
            canceled.store(true, Ordering::Release);
        }
        self.archive_choices.clear();
    }
}

struct ImportCharge {
    unbounded: bool,
    entries: HashSet<String>,
    // A request-free browser log still owns its original event index.
    evidence_owner: Option<String>,
    bytes: usize,
    stream_bytes: usize,
}

#[derive(Clone)]
pub(crate) struct ArtifactOrigin {
    lazy_payloads: bool,
    netlog_evidence: Option<Arc<crate::netlog_evidence::NetlogEvidence>>,
    reader: SourceReader,
    key: String,
    pub(crate) loss: Arc<Vec<Value>>,
}
impl ArtifactOrigin {
    pub(crate) fn digest(&self, canceled: &AtomicBool) -> Result<(String, String), AppError> {
        self.reader
            .artifact_digest(canceled)
            .map(|sha| (sha, self.key.clone()))
            .map_err(|_| {
                invalid("Original capture changed or its content identity cannot be verified")
            })
    }
}

// Dropping the awaiting task must cancel its blocking worker too. Keep the
// operation registered until that worker actually exits, preserving the bound
// on simultaneous imports even when callers repeatedly abort and retry.
struct CancelImportOnDrop(Arc<AtomicBool>);
impl Drop for CancelImportOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
struct ImportOperation {
    registry: TraceRegistry,
    id: String,
}
impl Drop for ImportOperation {
    fn drop(&mut self) {
        self.registry.lock().operations.remove(&self.id);
    }
}

#[derive(Clone, Default)]
pub(crate) struct TraceRegistry {
    publication: Arc<Mutex<()>>,
    state: Arc<Mutex<State>>,
    pub(crate) source_changes: tokio::sync::watch::Sender<()>,
}
impl TraceRegistry {
    pub(crate) fn group_ids(&self) -> Vec<String> {
        self.lock().groups.keys().cloned().collect()
    }
    pub(crate) fn retain_group_sources(&self) {
        self.lock().keep_group_sources = true;
    }
    pub(crate) fn lock_publication(&self) -> std::sync::MutexGuard<'_, ()> {
        self.publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(crate) fn group_entries(&self, id: &str) -> Result<Vec<ExchangeId>, AppError> {
        self.lock()
            .groups
            .get(id)
            .map(|group| group.0.clone())
            .ok_or_else(|| invalid("This capture is no longer loaded"))
    }
    pub(crate) fn forget_group(&self, id: &str, removed: &[ExchangeId]) {
        let mut state = self.lock();
        if let Some((_, sources)) = state.groups.remove(id) {
            for source in sources {
                state.metadata.remove(&source);
                if let Some(origin) = state.artifacts.remove(&source)
                    && let Some(evidence) = origin.netlog_evidence
                {
                    evidence.suspend(true);
                }
                state.marker_reviews.remove(&source);
                state.marker_undo.retain(|(id, _)| id != &source);
            }
        }
        Self::forget_entries_locked(&mut state, removed, true);
    }
    pub(crate) fn retained_index_bytes(&self) -> u64 {
        let state = self.lock();
        u64::try_from(state.index_bytes.saturating_add(state.metadata_bytes)).unwrap_or(u64::MAX)
    }
    pub(crate) fn netlog_metadata_ids(&self) -> Vec<String> {
        self.lock()
            .metadata
            .values()
            .filter(|source| source.format == "netlog" || source.context["netlog"].is_object())
            .map(|source| source.id.clone())
            .collect()
    }
    pub(crate) fn removed_netlog_metadata(&self, mut sources: Vec<String>) -> Vec<String> {
        let state = self.lock();
        sources.retain(|id| !state.metadata.contains_key(id));
        sources.sort_unstable();
        sources
    }
    pub(crate) fn inspection_index_bytes(&self) -> u64 {
        let state = self.lock();
        u64::try_from(state.index_bytes.saturating_add(state.metadata_bytes))
            .unwrap_or(u64::MAX)
            .saturating_add(netlog_memory_bytes(&state))
    }
    pub(crate) fn forget_entries(&self, ids: &[ExchangeId]) {
        Self::forget_entries_locked(&mut self.lock(), ids, false);
    }

    /// Runs deferred catalog and body cleanup in the same publication as trace cleanup.
    pub(crate) fn deferred_release_entries<R>(
        &self,
        release: R,
    ) -> impl FnOnce() + Send + 'static + use<R>
    where
        R: FnOnce() -> Vec<ExchangeId> + Send + 'static,
    {
        let publication = Arc::downgrade(&self.publication);
        let state = Arc::downgrade(&self.state);
        move || {
            let Some(publication) = publication.upgrade() else {
                return;
            };
            let _publication = publication
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(state) = state.upgrade() {
                let ids = release();
                let mut state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Self::forget_entries_locked(&mut state, &ids, false);
            }
        }
    }
    pub(crate) fn clear_requestless_netlogs(&self) -> Vec<String> {
        let mut state = self.lock();
        let sources_with_requests: HashSet<_> = state
            .entries
            .values()
            .map(|entry| entry.trace_id.as_str())
            .collect();
        let cleared: HashSet<_> = state
            .metadata
            .values()
            .filter(|source| {
                source.is_requestless_netlog()
                    && !sources_with_requests.contains(source.id.as_str())
            })
            .map(|source| source.id.clone())
            .collect();
        if cleared.is_empty() {
            return Vec::new();
        }
        for id in &cleared {
            state.artifacts.remove(id);
            if let Some(source) = state.metadata.get_mut(id)
                && let Some(context) = source.context.as_object_mut()
            {
                // Annotated sources can stay in the inventory after Clear.
                for key in [
                    "netlog",
                    "netlogRequestIssues",
                    "constants",
                    "polledData",
                    "userComments",
                ] {
                    context.remove(key);
                }
            }
        }
        Self::forget_entries_locked(&mut state, &[], false);
        drop(state);
        self.source_changes.send_replace(());
        let mut cleared: Vec<_> = cleared.into_iter().collect();
        cleared.sort_unstable();
        cleared
    }

    fn forget_entries_locked(state: &mut State, ids: &[ExchangeId], preserve_other_groups: bool) {
        let removed = ids
            .iter()
            .map(|id| format!("{:032x}", id.0))
            .collect::<std::collections::HashSet<_>>();
        for id in ids {
            state.entries.remove(&format!("{:032x}", id.0));
            state.occurrences.remove(&format!("{:032x}", id.0));
        }
        let sources_with_requests = state
            .entries
            .values()
            .map(|entry| entry.trace_id.clone())
            .collect::<std::collections::HashSet<_>>();
        let mut sources = sources_with_requests.clone();
        // An older Undo can expire while a newer log with no requests is open.
        sources.extend(
            state
                .metadata
                .values()
                .filter(|source| source.is_requestless_netlog())
                .map(|source| source.id.clone()),
        );
        if state.keep_group_sources || preserve_other_groups {
            sources.extend(
                state
                    .groups
                    .values()
                    .flat_map(|group| group.1.iter().cloned()),
            );
        }
        // Capture-level annotations remain reviewable without surviving requests.
        let annotated = state
            .metadata
            .iter()
            .filter(|(id, source)| {
                source.context.get("incidentMarkers").is_some()
                    || state.marker_reviews.contains_key(*id)
            })
            .map(|(id, _)| id.clone())
            .collect::<HashSet<_>>();
        state
            .metadata
            .retain(|id, _| sources.contains(id) || annotated.contains(id));
        if !state.keep_group_sources && !preserve_other_groups {
            let removed_ids = ids.iter().copied().collect::<HashSet<_>>();
            state.groups.retain(|_, (entries, sources)| {
                if !removed_ids.is_empty() {
                    entries.retain(|id| !removed_ids.contains(id));
                }
                if !entries.is_empty() {
                    return true;
                }
                *entries = Vec::new();
                sources.iter().any(|id| state.metadata.contains_key(id))
            });
        }
        state.artifacts.retain(|id, origin| {
            let keep = sources.contains(id);
            if let Some(evidence) = &origin.netlog_evidence {
                if !keep {
                    evidence.suspend(true);
                } else if !sources_with_requests.contains(id)
                    && evidence.active_revision().is_none()
                {
                    // The viewer may keep the capture's metadata after Clear.
                    // Once Undo expires, the original-event lease can be released.
                    origin.netlog_evidence = None;
                }
            }
            keep
        });
        state.index_batches.retain_mut(|batch| {
            batch.entries.retain(|id| !removed.contains(id));
            !batch.entries.is_empty()
                || batch.evidence_owner.as_ref().is_some_and(|id| {
                    state
                        .artifacts
                        .get(id)
                        .is_some_and(|origin| origin.netlog_evidence.is_some())
                })
        });
        state.index_bytes = state
            .index_batches
            .iter()
            .map(|batch| batch.bytes)
            .fold(0usize, usize::saturating_add);
        state.stream_index_bytes = state
            .index_batches
            .iter()
            .map(|batch| batch.stream_bytes)
            .fold(0usize, usize::saturating_add);
        state.recount_metadata_bytes();
    }
    // Validate each pinned file once per result, including original sources
    // nested inside merged captures. Do not perform I/O under the registry lock.
    pub(crate) fn check_search_sources(
        &self,
        ids: impl Iterator<Item = ExchangeId>,
    ) -> Result<(), AppError> {
        let readers = {
            let state = self.lock();
            let mut readers = HashMap::new();
            for id in ids {
                if let Some(entry) = state.entries.get(&format!("{:032x}", id.0))
                    && let Some(origin) = state.artifacts.get(&entry.trace_id)
                    && origin.lazy_payloads
                {
                    readers
                        .entry(entry.trace_id.clone())
                        .or_insert_with(|| origin.reader.clone());
                }
            }
            readers
        };
        if readers.values().any(|reader| !reader.unchanged()) {
            return Err(unavailable(
                "The original capture changed. Reopen it and search again.",
            ));
        }
        Ok(())
    }

    pub(crate) fn source_id(&self, id: &str) -> Option<String> {
        self.lock()
            .entries
            .get(id)
            .filter(|entry| entry.trace_id != "live")
            .map(|entry| entry.trace_id.clone())
    }
    /// Origin-scoped context cannot use an inferred placeholder for an unknown client target.
    pub(crate) fn context_source_id(&self, id: &str) -> Option<String> {
        self.lock()
            .entries
            .get(id)
            .filter(|entry| entry.trace_id != "live" && entry.target_known)
            .map(|entry| entry.trace_id.clone())
    }
    pub(crate) fn entry(&self, id: &str) -> Option<TraceEntry> {
        self.lock().entries.get(id).cloned()
    }
    // The capture summary also survives TMCap copies with capture details.
    pub(crate) fn apply_exporter(
        &self,
        trace: &str,
        caller: &mut crate::sessions::ClientIdentityView,
    ) {
        if caller.kind != "local-unknown"
            || caller.process_id.is_some()
            || caller.process_name.is_some()
        {
            return;
        }
        let state = self.lock();
        let Some(source) = state.metadata.get(trace) else {
            return;
        };
        let Some(fields) = source.context["netlog"]["browser"].as_array() else {
            return;
        };
        for (label, kind) in [
            ("NetLog exporter", "netlog-exporter"),
            ("Browser", "netlog-browser"),
            ("Product", "netlog-browser"),
        ] {
            if let Some(name) = fields
                .iter()
                .find(|field| field["label"] == label)
                .and_then(|field| field["value"].as_str())
                .filter(|name| {
                    !name.is_empty()
                        && name.len() <= 255
                        && !name.contains(['/', '\\', ':'])
                        && !name.contains(char::is_control)
                })
            {
                caller.kind = kind;
                caller.process_name = Some(name.to_owned());
                return;
            }
        }
    }
    pub(crate) fn target_missing(&self, id: ExchangeId) -> bool {
        self.lock()
            .entries
            .get(&format!("{:032x}", id.0))
            .is_some_and(|entry| !entry.target_known)
    }
    pub(crate) fn saz_pipe_reuse(&self, id: ExchangeId) -> Option<SazSource> {
        self.lock()
            .entries
            .get(&format!("{:032x}", id.0))?
            .saz_source
            .as_ref()
            .filter(|source| !source.metrics_only)
            .map(SazSource::pipe_reuse_only)
    }
    pub(crate) fn recorded_blind_connect(&self, id: ExchangeId) -> Option<bool> {
        self.lock()
            .entries
            .get(&format!("{:032x}", id.0))?
            .saz_source
            .as_ref()?
            .blind_connect
    }
    pub(crate) fn breakpoint_request_evidence(
        &self,
        id: ExchangeId,
    ) -> (Option<IpAddr>, RequestHeadGaps) {
        self.lock()
            .entries
            .get(&format!("{:032x}", id.0))
            .map_or_else(Default::default, |entry| {
                (entry.client_ip, entry.request_head_gaps)
            })
    }
    pub(crate) fn saz_response_flattened(&self, id: ExchangeId) -> bool {
        self.lock()
            .entries
            .get(&format!("{:032x}", id.0))
            .is_some_and(|entry| entry.saz_response_flattened)
    }
    pub(crate) fn request_body_utf8(&self, id: ExchangeId) -> bool {
        self.lock()
            .entries
            .get(&format!("{:032x}", id.0))
            .is_some_and(|entry| entry.request_body_utf8)
    }
    pub(crate) fn response_body_utf8(&self, id: ExchangeId) -> bool {
        self.lock()
            .entries
            .get(&format!("{:032x}", id.0))
            .is_some_and(|entry| entry.response_body_utf8)
    }
    pub(crate) fn request_ended_before_breakpoints(&self, id: ExchangeId) -> bool {
        self.lock()
            .entries
            .get(&format!("{:032x}", id.0))
            .is_some_and(|entry| entry.request_ended_before_breakpoints)
    }
    pub(crate) fn breakpoint_effects(&self, id: ExchangeId) -> BreakpointPreviewEffects {
        self.lock()
            .entries
            .get(&format!("{:032x}", id.0))
            .map_or_else(BreakpointPreviewEffects::default, |entry| {
                entry.breakpoint_effects
            })
    }
    pub(crate) fn entry_occurrence(&self, id: &str) -> Option<u64> {
        self.lock().occurrences.get(id).copied()
    }
    pub(crate) fn metadata(&self, id: &str) -> Option<TraceMetadataView> {
        let state = self.lock();
        Some(Self::metadata_view(&state, state.metadata.get(id)?.clone()))
    }
    pub(crate) fn metadata_preview(&self, id: &str) -> Option<TraceMetadataView> {
        let state = self.lock();
        Some(Self::metadata_view(
            &state,
            state.metadata.get(id)?.desktop_preview(),
        ))
    }
    pub(crate) fn list(&self) -> Vec<TraceMetadataView> {
        let state = self.lock();
        state
            .metadata
            .values()
            .map(|metadata| Self::metadata_view(&state, metadata.clone()))
            .collect()
    }
    pub(crate) fn list_previews(&self) -> Vec<TraceMetadataView> {
        let state = self.lock();
        state
            .metadata
            .values()
            .map(|metadata| Self::metadata_view(&state, metadata.desktop_preview()))
            .collect()
    }
    fn metadata_view(state: &State, mut view: TraceMetadataView) -> TraceMetadataView {
        if let Some(summary) = view
            .context
            .get_mut("netlog")
            .and_then(Value::as_object_mut)
            && summary.contains_key("originalEventsAvailable")
        {
            let available = state
                .artifacts
                .get(&view.id)
                .and_then(|origin| origin.netlog_evidence.as_ref())
                .is_some_and(|evidence| evidence.active_revision().is_some());
            summary.insert("originalEventsAvailable".into(), available.into());
        }
        view
    }
    pub(crate) fn frozen_origin(&self, id: &str) -> Option<ArtifactOrigin> {
        self.lock().artifacts.get(id).cloned()
    }
    #[cfg(test)]
    pub(crate) fn artifact_origin(
        &self,
        id: &str,
        canceled: &AtomicBool,
    ) -> Result<Option<(String, String)>, AppError> {
        self.frozen_origin(id)
            .map(|origin| origin.digest(canceled))
            .transpose()
    }
    pub(crate) fn cancel(&self, operation_id: &str) {
        let mut state = self.lock();
        if let Some(canceled) = state.operations.get(operation_id) {
            canceled.store(true, Ordering::Release);
        }
        state.archive_choices.remove(operation_id);
    }

    pub(crate) fn cancel_pending_imports(&self) {
        self.lock().cancel_imports();
    }

    pub(crate) fn close_viewer(&self) {
        let mut state = self.lock();
        state.viewer_closed = true;
        state.cancel_imports();
        for origin in state.artifacts.values() {
            if let Some(evidence) = &origin.netlog_evidence {
                evidence.suspend(true);
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) async fn import(
        &self,
        request: TraceImportRequest,
        service: ApplicationSessionService,
        store: BodyStore,
        progress: Arc<dyn Fn(TraceImportProgress) + Send + Sync>,
    ) -> Result<TraceImportResult, AppError> {
        self.import_opened(request, None, service, store, progress)
            .await
    }

    pub(crate) async fn import_prepared(
        &self,
        mut source: PreparedTraceImport,
        password: Option<transmog_capture::CapturePassword>,
        service: ApplicationSessionService,
        store: BodyStore,
        progress: Arc<dyn Fn(TraceImportProgress) + Send + Sync>,
    ) -> Result<TraceImportResult, AppError> {
        source.request.password = password;
        self.import_opened(
            source.request,
            Some((source.reader, source.options)),
            service,
            store,
            progress,
        )
        .await
    }

    async fn import_opened(
        &self,
        request: TraceImportRequest,
        reader: Option<(SourceReader, ImportOptions)>,
        service: ApplicationSessionService,
        store: BodyStore,
        progress: Arc<dyn Fn(TraceImportProgress) + Send + Sync>,
    ) -> Result<TraceImportResult, AppError> {
        if request.operation_id.is_empty()
            || request.operation_id.len() > 128
            || request.max_file_bytes == 0
        {
            return Err(invalid("Choose a bounded trace file and import operation"));
        }
        let canceled = Arc::new(AtomicBool::new(false));
        {
            let mut state = self.lock();
            if state.viewer_closed {
                return Err(unavailable("The capture viewer is closed"));
            }
            if state.operations.len() >= 4 || state.operations.contains_key(&request.operation_id) {
                return Err(invalid("Another import already uses this operation"));
            }
            state
                .operations
                .insert(request.operation_id.clone(), canceled.clone());
        }
        let _cancel_on_drop = CancelImportOnDrop(canceled.clone());
        let operation = ImportOperation {
            registry: self.clone(),
            id: request.operation_id.clone(),
        };
        let result = tokio::task::spawn_blocking(move || {
            if let Some((reader, options)) = reader {
                options
                    .archive_member_required
                    .store(false, Ordering::Release);
                let (imported, trace, _) = Self::read_source(
                    &request,
                    reader,
                    request.path.clone(),
                    json::SourceOptions {
                        limits: if options.index_limit.is_some() {
                            ImportLimits::Restricted
                        } else {
                            ImportLimits::Local
                        },
                        member: options.archive_member.as_deref(),
                        required: Some(&options.archive_member_required),
                        ..Default::default()
                    },
                    &canceled,
                    progress.as_ref(),
                )?;
                if options.require_sealed_native {
                    imported.check_workspace_checkpoint()?;
                }
                if let Some(limit) = options.index_limit {
                    let metadata = import_metadata_bytes(&imported, &trace)?;
                    let index_bytes = u64::try_from(imported.index_bytes.saturating_add(metadata))
                        .unwrap_or(u64::MAX);
                    let netlog_bytes = imported.netlog_evidence.as_ref().map_or(
                        0,
                        crate::netlog_evidence::NetlogEvidence::retained_memory_bytes,
                    );
                    if index_bytes.saturating_add(netlog_bytes) > limit {
                        return Err(AppError::new(
                            ErrorCategory::Limit,
                            "The shared capture index budget is full. Unload a capture and retry.",
                            false,
                        ));
                    }
                }
                operation
                    .registry
                    .publish_import(imported, &service, &store, trace, &canceled)
            } else {
                operation.registry.import_blocking(
                    &request,
                    &service,
                    &store,
                    &canceled,
                    progress.as_ref(),
                )
            }
        })
        .await;
        result.map_err(|_| unavailable("Trace import worker failed"))?
    }

    fn import_blocking(
        &self,
        request: &TraceImportRequest,
        service: &ApplicationSessionService,
        store: &BodyStore,
        canceled: &AtomicBool,
        progress: &(dyn Fn(TraceImportProgress) + Send + Sync),
    ) -> Result<TraceImportResult, AppError> {
        let (imported, trace, _) = Self::read(request, canceled, progress)?;
        self.publish_import(imported, service, store, trace, canceled)
    }

    fn read(
        request: &TraceImportRequest,
        canceled: &AtomicBool,
        progress: &(dyn Fn(TraceImportProgress) + Send + Sync),
    ) -> Result<(ImportData, TraceMetadataView, u64), AppError> {
        let path = std::path::absolute(&request.path)
            .map_err(|_| unavailable("Trace path could not be resolved"))?;
        let file =
            File::open(&path).map_err(|_| invalid("The selected trace file is unreadable"))?;
        let reader =
            SourceReader::new(file).map_err(|_| unavailable("Trace source could not be opened"))?;
        Self::read_source(
            request,
            reader,
            path,
            json::SourceOptions {
                ..Default::default()
            },
            canceled,
            progress,
        )
    }

    fn read_source(
        request: &TraceImportRequest,
        reader: SourceReader,
        path: PathBuf,
        selection: json::SourceOptions<'_>,
        canceled: &AtomicBool,
        progress: &(dyn Fn(TraceImportProgress) + Send + Sync),
    ) -> Result<(ImportData, TraceMetadataView, u64), AppError> {
        let bytes = reader.length();
        if bytes > request.max_file_bytes {
            return Err(invalid("The trace exceeds the selected input byte limit"));
        }
        let mut random = [0_u8; 8];
        getrandom::fill(&mut random)
            .map_err(|_| unavailable("Trace namespace could not be generated"))?;
        let prefix = u64::from_le_bytes(random).max(1);
        let trace_id = format!("trace-{prefix:016x}");
        let name = request.path.file_name().map_or_else(
            || "Capture".into(),
            |name| name.to_string_lossy().into_owned(),
        );
        let report = |completed, total| {
            progress(TraceImportProgress {
                operation_id: request.operation_id.clone(),
                completed,
                total,
            });
        };
        let artifact = reader.clone();
        let format = crate::trace_format::detect_trace_format_from(&path, reader.clone());
        if selection.member.is_some() && format != Some(crate::TraceFormat::Netlog) {
            return Err(invalid("Select a browser log from a ZIP archive"));
        }
        let limits = selection.limits;
        let mut imported = match format {
            Some(crate::TraceFormat::Saz) => import_saz(
                reader,
                prefix,
                &trace_id,
                SazImportLimits {
                    max_archive_bytes: request.max_file_bytes,
                    ..match limits {
                        ImportLimits::Local => SazImportLimits::format_maximum(),
                        ImportLimits::Restricted => SazImportLimits::default(),
                    }
                },
                canceled,
                &report,
                request.password.clone(),
            )?,
            Some(crate::TraceFormat::Native) => import_native(
                &reader,
                prefix,
                &trace_id,
                limits,
                canceled,
                &report,
                request.password.as_ref(),
            )?,
            Some(format @ (crate::TraceFormat::Har | crate::TraceFormat::Netlog)) => {
                json::import_selected(
                    reader, prefix, &trace_id, format, selection, canceled, &report,
                )?
            }
            None => return Err(invalid("Choose a TMCap, SAZ, HAR or Chromium NetLog file")),
        };
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        imported.artifact = Some(artifact);
        if let Some(summary) = imported
            .context
            .get_mut("netlog")
            .and_then(Value::as_object_mut)
        {
            summary.insert(
                "originalEventsAvailable".into(),
                imported.netlog_evidence.is_some().into(),
            );
        }
        for source in imported.sources.values_mut() {
            if let Some(summary) = source
                .context
                .get_mut("netlog")
                .and_then(Value::as_object_mut)
            {
                summary.remove("originalEventsAvailable");
            }
        }
        let trace = TraceMetadataView {
            context_truncated: false,
            id: trace_id.clone(),
            name,
            format: imported.format,
            path,
            sessions: imported.sessions.len(),
            imported_at: millis(SystemTime::now()),
            context: std::mem::take(&mut imported.context),
            notes: bounded_source_notes(
                std::mem::take(&mut imported.notes)
                    .into_iter()
                    .chain(imported.issues.iter().cloned()),
            ),
        };
        Ok((imported, trace, bytes))
    }

    /// Verifies that a staged checkpoint fits the same limits as a fresh restore.
    pub(crate) fn validate_workspace_checkpoint(file: File, path: PathBuf) -> Result<(), AppError> {
        Self::validate_staged_native(file, path, None)
    }

    pub(crate) fn validate_staged_native(
        file: File,
        path: PathBuf,
        password: Option<transmog_capture::CapturePassword>,
    ) -> Result<(), AppError> {
        let reader = SourceReader::new(file)
            .map_err(|_| unavailable("The staged TMCap file could not be read"))?;
        let request = TraceImportRequest {
            operation_id: "validate-workspace-checkpoint".into(),
            path: path.clone(),
            password,
            max_file_bytes: u64::MAX,
        };
        let (imported, trace, _) = Self::read_source(
            &request,
            reader,
            path,
            json::SourceOptions::default(),
            &AtomicBool::new(false),
            &|_| {},
        )?;
        imported.check_workspace_checkpoint()?;
        check_import_capacity(
            &State::default(),
            &imported,
            import_metadata_bytes(&imported, &trace)?,
        )
    }

    pub(crate) fn import_case_source(
        &self,
        reader: SourceReader,
        request: &TraceImportRequest,
        application: &crate::Application,
        contexts: BTreeMap<String, Box<dyn std::io::Read + Send>>,
        keys: &HashSet<String>,
        canceled: &Arc<AtomicBool>,
    ) -> Result<TraceImportResult, AppError> {
        {
            let mut state = self.lock();
            if state.viewer_closed {
                return Err(unavailable("The capture viewer is closed"));
            }
            if state.operations.len() >= 4 || state.operations.contains_key(&request.operation_id) {
                return Err(invalid(
                    "Another import already uses this operation or the import limit was reached",
                ));
            }
            state
                .operations
                .insert(request.operation_id.clone(), canceled.clone());
        }
        let _operation = ImportOperation {
            registry: self.clone(),
            id: request.operation_id.clone(),
        };
        if crate::trace_format::detect_trace_format_from(&request.path, reader.clone())
            != Some(crate::TraceFormat::Native)
        {
            return Err(AppError::new(
                ErrorCategory::Unsupported,
                "Case evidence inspection currently requires a native capture",
                false,
            ));
        }
        let (mut imported, mut trace, _) = Self::read_source(
            request,
            reader,
            PathBuf::new(),
            json::SourceOptions::default(),
            canceled,
            &|_| {},
        )?;
        // Case labels are descriptive text and may contain path separators.
        trace.name = request.path.to_string_lossy().into_owned();
        if keys.iter().any(|key| {
            !(key == "root" && imported.sources.is_empty())
                && imported.source_keys.get(&source_namespace(&trace.id, key)) != Some(key)
        }) {
            return Err(invalid(
                "Case source key is absent from its native evidence object",
            ));
        }
        restore_case_context(&mut imported, &mut trace, contexts, canceled)?;
        let store = application
            .body_store
            .as_ref()
            .ok_or_else(|| unavailable("Body retention is not configured"))?;
        self.publish_import(imported, &application.service, store, trace, canceled)
    }

    pub(crate) fn case_links(
        &self,
        parent: &str,
        keys: &HashSet<String>,
        digest: &str,
    ) -> Vec<crate::CaseEvidenceLink> {
        // Publication already indexed source keys and original occurrences.
        // Reuse them without cloning full trace entries or hashing each key per row.
        let state = self.lock();
        let Some((ids, _)) = state.groups.get(parent) else {
            return Vec::new();
        };
        let mut links = ids
            .iter()
            .filter_map(|id| {
                let id = format!("{:032x}", id.0);
                let entry = state.entries.get(&id)?;
                let key = &state.artifacts.get(&entry.trace_id)?.key;
                if !keys.contains(key) {
                    return None;
                }
                Some(crate::CaseEvidenceLink {
                    reference: transmog_portable::EvidenceReference {
                        artifact_sha256: digest.to_owned(),
                        source_key: key.clone(),
                        exchange_id: Some(entry.original_id.clone()),
                        occurrence: state.occurrences.get(&id)?.to_string(),
                        boundary: "client-response".into(),
                    },
                    exchange_id: id,
                })
            })
            .collect::<Vec<_>>();
        drop(state);
        // Native import allocates runtime IDs in original appearance order.
        links.sort_unstable_by(|a, b| a.exchange_id.cmp(&b.exchange_id));
        links
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Keep the atomic catalog, index and source publication together."
    )]
    fn publish_import(
        &self,
        mut staged: ImportData,
        service: &ApplicationSessionService,
        store: &BodyStore,
        trace: TraceMetadataView,
        canceled: &AtomicBool,
    ) -> Result<TraceImportResult, AppError> {
        let _staging = staged.netlog_import_slot.take();
        let imported = staged;
        let trace_id = trace.id.clone();
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        let extra_metadata = import_metadata_bytes(&imported, &trace)?;
        let group_ids = imported
            .entries
            .keys()
            .filter_map(|id| u128::from_str_radix(id, 16).ok().map(ExchangeId))
            .collect::<Vec<_>>();
        let group_sources = std::iter::once(trace_id.clone())
            .chain(imported.sources.keys().cloned())
            .collect::<Vec<_>>();
        let prepared_requests = imported
            .sessions
            .iter()
            .filter(|session| crate::composer_response::is_prepared_request(session))
            .map(|session| session.exchange_id)
            .collect::<Vec<_>>();
        let index_charge = ImportCharge {
            unbounded: imported.unbounded,
            entries: imported.entries.keys().cloned().collect(),
            evidence_owner: imported.netlog_evidence.as_ref().map(|_| trace_id.clone()),
            bytes: imported.index_bytes,
            stream_bytes: imported.stream_index_bytes,
        };
        let occurrences = import_occurrences(&imported.entries);
        let retained_trace = trace.clone();

        let _publication = self.lock_publication();
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        {
            let state = self.lock();
            if state.keep_group_sources && state.groups.len() >= 16 {
                return Err(invalid(
                    "Unload a capture before loading another (maximum 16 per inspection session)",
                ));
            }
            check_import_capacity(&state, &imported, extra_metadata)?;
            if state.metadata.contains_key(&trace.id)
                || imported
                    .sources
                    .keys()
                    .any(|id| state.metadata.contains_key(id))
            {
                return Err(invalid(
                    "Trace source namespace collided; import the file again",
                ));
            }
        }
        // Catalog publication is atomic. All fallible source/index work precedes
        // it, so canceling or a bad file never leaves half an import in Traffic.
        let unbounded = imported.unbounded;
        let prepare = || {
            let mut state = self.lock();
            // Recheck after acquiring the catalog lock. This is the commit
            // point: once preparation starts, publish the whole batch.
            if state.viewer_closed || canceled.load(Ordering::Acquire) {
                return Err(transmog_session::CatalogError::ImportCanceled);
            }
            for body in imported.bodies {
                store.register_saved(
                    body.id,
                    body.boundary,
                    &body.headers,
                    body.response,
                    body.source,
                    body.observed,
                    body.complete,
                );
            }
            store.mark_prepared_requests(&prepared_requests);
            state.index_bytes = state.index_bytes.saturating_add(imported.index_bytes);
            state.stream_index_bytes = state
                .stream_index_bytes
                .saturating_add(imported.stream_index_bytes);
            state.index_batches.push(index_charge);
            state.metadata_bytes = state.metadata_bytes.saturating_add(extra_metadata);
            if unbounded {
                // Imported TMCap files may include many original sources. Charge
                // each independently so editing or removing one keeps totals exact.
                for source in std::iter::once(&retained_trace).chain(imported.sources.values()) {
                    state.unbounded_metadata_charges.insert(
                        source.id.clone(),
                        trace_metadata_bytes(source).unwrap_or(usize::MAX),
                    );
                }
            }
            state
                .groups
                .insert(trace_id.clone(), (group_ids, group_sources));
            state.metadata.extend(imported.sources);
            state.metadata.insert(trace_id.clone(), retained_trace);
            install_origins(
                &mut state,
                &trace_id,
                imported.artifact.as_ref(),
                &imported.source_keys,
                &imported.native_loss,
            );
            state.occurrences.extend(occurrences);
            if let Some(origin) = state.artifacts.get_mut(&trace_id) {
                origin.netlog_evidence = imported.netlog_evidence.map(Arc::new);
                if origin.netlog_evidence.is_some()
                    && let Some(member) = trace.context.get("archiveMember").and_then(Value::as_str)
                {
                    origin.key = format!("member-{}", transmog_portable::sha256(member.as_bytes()));
                }
            }
            state.entries.extend(imported.entries);
            Ok(())
        };
        let catalog = service.catalog();
        let publication = if unbounded {
            catalog.try_import_unbounded_sessions_with(imported.sessions, prepare)
        } else {
            catalog.try_import_sessions_with(imported.sessions, prepare)
        };
        publication.map_err(|error| match error {
            transmog_session::CatalogError::ImportCanceled => unavailable("Trace import canceled"),
            transmog_session::CatalogError::RequestNumberExhausted => invalid(
                "This workspace has no request numbers left. Open the capture in a new workspace.",
            ),
            _ => invalid("The viewer's imported-entry limit was reached"),
        })?;
        self.source_changes.send_replace(());
        Ok(TraceImportResult {
            trace,
            issues: imported.issues,
        })
    }
}

#[path = "trace_markers.rs"]
mod marker_review;

fn restore_case_context(
    imported: &mut ImportData,
    trace: &mut TraceMetadataView,
    contexts: BTreeMap<String, Box<dyn std::io::Read + Send>>,
    canceled: &AtomicBool,
) -> Result<(), AppError> {
    use std::io::Read as _;
    let mut buffer = vec![0; 128 * 1024];
    for (key, mut body) in contexts {
        let mut bytes = Vec::new();
        loop {
            if canceled.load(Ordering::Acquire) {
                return Err(unavailable("Case evidence opening canceled"));
            }
            let count = body
                .read(&mut buffer)
                .map_err(|_| invalid("Case context is unavailable"))?;
            if count == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..count]);
        }
        let mut payload: Value =
            serde_json::from_slice(&bytes).map_err(|_| invalid("Invalid source context JSON"))?;
        drop(bytes);
        let context = payload
            .get_mut("context")
            .map(Value::take)
            .ok_or_else(|| invalid("Invalid capture-metadata context object"))?;
        transmog_capture::support::validate_context(&context)
            .map_err(|_| invalid("Invalid case source context"))?;
        let target = if key == "root" && imported.sources.is_empty() {
            &mut *trace
        } else {
            imported
                .sources
                .get_mut(&source_namespace(&trace.id, &key))
                .ok_or_else(|| invalid("Case context references an absent internal source"))?
        };
        let loss = target.context.get("globalLoss").cloned();
        target.context = context;
        if let Some(summary) = target
            .context
            .get_mut("netlog")
            .and_then(Value::as_object_mut)
        {
            summary.remove("originalEventsAvailable");
        }
        if let Some(loss) = loss {
            if target.context.is_null() {
                target.context = serde_json::json!({});
            }
            target
                .context
                .as_object_mut()
                .ok_or_else(|| invalid("Case source context must be an object"))?
                .insert("globalLoss".into(), loss);
        }
        // Preserve original notes separately from the summary of generated warnings.
        if let Some(notes) = payload.get_mut("notes") {
            target.notes.extend(
                serde_json::from_value::<Vec<String>>(notes.take())
                    .map_err(|_| invalid("Invalid case source notes"))?,
            );
        }
    }
    Ok(())
}

fn install_origins(
    state: &mut State,
    trace_id: &str,
    reader: Option<&SourceReader>,
    keys: &HashMap<String, String>,
    loss: &Arc<Vec<Value>>,
) {
    if let Some(reader) = reader {
        let lazy_payloads = state
            .metadata
            .get(trace_id)
            .is_some_and(|trace| matches!(trace.format, "native" | "saz"));
        state.artifacts.insert(
            trace_id.into(),
            ArtifactOrigin {
                lazy_payloads,
                netlog_evidence: None,
                reader: reader.clone(),
                key: "root".into(),
                loss: loss.clone(),
            },
        );
        for (id, key) in keys {
            state.artifacts.insert(
                id.clone(),
                ArtifactOrigin {
                    lazy_payloads,
                    netlog_evidence: None,
                    reader: reader.clone(),
                    key: key.clone(),
                    loss: loss.clone(),
                },
            );
        }
    }
}

fn import_occurrences(entries: &HashMap<String, TraceEntry>) -> Vec<(String, u64)> {
    let mut ordered = entries.iter().collect::<Vec<_>>();
    ordered.sort_by(|a, b| a.0.cmp(b.0));
    let mut counts = BTreeMap::new();
    ordered
        .into_iter()
        .map(|(id, entry)| {
            let count = counts
                .entry((&entry.trace_id, &entry.original_id))
                .or_insert(0_u64);
            let occurrence = *count;
            *count += 1;
            (id.clone(), occurrence)
        })
        .collect()
}

struct ImportedBody {
    id: ExchangeId,
    boundary: ExchangeBoundary,
    headers: HeaderBlock,
    response: Option<ResponseHead>,
    source: Arc<dyn SavedBodySource>,
    observed: u64,
    complete: bool,
}
struct ImportData {
    unbounded: bool,
    netlog_evidence: Option<crate::netlog_evidence::NetlogEvidence>,
    sealed_native: bool,
    native_loss: Arc<Vec<Value>>,
    source_keys: HashMap<String, String>,
    artifact: Option<SourceReader>,
    index_bytes: usize,
    // Stream history scales with recorded activity; it is measured but is not
    // subject to the HTTP metadata quota. Payload content remains lazy.
    stream_index_bytes: usize,
    sources: BTreeMap<String, TraceMetadataView>,
    format: &'static str,
    sessions: Vec<SessionSnapshot>,
    entries: HashMap<String, TraceEntry>,
    bodies: Vec<ImportedBody>,
    context: Value,
    notes: Vec<String>,
    issues: Vec<String>,
    // A decoded NetLog still owns staging memory until publication or discard.
    netlog_import_slot: Option<tokio::sync::SemaphorePermit<'static>>,
}

impl ImportData {
    fn check_workspace_checkpoint(&self) -> Result<(), AppError> {
        if self.sealed_native {
            Ok(())
        } else {
            Err(invalid(
                "The automatic traffic copy is not a complete native capture.",
            ))
        }
    }
}

fn import_metadata_bytes(
    imported: &ImportData,
    trace: &TraceMetadataView,
) -> Result<usize, AppError> {
    std::iter::once(trace)
        .chain(imported.sources.values())
        .try_fold(0usize, |total, source| {
            trace_metadata_bytes(source).map(|bytes| total.saturating_add(bytes))
        })
        .map_err(|_| invalid("Invalid trace source metadata"))
}

fn netlog_memory_bytes(state: &State) -> u64 {
    state
        .artifacts
        .values()
        .filter_map(|origin| origin.netlog_evidence.as_ref())
        .map(|evidence| evidence.retained_memory_bytes())
        .fold(0, u64::saturating_add)
}

fn check_import_capacity(
    state: &State,
    imported: &ImportData,
    extra_metadata: usize,
) -> Result<(), AppError> {
    if imported.unbounded {
        return Ok(());
    }
    let bounded_sources = state
        .metadata
        .len()
        .saturating_sub(state.unbounded_metadata_charges.len());
    if state.bounded_index_bytes().saturating_add(
        imported
            .index_bytes
            .saturating_sub(imported.stream_index_bytes),
    ) > MAX_HEAD_BYTES * 2
        || state
            .bounded_metadata_bytes()
            .saturating_add(extra_metadata)
            > MAX_HEAD_BYTES
        || bounded_sources
            .saturating_add(imported.sources.len())
            .saturating_add(1)
            > 10_000
    {
        return Err(invalid(
            "The viewer's combined trace index limit was reached",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn import_saz(
    reader: SourceReader,
    prefix: u64,
    trace_id: &str,
    limits: SazImportLimits,
    canceled: &AtomicBool,
    progress: &dyn Fn(u64, u64),
    password: Option<transmog_capture::CapturePassword>,
) -> Result<ImportData, AppError> {
    let mut archive =
        SazArchive::with_password(reader, limits, password).map_err(AppError::from)?;
    let index = archive
        .index(
            |done, total| progress(done as u64, total as u64),
            || canceled.load(Ordering::Acquire),
        )
        .map_err(AppError::from)?;
    let mut result = ImportData {
        unbounded: limits.max_index_bytes == usize::MAX,
        sealed_native: false,
        netlog_evidence: None,
        netlog_import_slot: None,
        source_keys: HashMap::new(),
        artifact: None,
        format: "saz",
        native_loss: Arc::default(),
        stream_index_bytes: 0,
        sources: BTreeMap::new(),
        index_bytes: 0,
        sessions: Vec::new(),
        entries: HashMap::new(),
        bodies: Vec::new(),
        context: index.trace_metadata.unwrap_or(Value::Null),
        notes: Vec::new(),
        issues: index
            .issues
            .into_iter()
            .map(|issue| format!("Session {}: {}", issue.source_id, issue.message))
            .collect(),
    };
    if index.sessions.iter().any(|session| {
        session
            .metadata
            .flags
            .get("x-transmog-xml-character-projection")
            .is_some_and(|value| value == "unicode-escapes")
    }) {
        result.notes.push("Some conventional SAZ metadata values use visible Unicode escapes for characters XML cannot represent. Transmog restores the original text when importing these marked values.".into());
    }
    if index.additional_issues > 0 {
        result
            .issues
            .push(format!("{} additional issues", index.additional_issues));
    }
    let mut head_bytes = 0_usize;
    let mut websocket_bytes = 0_usize;
    let mut omitted_body_issues = 0_usize;
    let mut request_order = HashMap::new();
    for source in index.trace_sources {
        head_bytes += serde_json::to_vec(&source)
            .map_err(|_| invalid("Invalid SAZ source"))?
            .len();
        let original_key = source["id"]
            .as_str()
            .ok_or_else(|| invalid("Missing source identity"))?
            .to_owned();
        let source = saved_source(source, trace_id, limits.max_sessions)?;
        result.source_keys.insert(source.id.clone(), original_key);
        if result.sources.insert(source.id.clone(), source).is_some() {
            return Err(invalid("Duplicate SAZ source metadata"));
        }
    }
    let generated_outcomes =
        generated_connection_outcomes(&index.sessions, limits.max_index_bytes == usize::MAX);
    for (position, mut session) in index.sessions.into_iter().enumerate() {
        if session
            .metadata
            .flags
            .get("x-transmog-connection-context")
            .is_some_and(|value| value == "true")
        {
            continue;
        }
        let evidence = session.evidence.take();
        let saz_response_projected =
            evidence.is_some() || session.metadata.flags.contains_key("x-transmog-terminal");
        if let Some(order) = evidence
            .as_ref()
            .and_then(|evidence| evidence.request_order.as_ref())
        {
            request_order.insert(
                position,
                order
                    .parse::<u64>()
                    .map_err(|_| invalid("Invalid saved request order"))?,
            );
        }
        head_bytes = head_bytes.saturating_add(session.evidence_bytes);
        let saved = evidence
            .as_ref()
            .and_then(|evidence| evidence.provenance.clone())
            .map(serde_json::from_value::<SavedEntry>)
            .transpose()
            .map_err(|_| invalid("Invalid SAZ entry association"))?;
        if saved
            .as_ref()
            .is_some_and(|saved| !saved.valid(result.unbounded))
        {
            return Err(invalid("SAZ entry association exceeds its limits"));
        }
        let generated_connect_headers = session
            .metadata
            .flags
            .get("x-transmog-connect-export-headers")
            .map_or_default(|value| value.split(',').map(str::to_owned).collect::<Vec<_>>());
        if !generated_connect_headers.is_empty()
            && evidence.is_none()
            && let Some(response) = &mut session.response
        {
            response.headers = HeaderBlock::from_fields(
                response
                    .headers
                    .iter()
                    .filter(|field| {
                        !generated_connect_headers
                            .iter()
                            .any(|name| field.name().eq_ignore_ascii_case(name.as_bytes()))
                    })
                    .cloned()
                    .collect(),
            );
        }
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        let id = ExchangeId(u128::from(prefix) << 64 | (position as u128 + 1));
        let missing_request = session
            .metadata
            .flags
            .get("x-transmog-missing-request-head")
            .is_some_and(|value| value == "true");
        let missing_response = session
            .metadata
            .flags
            .get("x-transmog-missing-response-head")
            .is_some_and(|value| value == "true");
        let mut request = session
            .request
            .as_ref()
            .filter(|_| !missing_request)
            .map(|request| request.request_head(&session.metadata))
            .transpose()
            .map_err(|_| invalid("Saved request target is unavailable"))?;
        // The conventional member describes the saved body representation. The
        // extended fields describe the original request seen by the proxy.
        if let Some(headers) = evidence
            .as_ref()
            .and_then(|evidence| evidence.request_headers.as_ref())
            && let Some(head) = &mut request
        {
            head.headers = native_headers(headers.clone())?;
        }
        let mut response = session
            .response
            .as_ref()
            .filter(|_| !missing_response)
            .map(transmog_saz::ArchiveMessage::response_head)
            .transpose()
            .map_err(|_| invalid("Saved response head is unavailable"))?;
        if let Some(headers) = evidence
            .as_ref()
            .and_then(|evidence| evidence.response_headers.as_ref())
            && let Some(head) = &mut response
        {
            head.headers = native_headers(headers.clone())?;
        }
        for (boundary, flag, head_version) in [
            (
                "client-request",
                "x-transmog-original-request-protocol",
                request.as_mut().map(|head| &mut head.source_version),
            ),
            (
                "client-response",
                "x-transmog-original-response-protocol",
                response.as_mut().map(|head| &mut head.source_version),
            ),
        ] {
            let version = evidence
                .as_ref()
                .and_then(|evidence| {
                    evidence
                        .performance
                        .protocols
                        .iter()
                        .find(|item| item.boundary == boundary)
                        .map(|item| item.version.as_str())
                })
                .or_else(|| session.metadata.flags.get(flag).map(String::as_str));
            if let (Some(version), Some(head_version)) = (version, head_version) {
                if version.starts_with("HTTP/2") {
                    *head_version = HttpLegVersion::Http2;
                } else if version.starts_with("HTTP/3") {
                    *head_version = HttpLegVersion::Http3;
                }
            }
        }
        let original_websocket_status = session
            .metadata
            .flag("x-transmog-websocket-original-status", 3)
            .and_then(|status| status.parse::<u16>().ok())
            .filter(|status| (200..300).contains(status));
        let explicit_websocket_projection = session
            .metadata
            .flag(transmog_saz::WEBSOCKET_REQUEST_PROJECTION_FLAG, 4)
            == Some("true");
        let projected_websocket = (explicit_websocket_projection
            || session.metadata.bit_flags & (0x40000 | 0x1000) == 0x40000)
            && session.metadata.flags.contains_key("x-transmog-terminal")
            && session
                .metadata
                .flag("x-transmog-websocket-original-method", 7)
                == Some("CONNECT")
            && request.as_ref().is_some_and(|request| {
                matches!(
                    request.source_version,
                    HttpLegVersion::Http2 | HttpLegVersion::Http3
                ) && request.method == "GET"
            })
            && session.request.as_ref().is_some_and(|message| {
                transmog_core::stream::is_websocket_upgrade_candidate(&message.headers)
            })
            && match response.as_ref() {
                Some(head) if head.status == 101 => original_websocket_status.is_some(),
                Some(_) => explicit_websocket_projection,
                None => {
                    missing_response
                        && (explicit_websocket_projection || session.websocket_member.is_some())
                }
            };
        if projected_websocket && let Some(request) = request.as_mut() {
            request.method = "CONNECT".into();
        }
        if let (Some(response), Some(status)) = (response.as_mut(), original_websocket_status)
            && response.status == 101
            && (projected_websocket
                || missing_request
                    && session.metadata.bit_flags & 0x40000 != 0
                    && session
                        .metadata
                        .flag("x-transmog-websocket-framing", 512)
                        .is_some()
                    && matches!(
                        response.source_version,
                        HttpLegVersion::Http2 | HttpLegVersion::Http3
                    ))
        {
            response.status = status;
        }
        let extended_websocket = projected_websocket
            || (session.request.as_ref().is_some_and(|request| {
                request
                    .pseudo_headers
                    .get(":protocol")
                    .is_some_and(|protocol| protocol == "websocket")
            }) && request
                .as_ref()
                .is_some_and(|head| head.method == "CONNECT"));
        let target = request
            .as_ref()
            .map_or_else(unknown_target, |request| request.target.clone());
        let client_ip = session
            .metadata
            .flags
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-clientIP"))
            .and_then(|(_, value)| value.parse::<IpAddr>().ok());
        let saved_client = evidence
            .as_ref()
            .and_then(|evidence| evidence.client_addr.as_ref())
            .and_then(|addr| addr.parse().ok());
        let client = saved_client.unwrap_or_else(|| {
            client_ip.map_or_else(
                || "127.0.0.1:0".parse().expect("constant peer"),
                |ip| {
                    SocketAddr::new(
                        ip,
                        session
                            .metadata
                            .flags
                            .iter()
                            .find(|(name, _)| name.eq_ignore_ascii_case("x-clientport"))
                            .and_then(|(_, port)| port.parse::<u16>().ok())
                            .unwrap_or(0),
                    )
                },
            )
        });
        let recorded_client_ip = saved_client.map_or_else(
            || client_ip.filter(|ip| !ip.is_unspecified()),
            recorded_socket_ip,
        );
        let started = session
            .metadata
            .timers
            .get("ClientBeginRequest")
            .and_then(|value| timestamp(value))
            .or_else(|| {
                session
                    .metadata
                    .metrics
                    .get("RequestStartedOn")
                    .and_then(|value| timestamp(value))
            })
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let ended = session
            .metadata
            .timers
            .get("ClientDoneResponse")
            .and_then(|value| timestamp(value))
            .or_else(|| {
                session
                    .metadata
                    .metrics
                    .get("SessionFinishedOn")
                    .and_then(|value| timestamp(value))
            });
        let version = request
            .as_ref()
            .map_or(HttpLegVersion::Http1, |request| request.source_version);
        let mut metadata = metadata(
            id,
            target,
            client,
            evidence
                .as_ref()
                .and_then(|evidence| evidence.client_identity.clone())
                .or_else(|| session.metadata.client_identity_with_limits(limits))
                .unwrap_or_else(|| {
                    if match client.ip() {
                        IpAddr::V6(ip) => ip
                            .to_ipv4_mapped()
                            .map_or(ip.is_loopback(), |ip| ip.is_loopback()),
                        IpAddr::V4(ip) => ip.is_loopback(),
                    } {
                        ClientIdentity::default()
                    } else {
                        ClientIdentity::Remote
                    }
                }),
            version,
            started,
        );
        if request.is_some() {
            let metadata = Arc::make_mut(&mut metadata);
            metadata.client_body_length = session.metadata.client_request_body_length();
            metadata.websocket_requested = extended_websocket;
        }
        let mut snapshot = empty_snapshot(metadata, request.clone(), response.clone(), ended);
        if let Some((head, ended_at_headers)) = session.metadata.upstream_response_head() {
            for field in head.headers.iter() {
                head_bytes = head_bytes.saturating_add(
                    std::mem::size_of::<HeaderField>() + field.name().len() + field.value().len(),
                );
            }
            if head_bytes > limits.max_index_bytes {
                return Err(invalid("Saved trace headers exceed the viewer index limit"));
            }
            snapshot.response_heads.push(ObservedResponseHead {
                boundary: ExchangeBoundary::UpstreamResponse,
                head,
                ended_at_headers,
            });
        }
        let fiddler_connect = evidence
            .is_none()
            .then(|| saz_transport::FiddlerConnect::recorded(&session, request.as_ref()))
            .flatten();
        if evidence.is_none() {
            let transports = saz_transport::observations(
                &session,
                request.as_ref(),
                prefix,
                &generated_outcomes,
                fiddler_connect,
                result.unbounded,
            )?;
            if !transports.is_empty() {
                charge_saz_transport_index(&mut head_bytes, &transports, limits.max_index_bytes)?;
                snapshot.performance.transports.extend(transports);
            }
        }
        let recorded_terminal = session.metadata.flag("x-transmog-terminal", 9);
        if matches!(recorded_terminal, Some("failed" | "active"))
            || (recorded_terminal != Some("completed") && session.metadata.aborted)
        {
            let failure = evidence
                .as_ref()
                .and_then(|evidence| evidence.failure.as_ref());
            let category = failure
                .map(|failure| failure.category.as_str())
                .or_else(|| {
                    session
                        .metadata
                        .flags
                        .get("x-transmog-failure-category")
                        .map(String::as_str)
                });
            let message = failure.map(|failure| failure.message.as_str()).or_else(|| {
                session
                    .metadata
                    .flags
                    .get("x-transmog-failure-message")
                    .map(String::as_str)
            });
            let message = message.or_else(|| {
                session
                    .metadata
                    .aborted
                    .then_some("The source archive marked this exchange as aborted.")
            });
            snapshot.terminal = Some(saved_failure(snapshot.metadata.clone(), category, message));
        }
        if matches!(
            fiddler_connect,
            Some(saz_transport::FiddlerConnect::DnsFailed)
        ) {
            snapshot.terminal = Some(saved_failure(
                snapshot.metadata.clone(),
                Some("Route"),
                Some(
                    "Fiddler reported a DNS lookup failure while establishing the CONNECT tunnel.",
                ),
            ));
        }
        let mut diagnostics = Vec::new();
        let mut websocket_omitted = None;
        let mut websocket_history_unavailable = false;
        let websocket_headers = session.response.as_ref().map(|response| &response.headers);
        let recorded_websocket = session.metadata.bit_flags & 0x40000 != 0;
        let upgrade_recorded = recorded_websocket
            || websocket_headers.is_some_and(transmog_core::stream::is_websocket_upgrade_candidate)
            || request.as_ref().is_some_and(|request| {
                transmog_core::stream::is_websocket_upgrade_candidate(&request.headers)
            });
        let websocket_handshake = match response.as_ref().map(|response| response.status) {
            None => {
                recorded_websocket
                    || (upgrade_recorded || extended_websocket)
                        && session.websocket_member.is_some()
            }
            Some(101) => websocket_headers
                .filter(|headers| headers.values("upgrade").next().is_some())
                .map_or(
                    upgrade_recorded,
                    transmog_core::stream::is_websocket_upgrade_candidate,
                ),
            Some(200..=299) => {
                extended_websocket
                    || (request.is_none()
                        && recorded_websocket
                        && response.as_ref().is_some_and(|head| {
                            matches!(
                                head.source_version,
                                HttpLegVersion::Http2 | HttpLegVersion::Http3
                            )
                        }))
            }
            _ => false,
        };
        if websocket_handshake || session.websocket_member.is_some() {
            use transmog_core::stream::{StreamProtocol, StreamState, StreamStatus};

            let note = if websocket_handshake {
                websocket_history_unavailable = session.websocket_member.is_none()
                    || session
                        .metadata
                        .flag(transmog_saz::WEBSOCKET_HISTORY_UNAVAILABLE_FLAG, 4)
                        == Some("true");
                websocket_omitted = session
                    .metadata
                    .flag(transmog_saz::WEBSOCKET_OMITTED_FLAG, 20)
                    .and_then(|count| count.parse::<u64>().ok())
                    .filter(|&count| count != 0);
                let note = match session.websocket_member.map(|member| {
                    archive.read_websocket(
                        member,
                        websocket_headers,
                        if limits.max_index_bytes == usize::MAX {
                            usize::MAX
                        } else {
                            limits.max_index_bytes.saturating_sub(websocket_bytes)
                        },
                        || canceled.load(Ordering::Acquire),
                    )
                }) {
                    None => None,
                    Some(Ok(archived)) => {
                        websocket_bytes =
                            websocket_bytes.saturating_add(archived.history.retained_bytes);
                        snapshot.stream_history = archived.history;
                        if archived.unfinished_messages != 0 {
                            websocket_omitted = Some(
                                websocket_omitted
                                    .unwrap_or_default()
                                    .saturating_add(archived.unfinished_messages),
                            );
                        }
                        (archived.unfinished_messages != 0)
                            .then_some("The archive ends with an unfinished WebSocket message.")
                    }
                    Some(Err(transmog_saz::SazError::Canceled)) => {
                        return Err(unavailable("Trace import canceled"));
                    }
                    Some(Err(error)) => {
                        websocket_history_unavailable = true;
                        Some(
                            if matches!(error, transmog_saz::SazError::ImportLimitExceeded) {
                                "WebSocket history exceeded the archive viewer limits."
                            } else {
                                "WebSocket history could not be read from the archive."
                            },
                        )
                    }
                };
                let coverage = websocket_omitted.map(|count| format!("WebSocket archive coverage is incomplete. {count} observations were unavailable."));
                if let Some(coverage) = &coverage {
                    diagnostics.push(coverage.clone());
                }
                let missing = websocket_history_unavailable
                    .then_some("The original WebSocket history was unavailable.");
                if let Some(missing) = missing {
                    diagnostics.push(missing.into());
                }
                snapshot.stream = Some(StreamState {
                    protocol: StreamProtocol::WebSocket,
                    status: StreamStatus::Unknown,
                    at_millis: 0,
                    reason: Some(
                        note.or(missing)
                            .map(str::to_owned)
                            .or(coverage)
                            .unwrap_or_else(|| {
                                "The archive does not record the WebSocket lifetime.".into()
                            }),
                    ),
                });
                note
            } else {
                Some("The WebSocket history does not match the saved HTTP handshake.")
            };
            if let Some(note) = note {
                if result.issues.len() < 512 {
                    result
                        .issues
                        .push(format!("Session {}: {note}", session.source_id));
                } else {
                    omitted_body_issues += 1;
                }
                diagnostics.push(note.into());
            }
        }
        if evidence.is_none()
            && let Some(diagnostic) = session.metadata.flag(
                transmog_saz::FIDDLER_CONNECT_DIAGNOSTIC_FLAG,
                if result.unbounded {
                    usize::MAX
                } else {
                    MAX_SAVED_EVIDENCE_VALUE_BYTES
                },
            )
        {
            head_bytes = head_bytes.saturating_add(diagnostic.len());
            diagnostics.push(diagnostic.to_owned());
        }
        let mut raw_blocks = Vec::new();
        for (message, boundary, response_head) in [
            (session.request, ExchangeBoundary::ClientRequest, None),
            (
                session.response,
                ExchangeBoundary::ClientResponse,
                response.clone(),
            ),
        ] {
            let Some(mut message) = message else {
                continue;
            };
            let missing_head = if boundary == ExchangeBoundary::ClientRequest {
                missing_request
            } else {
                missing_response
            };
            if missing_response
                && boundary == ExchangeBoundary::ClientResponse
                && session
                    .metadata
                    .flags
                    .get("x-transmog-placeholder-response-body")
                    .is_some_and(|value| value == "true")
            {
                continue;
            }
            let version = if missing_head {
                None
            } else if boundary == ExchangeBoundary::ClientRequest {
                message.start_line.split_ascii_whitespace().last()
            } else {
                message.start_line.split_ascii_whitespace().next()
            };
            if let Some(version) = version {
                let flag = if boundary == ExchangeBoundary::ClientRequest {
                    "x-transmog-original-request-protocol"
                } else {
                    "x-transmog-original-response-protocol"
                };
                let version = session
                    .metadata
                    .flags
                    .get(flag)
                    .filter(|value| {
                        matches!(
                            value.as_str(),
                            "HTTP/1.0"
                                | "HTTP/1.1"
                                | "HTTP/2"
                                | "HTTP/2.0"
                                | "HTTP/3"
                                | "HTTP/3.0"
                                | "unavailable"
                        )
                    })
                    .map_or(version, String::as_str);
                if version != "unavailable" {
                    snapshot.performance.protocols.push(
                        transmog_core::performance::ProtocolObservation {
                            boundary: crate::inspector::boundary(boundary),
                            version: version.into(),
                            reason: (boundary == ExchangeBoundary::ClientResponse).then(|| {
                                if let Some(reason) = session
                                    .metadata
                                    .flags
                                    .get("x-transmog-original-connect-response-reason")
                                {
                                    return reason.clone();
                                }
                                message
                                    .start_line
                                    .splitn(3, ' ')
                                    .nth(2)
                                    .unwrap_or("")
                                    .to_owned()
                            }),
                        },
                    );
                }
            }
            head_bytes = head_bytes.saturating_add(message.raw_head.len());
            if head_bytes > limits.max_index_bytes {
                return Err(invalid("Saved trace headers exceed the viewer index limit"));
            }
            if !missing_head
                && (generated_connect_headers.is_empty()
                    || boundary != ExchangeBoundary::ClientResponse)
            {
                let mut raw = std::mem::take(&mut message.raw_head);
                while raw.last().is_some_and(|byte| matches!(byte, b'\r' | b'\n')) {
                    raw.pop();
                }
                raw_blocks.push(raw);
            }
            let has_connect_diagnostic = boundary == ExchangeBoundary::ClientResponse
                && message.body.wire_bytes != 0
                && matches!(
                    fiddler_connect,
                    Some(saz_transport::FiddlerConnect::Established)
                );
            if has_connect_diagnostic {
                let diagnostic = saz_transport::read_connect_diagnostic(
                    &mut archive,
                    &message.body,
                    result.unbounded,
                    || canceled.load(Ordering::Acquire),
                );
                if canceled.load(Ordering::Acquire) {
                    return Err(unavailable("Trace import canceled"));
                }
                let diagnostic = diagnostic.unwrap_or_else(|_| {
                    let note = "Fiddler CONNECT diagnostic could not be read from the archive.";
                    if result.issues.len() < 512 {
                        result
                            .issues
                            .push(format!("Session {}: {note}", session.source_id));
                    } else {
                        omitted_body_issues += 1;
                    }
                    note.into()
                });
                head_bytes = head_bytes.saturating_add(diagnostic.len());
                if head_bytes > limits.max_index_bytes {
                    return Err(invalid(
                        "Saved trace diagnostics exceed the viewer index limit",
                    ));
                }
                diagnostics.push(diagnostic);
            }
            // Validate partial members before publishing a lazy body. A valid
            // final chunk only proves the end of the stored prefix.
            let prefix = message.body.stored_prefix_bytes.is_some();
            let unframed_bytes = if message.body.chunked {
                0
            } else {
                message.body.wire_bytes
            };
            let (observed, mut trailers, readable) = if has_connect_diagnostic {
                (0, None, true)
            } else if prefix || message.body.chunked && !message.body.dropped {
                let cancel = || canceled.load(Ordering::Acquire);
                let checked = if prefix {
                    archive.copy_retained_prefix_with_trailers(
                        &message.body,
                        &mut std::io::sink(),
                        cancel,
                    )
                } else {
                    archive.copy_body_with_trailers(&message.body, &mut std::io::sink(), cancel)
                };
                match checked {
                    Ok((bytes, trailers)) => {
                        (bytes, message.body.chunked.then_some(trailers), true)
                    }
                    Err(_) if canceled.load(Ordering::Acquire) => {
                        return Err(unavailable("Trace import canceled"));
                    }
                    Err(_) => {
                        if result.issues.len() < 512 {
                            result.issues.push(format!(
                                "Session {}: body framing or checksum unavailable",
                                session.source_id
                            ));
                        } else {
                            omitted_body_issues += 1;
                        }
                        (unframed_bytes, None, false)
                    }
                }
            } else {
                (unframed_bytes, None, !message.body.dropped)
            };
            if let Some(evidence) = &evidence {
                let fields = if boundary == ExchangeBoundary::ClientRequest {
                    &evidence.request_trailers
                } else {
                    &evidence.response_trailers
                };
                if !fields.is_empty() {
                    trailers = Some(native_headers(fields.clone())?);
                }
            }
            let complete = readable && (has_connect_diagnostic || !message.body.dropped);
            if let Some(trailers) = &trailers {
                charge_trailers(&mut head_bytes, trailers, limits.max_index_bytes)?;
            }
            snapshot.bodies.push(BodySnapshot {
                boundary,
                observed_bytes: observed,
                retained_prefix: bytes::Bytes::new(),
                truncated: !complete,
                trailers,
            });
            let mut body_headers = message.headers;
            if missing_head {
                body_headers = HeaderBlock::default();
            } else if !message.body.transfer_codings.is_empty() {
                // Framing is removed by the archive reader. The rest of the
                // compression stack can use the existing body representation.
                let identity_only = {
                    let mut encodings = body_headers.values("content-encoding");
                    encodings
                        .next()
                        .is_some_and(|value| value.eq_ignore_ascii_case(b"identity"))
                        && encodings.next().is_none()
                };
                if identity_only {
                    body_headers.remove_all("content-encoding");
                }
                body_headers.remove_all("transfer-encoding");
                body_headers.push(
                    HeaderField::try_new(
                        "Content-Encoding",
                        message.body.transfer_codings.join(", "),
                    )
                    .expect("known coding tokens"),
                );
            }
            let storage_response = response_head.map(|mut head| {
                head.headers = body_headers.clone();
                head
            });
            result.bodies.push(ImportedBody {
                id,
                boundary,
                headers: body_headers,
                response: storage_response,
                observed,
                complete,
                source: if has_connect_diagnostic || !readable {
                    Arc::new(EmptySavedBody)
                } else {
                    Arc::new(SazBodySource::new(
                        archive.clone(),
                        message.body,
                        Some(observed),
                    ))
                },
            });
        }
        if let Some(evidence) = &evidence {
            snapshot.performance.merge_recorded(&evidence.performance);
            if saved.as_ref().is_some_and(|entry| {
                entry
                    .source
                    .diagnostics
                    .iter()
                    .any(|note| note == crate::composer_response::PREPARED_REQUEST_NOTE)
            }) {
                crate::composer_response::mark_prepared_request(&mut snapshot);
            }
        }
        if request
            .as_ref()
            .is_some_and(|request| request.method == "CONNECT")
            && session.metadata.blind_tunnel()
            && !matches!(
                fiddler_connect,
                Some(saz_transport::FiddlerConnect::DnsFailed)
            )
            && !snapshot
                .performance
                .transports
                .iter()
                .any(|transport| transport.tunnel_destination.is_some())
        {
            let number = |name| {
                session
                    .metadata
                    .tunnel_info
                    .get(name)
                    .and_then(|value| value.replace(',', "").parse::<u64>().ok())
            };
            snapshot.performance.transports.push(
                transmog_core::performance::TransportObservation {
                    leg: "upstream".into(),
                    connection_id: format!("saz-{}-tunnel", session.source_id),
                    tunnel_destination: saz_tunnel_destination(
                        result.unbounded,
                        request
                            .as_ref()
                            .map(|request| request.target.authority.as_str()),
                    )?,
                    bytes_read: number("BytesIngress"),
                    bytes_written: number("BytesEgress"),
                    ..Default::default()
                },
            );
        }
        let breakpoint_effects = session.metadata.breakpoint_preview_effects();
        let fiddler_parent = session.metadata.fiddler_connect_session();
        let mut metrics = std::mem::take(&mut session.metadata.metrics);
        let omitted_metrics = !result.unbounded
            && bound_saz_evidence(
                &mut metrics,
                MAX_SAVED_SAZ_METRICS,
                MAX_SAVED_SAZ_METRIC_BYTES,
            )
            || session.metadata.metrics_truncated;
        let mut saz_source = if evidence.is_none() {
            session
                .source_id
                .parse::<u64>()
                .ok()
                .map(|number| SazSource {
                    session: Some(number),
                    connect_session: session.metadata.archive_connect_session(),
                    client_pipe_reused: session.metadata.pipe_reuse("client"),
                    server_pipe_reused: session.metadata.pipe_reuse("upstream"),
                    blind_connect: request
                        .as_ref()
                        .filter(|head| head.method == "CONNECT")
                        .and_then(|_| {
                            if session.metadata.blind_tunnel() {
                                Some(true)
                            } else if session.metadata.decrypting_tunnel() {
                                Some(false)
                            } else {
                                None
                            }
                        }),
                    ..SazSource::default()
                })
        } else {
            (!metrics.is_empty()).then(|| SazSource {
                metrics_only: true,
                ..SazSource::default()
            })
        };
        if let Some(source) = &mut saz_source {
            source.metrics = metrics;
        }
        let original_saz_number = session
            .metadata
            .flag(transmog_saz::ORIGINAL_SAZ_SESSION_FLAG, 20)
            .and_then(|number| number.parse::<u64>().ok())
            .or_else(|| saz_source.as_ref().and_then(|source| source.session));
        let annotations = if result.unbounded {
            session.metadata.annotations_with_limit(usize::MAX)
        } else {
            session.metadata.annotations()
        };
        let mut timings = session.metadata.timers;
        let omitted_timers = !result.unbounded
            && bound_saz_evidence(
                &mut timings,
                MAX_SAVED_TIMERS - usize::from(fiddler_parent.is_some()),
                usize::MAX,
            );
        if let Some(parent) = fiddler_parent {
            timings.insert(
                transmog_saz::FIDDLER_CONNECT_SESSION_EVIDENCE.into(),
                parent.to_string(),
            );
        }
        let mut entry = if let Some(mut saved) = saved {
            let source = source_namespace(trace_id, &saved.source.trace_id);
            let Some(source_metadata) = result.sources.get(&source) else {
                return Err(invalid("SAZ entry refers to missing source metadata"));
            };
            // An extended copy of an imported flat response keeps its original head.
            let original_flat_response = source_metadata.has_flat_response()
                && session
                    .metadata
                    .flags
                    .get("x-transmog-original-response-headers")
                    .is_some_and(|value| value == "true")
                && evidence
                    .as_ref()
                    .is_some_and(|evidence| evidence.response_headers.is_some());
            saved.source.trace_id = source;
            saved.source.saz_response_flattened = saz_response_projected && !original_flat_response;
            if saved
                .source
                .saz_source
                .as_ref()
                .is_none_or(|source| source.metrics.is_empty())
                && let Some(xml) = saz_source
            {
                head_bytes = head_bytes.saturating_add(
                    xml.metrics
                        .iter()
                        .map(|(name, value)| name.len() + value.len())
                        .sum::<usize>(),
                );
                if head_bytes > limits.max_index_bytes {
                    return Err(invalid(
                        "Saved trace metadata exceeds the viewer index limit",
                    ));
                }
                if let Some(source) = &mut saved.source.saz_source {
                    source.metrics = xml.metrics;
                } else {
                    saved.source.saz_source = Some(xml);
                }
                if omitted_metrics {
                    diagnostics.push("Some SAZ metrics exceeded the saved evidence limits.".into());
                }
            }
            saved.source
        } else {
            if omitted_metrics || omitted_timers {
                diagnostics
                    .push("Some SAZ timers or metrics exceeded the saved evidence limits.".into());
            }
            head_bytes = head_bytes.saturating_add(
                timings
                    .iter()
                    .chain(saz_source.iter().flat_map(|source| source.metrics.iter()))
                    .map(|(name, value)| name.len() + value.len())
                    .sum::<usize>(),
            );
            if head_bytes > limits.max_index_bytes {
                return Err(invalid(
                    "Saved trace metadata exceeds the viewer index limit",
                ));
            }
            let raw_headers = (evidence.is_none()
                && !session
                    .metadata
                    .flags
                    .keys()
                    .any(|name| name.starts_with("x-transmog-original-"))
                && !raw_blocks.is_empty())
            .then(|| SazRawHeaders::from_blocks(&raw_blocks));
            if let Some(headers) = &raw_headers {
                head_bytes = head_bytes.saturating_add(
                    headers
                        .stored_len()
                        .saturating_sub(raw_blocks.iter().map(Vec::len).sum()),
                );
                if head_bytes > limits.max_index_bytes {
                    return Err(invalid("Saved trace headers exceed the viewer index limit"));
                }
            }
            TraceEntry {
                marker_anchor: None,
                started_authority: None,
                trace_id: trace_id.into(),
                original_number: if evidence.is_none() {
                    original_saz_number.map(|value| SourceRequestNumber {
                        version: 1,
                        value: value.to_string(),
                        provenance: "SAZ session number".into(),
                    })
                } else {
                    None
                },
                saz_source,
                original_id: evidence
                    .as_ref()
                    .and_then(|evidence| evidence.native_exchange_id.clone())
                    .unwrap_or(session.source_id),
                raw_headers,
                timings,
                protocol_known: snapshot
                    .performance
                    .protocols
                    .iter()
                    .any(|item| item.boundary == "client-request"),
                target_known: request.is_some(),
                request_head_gaps: RequestHeadGaps::default(),
                request_body_utf8: false,
                response_body_utf8: false,
                saz_response_flattened: saz_response_projected,
                request_ended_before_breakpoints: false,
                breakpoint_effects: BreakpointPreviewEffects::default(),
                client_ip: None,
                diagnostics: Vec::new(),
            }
        };
        entry.client_ip = recorded_client_ip;
        for mut note in diagnostics {
            if !result.unbounded {
                if entry.diagnostics.len() >= MAX_SAVED_DIAGNOSTICS {
                    break;
                }
                note.truncate(note.floor_char_boundary(MAX_SAVED_EVIDENCE_VALUE_BYTES));
            }
            if !entry.diagnostics.contains(&note) {
                entry.diagnostics.push(note);
            }
        }
        entry.request_head_gaps = RequestHeadGaps {
            method: session
                .metadata
                .flags
                .get("x-transmog-missing-request-method")
                .is_some_and(|value| value == "true"),
            headers: session
                .metadata
                .flags
                .get("x-transmog-missing-request-headers")
                .is_some_and(|value| value == "true"),
        };
        if !annotations.is_empty() {
            let source = entry.saz_source.get_or_insert_with(|| SazSource {
                metrics_only: true,
                ..SazSource::default()
            });
            for (name, value) in annotations {
                if let std::collections::btree_map::Entry::Vacant(field) =
                    source.annotations.entry(name)
                {
                    head_bytes = head_bytes.saturating_add(
                        serde_json::to_vec(&(field.key(), &value))
                            .map_err(|_| invalid("Invalid SAZ annotations"))?
                            .len(),
                    );
                    if head_bytes > limits.max_index_bytes {
                        return Err(invalid(
                            "Saved trace metadata exceeds the viewer index limit",
                        ));
                    }
                    field.insert(value);
                }
            }
        }
        if snapshot.stream.is_some() {
            let source = entry.saz_source.get_or_insert_with(|| SazSource {
                metrics_only: true,
                ..SazSource::default()
            });
            source.websocket_omitted = websocket_omitted;
            source.websocket_history_unavailable = websocket_history_unavailable;
            source.websocket_archive_evidence = true;
        }
        entry.request_body_utf8 = session
            .metadata
            .flags
            .get("x-transmog-request-body-utf8")
            .is_some_and(|value| value == "true");
        entry.response_body_utf8 = session
            .metadata
            .flags
            .get("x-transmog-response-body-utf8")
            .is_some_and(|value| value == "true");
        entry.saz_response_flattened |= session
            .metadata
            .flags
            .get("x-transmog-saz-response-flattened")
            .is_some_and(|value| value == "true");
        entry.request_ended_before_breakpoints = session
            .metadata
            .flags
            .get("x-transmog-request-ended-before-breakpoints")
            .is_some_and(|value| value == "true");
        entry.breakpoint_effects = breakpoint_effects;
        result.entries.insert(format!("{:032x}", id.0), entry);
        snapshot.request_number = request_order.get(&position).copied().unwrap_or_default();
        result.sessions.push(snapshot);
    }
    if omitted_body_issues > 0 {
        result.notes.push(format!(
            "{omitted_body_issues} additional saved body, CONNECT diagnostic, or WebSocket history issues omitted."
        ));
    }
    // SAZ messages are held in memory. Unlike native lazy stream references,
    // they count toward the workspace's combined index budget.
    result.index_bytes = head_bytes.saturating_add(websocket_bytes);
    let orders = result
        .sessions
        .iter()
        .map(|session| session.request_number)
        .collect::<HashSet<_>>();
    if !orders.contains(&0) && orders.len() == result.sessions.len() {
        result
            .sessions
            .sort_by_key(|session| session.request_number);
    }
    Ok(result)
}

fn charge_saz_transport_index(
    budget: &mut usize,
    transports: &[transmog_core::performance::TransportObservation],
    limit: usize,
) -> Result<(), AppError> {
    let encoded = serde_json::to_vec(transports)
        .map_err(|_| invalid("Invalid SAZ transport metadata"))?
        .len();
    // A connection may repeat across sessions. Charge its full cost here because
    // each observation is retained and distinct contexts consume the save index.
    let mut context_bytes = 0_usize;
    for transport in transports {
        let bytes = transmog_capture::connection_context_index_bytes(transport)
            .map_err(|_| invalid("Invalid SAZ connection context"))?;
        context_bytes = context_bytes.saturating_add(bytes);
    }
    *budget = budget.saturating_add(encoded.saturating_mul(2).max(context_bytes));
    if *budget > limit {
        return Err(invalid(
            "Saved trace transport metadata exceeds the viewer index limit",
        ));
    }
    Ok(())
}

fn saz_tunnel_destination(
    local: bool,
    destination: Option<&str>,
) -> Result<Option<String>, AppError> {
    if !local
        && destination.is_some_and(|value| {
            value.len() > transmog_core::performance::MAX_TUNNEL_DESTINATION_BYTES
        })
    {
        return Err(invalid(
            "The saved CONNECT destination exceeds its 1,024-byte limit",
        ));
    }
    Ok(destination.map(str::to_owned))
}

fn generated_connection_outcomes(
    sessions: &[transmog_saz::ArchiveSession],
    local: bool,
) -> BTreeMap<String, Option<transmog_core::performance::TransportOutcome>> {
    use transmog_core::performance::TransportOutcome;
    let mut outcomes = BTreeMap::new();
    for session in sessions {
        if session
            .metadata
            .flags
            .get("x-transmog-connection-context")
            .is_none_or(|value| value != "true")
        {
            continue;
        }
        let Some(id) = session
            .metadata
            .flags
            .get("x-transmog-server-connection-id")
            .filter(|id| !id.is_empty() && (local || id.len() <= 128))
        else {
            continue;
        };
        let Some(response) = &session.response else {
            continue;
        };
        let outcome = match response
            .start_line
            .splitn(3, ' ')
            .skip(1)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["200", "Connection Established"] => TransportOutcome::Connected,
            ["502", "Transmog - DNS Lookup Failed"] => TransportOutcome::DnsFailed,
            ["502", "Transmog - Connection Failed"] => TransportOutcome::TcpFailed,
            ["502", "Transmog - TLS Handshake Failed"] => TransportOutcome::TlsFailed,
            ["502", "Transmog - Connection Rejected"] => TransportOutcome::PolicyRejected,
            _ => continue,
        };
        let previous = outcomes.entry(id.clone()).or_insert(Some(outcome));
        if *previous != Some(outcome) {
            *previous = None;
        }
    }
    outcomes
}

pub(crate) const OBSERVED_CLIENT_IP_KIND: &str = "observed-client-ip";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeMessageAdmission {
    version: u8,
    client_body_length: Option<u64>,
    upstream_response_ended_at_headers: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeBreakpointLocalResponse {
    version: u8,
    status: u16,
    headers: Vec<CapturedHeader>,
    #[serde(default)]
    body_length: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the archived observations are independent"
)]
struct NativeBreakpointPreviewEvidence {
    version: u8,
    request_head_gaps: RequestHeadGaps,
    #[serde(default)]
    request_body_utf8: bool,
    #[serde(default)]
    response_body_utf8: bool,
    saz_response_flattened: bool,
    #[serde(default)]
    request_ended_before_breakpoints: bool,
    #[serde(default)]
    extended_websocket_handshake: bool,
}

#[derive(Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "retained capture facts are independent"
)]
struct NativeSession {
    started_authority: Option<String>,
    response_effects: Vec<transmog_core::intercept::HookEffect>,
    source_order: Option<u64>,
    stream: Option<transmog_core::stream::StreamState>,
    stream_history: transmog_core::stream::StreamHistory,
    provenance: Option<SavedEntry>,
    breakpoint_preview: Option<NativeBreakpointPreviewEvidence>,
    breakpoint_effects: BreakpointPreviewEffects,
    breakpoint_request_body: BreakpointRequestBodyEvidence,
    request_ended_before_breakpoints: bool,
    performance_bytes: usize,
    performance: transmog_core::performance::PerformanceEvidence,
    route_selection: Option<(Arc<str>, Arc<str>)>,
    route_attempts: Vec<transmog_core::observe::ObservedRouteAttempt>,
    client: Option<SocketAddr>,
    listener: Option<SocketAddr>,
    explicit_client_ip: Option<IpAddr>,
    client_body_length: Option<u64>,
    upstream_response_ended_at_headers: bool,
    caller: ClientIdentity,
    started: Option<SystemTime>,
    requests: Vec<ObservedRequestHead>,
    responses: Vec<ObservedResponseHead>,
    breakpoint_local_response: Option<ObservedBreakpointLocalResponse>,
    bodies: BTreeMap<String, NativeBody>,
    completed: bool,
    failed: bool,
    failure: Option<(String, String)>,
    loss: u64,
    sequence: u64,
    diagnostics: Vec<String>,
}
#[derive(Default)]
struct NativeBody {
    representation: Option<Value>,
    pieces: Vec<NativeBodyPiece>,
    observed: u64,
    retained: u64,
    incomplete: bool,
    framing_complete: bool,
    body_completed: bool,
    trailers: Option<HeaderBlock>,
}

#[allow(clippy::too_many_lines)]
fn import_native(
    reader: &SourceReader,
    prefix: u64,
    trace_id: &str,
    limits: ImportLimits,
    canceled: &AtomicBool,
    progress: &dyn Fn(u64, u64),
    password: Option<&transmog_capture::CapturePassword>,
) -> Result<ImportData, AppError> {
    let max_bytes = reader.length();
    let mut capture = CaptureReader::with_password(
        reader.clone(),
        CaptureLimits {
            max_file_bytes: max_bytes,
            ..match limits {
                ImportLimits::Local => CaptureLimits::format_maximum(),
                ImportLimits::Restricted => CaptureLimits::default(),
            }
        },
        password,
    )
    .map_err(AppError::from)?;
    let mut rows: BTreeMap<u128, NativeSession> = BTreeMap::new();
    let mut appearance = Vec::new();
    let mut context = Value::Null;
    let mut markers = Vec::new();
    let mut global_loss = Vec::new();
    let mut sources = BTreeMap::new();
    let mut source_keys = HashMap::new();
    let mut budget = NativeIndex {
        used: 0,
        limit: limits.index(),
    };
    let mut saz_evidence = NativeSazEvidenceBudget::new(budget.limit);
    let mut certificates = HashSet::new();
    while let Some(frame) = capture
        .read_next_indexed()
        .map_err(|_| invalid("The native capture contains a corrupt or oversized frame"))?
    {
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        validate_native_scope(&frame.record)?;
        if frame.record.exchange_id == 0 {
            if let CaptureRecordKind::Loss {
                first_missing_sequence,
                count,
                reason,
            } = &frame.record.kind
            {
                let payload = serde_json::json!({"firstMissingSequence":first_missing_sequence.to_string(),"count":count.to_string(),"reason":reason});
                charge_native_index(&mut budget, json_heap_bytes(&payload))?;
                global_loss.push(payload);
                progress(capture.valid_bytes(), max_bytes);
                continue;
            }
            if let CaptureRecordKind::Unknown { kind, payload } = frame.record.kind {
                // CaptureReader bounds the transient dictionaries. Hydrated DER
                // retained in session performance is charged separately below.
                if matches!(kind.as_str(), "connection-context" | "public-certificate") {
                    progress(capture.valid_bytes(), max_bytes);
                    continue;
                }
                let bytes = serde_json::to_vec(&payload)
                    .map_err(|_| invalid("Invalid trace metadata"))?
                    .len();
                budget.used = budget
                    .used
                    .saturating_add(bytes)
                    .saturating_add(json_heap_bytes(&payload));
                if budget.used > budget.limit {
                    return Err(invalid("Trace source metadata exceeds its index limit"));
                }
                if kind == transmog_capture::support::MARKER_KIND {
                    if markers.len() >= transmog_capture::support::MAX_MARKERS {
                        return Err(invalid("Incident marker count exceeds 256"));
                    }
                    let marker = transmog_capture::support::parse_marker(payload)
                        .map_err(|e| invalid(&e.to_string()))?;
                    markers.push(
                        serde_json::to_value(marker)
                            .map_err(|_| invalid("Invalid incident marker"))?,
                    );
                } else if kind == "trace-metadata" {
                    context = payload;
                } else if kind == "circular-retention" {
                    if let Some(context) = context.as_object_mut() {
                        context.insert("circularRetention".into(), payload);
                    }
                } else if kind == "trace-source" {
                    let original_key = payload["id"]
                        .as_str()
                        .ok_or_else(|| invalid("Missing source identity"))?
                        .to_owned();
                    let source = saved_source(payload, trace_id, limits.sessions())?;
                    source_keys.insert(source.id.clone(), original_key);
                    if sources.len() >= limits.sessions()
                        || sources.insert(source.id.clone(), source).is_some()
                    {
                        return Err(invalid(
                            "Saved trace contains duplicate or excessive sources",
                        ));
                    }
                }
            }
            progress(capture.valid_bytes(), max_bytes);
            continue;
        }
        let row = match rows.entry(frame.record.exchange_id) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                appearance.push(*entry.key());
                // Even an empty exchange retains a row, snapshot and provenance.
                charge_native_index(
                    &mut budget,
                    std::mem::size_of::<NativeSession>()
                        + std::mem::size_of::<SessionSnapshot>()
                        + std::mem::size_of::<TraceEntry>(),
                )?;
                entry.insert(NativeSession::default())
            }
        };
        row.sequence = row.sequence.max(frame.record.sequence);
        apply_native_frame(
            row,
            frame,
            reader,
            &mut budget,
            &mut saz_evidence,
            &mut certificates,
        )?;
        if rows.len() > limits.sessions() || budget.used > budget.limit {
            return Err(invalid(
                "Native trace metadata exceeds the viewer index limit",
            ));
        }
        progress(capture.valid_bytes(), max_bytes);
    }
    let native_loss = Arc::new(global_loss.clone());
    if !global_loss.is_empty() {
        if context.is_null() {
            context = serde_json::json!({});
        }
        let target = context
            .as_object_mut()
            .ok_or_else(|| invalid("Capture-wide loss requires object metadata"))?;
        let loss = target
            .entry("globalLoss")
            .or_insert_with(|| serde_json::json!([]));
        loss.as_array_mut()
            .ok_or_else(|| invalid("Invalid capture-wide loss metadata"))?
            .extend(global_loss);
    }
    if !markers.is_empty() {
        if !context.is_object() {
            if !context.is_null() {
                return Err(invalid("Incident capture context must be an object"));
            }
            context = serde_json::json!({});
        }
        let existing = context
            .as_object_mut()
            .unwrap()
            .entry("incidentMarkers")
            .or_insert_with(|| serde_json::json!([]));
        existing
            .as_array_mut()
            .ok_or_else(|| invalid("Invalid incident marker metadata"))?
            .extend(markers);
    }
    transmog_capture::support::validate_context(&context).map_err(|e| invalid(&e.to_string()))?;
    let mut result = ImportData {
        unbounded: limits == ImportLimits::Local,
        sealed_native: capture.sealed(),
        netlog_evidence: None,
        netlog_import_slot: None,
        source_keys,
        artifact: None,
        format: "native",
        native_loss,
        stream_index_bytes: rows
            .values()
            .map(|row| row.stream_history.retained_bytes)
            .sum(),
        sources: BTreeMap::new(),
        index_bytes: 0,
        sessions: Vec::new(),
        bodies: Vec::new(),
        entries: HashMap::new(),
        context,
        notes: vec![],
        issues: Vec::new(),
    };
    result.sources = sources;
    if capture.truncated_tail() {
        result.notes.push(
            "Recovered the valid prefix of an interrupted file. The original file is unchanged."
                .into(),
        );
    }
    if !capture.sealed() {
        result
            .notes
            .push("The source did not have a complete, consistent seal.".into());
    }
    let explicit_order = rows
        .values()
        .filter_map(|row| row.source_order)
        .collect::<HashSet<_>>();
    if explicit_order.len() == rows.len() && rows.values().all(|row| row.source_order.is_some()) {
        appearance.sort_by_key(|id| rows[id].source_order);
    } else {
        result.notes.push("Request order follows first surviving exchange appearance in this file; it does not establish complete original sequencing.".into());
    }
    let mut saz_publication = NativeSazEvidenceBudget::new(budget.limit - budget.used);
    for (position, original) in appearance.into_iter().enumerate() {
        let mut row = rows.remove(&original).expect("indexed exchange");
        if let Some(provenance) = &mut row.provenance {
            saz_publication.retain(&mut provenance.source);
        }
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        let id = ExchangeId(u128::from(prefix) << 64 | (position as u128 + 1));
        append_native(&mut result, reader, trace_id, id, original, row)?;
    }
    result.index_bytes =
        (budget.limit - saz_publication.remaining).saturating_add(result.stream_index_bytes);
    if saz_evidence.omitted_raw_headers || saz_publication.omitted_raw_headers {
        result.notes.push("Some original SAZ header text exceeded the viewer index limit. Structured message headers remain available.".into());
    }
    if saz_evidence.omitted_metrics || saz_publication.omitted_metrics {
        result
            .notes
            .push("Some optional SAZ metrics exceeded the viewer index limit.".into());
    }
    if saz_evidence.omitted_annotations || saz_publication.omitted_annotations {
        result
            .notes
            .push("Some SAZ annotations exceeded the viewer index limit.".into());
    }
    Ok(result)
}

fn validate_native_scope(record: &transmog_capture::CaptureRecord) -> Result<(), AppError> {
    let global = match &record.kind {
        CaptureRecordKind::Seal { .. } => Some(true),
        CaptureRecordKind::Loss { .. } => None, // Both capture-wide and per-exchange loss are valid.
        CaptureRecordKind::Unknown { kind, .. } => match kind.as_str() {
            "incident-marker" | "trace-metadata" | "trace-source" | "circular-retention"
            | "public-certificate" | "connection-context" => Some(true),
            "body-representation"
            | "body-completed"
            | "entry-provenance"
            | "request-order"
            | BREAKPOINT_LOCAL_RESPONSE_KIND
            | BREAKPOINT_PREVIEW_EFFECTS_KIND
            | BREAKPOINT_PREVIEW_EVIDENCE_KIND
            | MESSAGE_ADMISSION_KIND
            | OBSERVED_CLIENT_IP_KIND => Some(false),
            _ => None, // Future extensions can belong to either scope.
        },
        _ => Some(false),
    };
    if global.is_some_and(|global| global != (record.exchange_id == 0)) {
        return Err(invalid("Saved native record has an invalid exchange scope"));
    }
    Ok(())
}

struct NativeSazEvidenceBudget {
    remaining: usize,
    omitted_raw_headers: bool,
    omitted_metrics: bool,
    omitted_annotations: bool,
}

impl NativeSazEvidenceBudget {
    fn new(limit: usize) -> Self {
        Self {
            remaining: limit,
            omitted_raw_headers: false,
            omitted_metrics: false,
            omitted_annotations: false,
        }
    }

    fn retain(&mut self, source: &mut TraceEntry) {
        if let Some(saz) = &mut source.saz_source {
            for (fields, omitted) in [
                (&mut saz.metrics, &mut self.omitted_metrics),
                (&mut saz.annotations, &mut self.omitted_annotations),
            ] {
                let bytes = fields
                    .iter()
                    .map(|(name, value)| {
                        name.len() + value.len() + std::mem::size_of::<(String, String)>()
                    })
                    .sum::<usize>();
                if let Some(remaining) = self.remaining.checked_sub(bytes) {
                    self.remaining = remaining;
                } else {
                    fields.clear();
                    *omitted = true;
                }
            }
        }
        let bytes = source
            .raw_headers
            .as_ref()
            .map_or(0, SazRawHeaders::stored_len);
        if let Some(remaining) = self.remaining.checked_sub(bytes) {
            self.remaining = remaining;
        } else {
            source.raw_headers = None;
            self.omitted_raw_headers = true;
        }
    }
}

fn read_native_provenance(
    mut payload: Value,
    budget: &mut NativeIndex,
    saz_evidence: &mut NativeSazEvidenceBudget,
) -> Result<SavedEntry, AppError> {
    // Charge optional evidence by its retained size. JSON escaping is temporary,
    // and structured heads and other required fields take priority at publication.
    let raw = payload
        .pointer_mut("/source/rawHeaders")
        .map(std::mem::take);
    let (metrics, annotations) = payload
        .pointer_mut("/source/sazSource")
        .and_then(Value::as_object_mut)
        .map_or((None, None), |source| {
            (source.remove("metrics"), source.remove("annotations"))
        });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|_| invalid("Invalid entry provenance"))?
        .len();
    let invalid_provenance = |_| invalid("Invalid saved entry provenance");
    let mut saved: SavedEntry = serde_json::from_value(payload).map_err(invalid_provenance)?;
    if let Some(raw) = raw {
        saved.source.raw_headers = serde_json::from_value(raw).map_err(invalid_provenance)?;
    }
    if let Some(metrics) = metrics {
        saved
            .source
            .saz_source
            .as_mut()
            .expect("decoded SAZ source")
            .metrics = serde_json::from_value(metrics).map_err(invalid_provenance)?;
    }
    if let Some(annotations) = annotations {
        saved
            .source
            .saz_source
            .as_mut()
            .expect("decoded SAZ source")
            .annotations = serde_json::from_value(annotations).map_err(invalid_provenance)?;
    }
    if !saved.valid(budget.limit == usize::MAX) {
        return Err(invalid("Saved entry provenance exceeds its limits"));
    }
    charge_native_index(budget, bytes)?;
    saz_evidence.retain(&mut saved.source);
    Ok(saved)
}

#[allow(clippy::too_many_lines)]
fn apply_native_frame(
    row: &mut NativeSession,
    frame: transmog_capture::CaptureFrame,
    reader: &SourceReader,
    budget: &mut NativeIndex,
    saz_evidence: &mut NativeSazEvidenceBudget,
    certificates: &mut HashSet<String>,
) -> Result<(), AppError> {
    let old_diagnostics = row.diagnostics.len();
    let local = budget.limit == usize::MAX;
    let keep_diagnostic = local || old_diagnostics < MAX_SAVED_DIAGNOSTICS;
    row.request_ended_before_breakpoints |=
        transmog_capture::request_ended_before_breakpoints(&frame.record.kind);
    if row.breakpoint_request_body.observe(&frame.record.kind) {
        charge_native_index(budget, 64)?;
    }
    match frame.record.kind {
        CaptureRecordKind::StreamState(state) => {
            let old = row
                .stream
                .as_ref()
                .and_then(|state| state.reason.as_ref())
                .map_or(0, String::len);
            row.stream_history.retained_bytes = row
                .stream_history
                .retained_bytes
                .saturating_sub(old)
                .saturating_add(state.reason.as_ref().map_or(0, String::len));
            row.stream_history.observe_state(&state, false);
            row.stream = Some(state);
        }
        CaptureRecordKind::StreamMessage(message) => {
            if !matches!(message.sender.as_str(), "client" | "server")
                || !matches!(
                    message.kind.as_str(),
                    "text"
                        | "binary"
                        | "ping"
                        | "pong"
                        | "close"
                        | "event"
                        | "heartbeat"
                        | "fields"
                        | "unavailable"
                        | "incomplete"
                )
            {
                return Err(invalid("Invalid saved stream message metadata"));
            }
            row.stream_history.charge_message(&message);
            row.stream_history.retained_bytes =
                row.stream_history.retained_bytes.saturating_add(512);
            let source = frame.body.map(|_| {
                Arc::new(crate::trace_body::NativeStreamSource {
                    reader: reader.clone(),
                    codec: frame.codec,
                    exchange_id: frame.record.exchange_id,
                    sequence: frame.record.sequence,
                }) as Arc<dyn transmog_core::stream::StreamContentSource>
            });
            let history = &mut row.stream_history;
            history.observed = history.observed.saturating_add(1);
            if message.at_millis != 0 {
                history.last_activity = Some(message.at_millis);
            }
            if matches!(message.kind.as_str(), "unavailable" | "incomplete") {
                // Match live accounting: diagnostics are not application payload.
            } else if message.sender == "client" {
                history.client_bytes_known = true;
                history.client_bytes = history.client_bytes.saturating_add(message.byte_count);
            } else if message.sender == "server" {
                history.server_bytes_known = true;
                history.server_bytes = history.server_bytes.saturating_add(message.byte_count);
            }
            history
                .items
                .push_back(Arc::new(transmog_core::stream::StreamItem {
                    sequence: frame.record.sequence,
                    message,
                    source,
                }));
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == "stream-summary" => {
            let history = &mut row.stream_history;
            history.observed = payload["observed"].as_u64().unwrap_or(history.observed);
            history.evicted = payload["evicted"].as_u64().unwrap_or(history.evicted);
            if let Some(bytes) = payload["clientBytes"].as_u64() {
                history.client_bytes = bytes;
                history.client_bytes_known = true;
            }
            if let Some(bytes) = payload["serverBytes"].as_u64() {
                history.server_bytes = bytes;
                history.server_bytes_known = true;
            }
            history.opened_at = payload["openedAt"]
                .as_u64()
                .filter(|&millis| millis != 0)
                .or(history.opened_at);
            history.last_activity = payload["lastActivity"]
                .as_u64()
                .filter(|&millis| millis != 0)
                .or(history.last_activity);
            // Legacy openedAt is first observation, so it cannot establish a lifetime.
            history.established_at = payload["establishedAt"].as_u64().or(history.established_at);
            history.ended_at = payload["endedAt"].as_u64().or(history.ended_at);
            history.observed_until = payload["observedUntil"].as_u64().or(history.observed_until);
            history.elapsed_millis = payload["elapsedMillis"].as_u64().or(history.elapsed_millis);
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == "body-representation" => {
            let boundary = parse_boundary(payload["boundary"].as_str().unwrap_or_default())?;
            let bytes = serde_json::to_vec(&payload)
                .map_err(|_| invalid("Invalid body representation"))?
                .len();
            if budget.limit != usize::MAX && bytes > 16 * 1024 {
                return Err(invalid("Body representation exceeds its limit"));
            }
            charge_native_index(budget, bytes.saturating_add(json_heap_bytes(&payload)))?;
            let body = row
                .bodies
                .entry(crate::inspector::boundary(boundary))
                .or_default();
            if body.representation.is_some()
                || !payload["contentCodings"].is_array()
                || payload["contentCodings"].as_array().is_some_and(|codings| {
                    (budget.limit != usize::MAX
                        && codings.len() > transmog_capture::MAX_SAVED_BODY_CONTENT_CODINGS)
                        || codings.iter().any(|value| !value.is_string())
                })
                || payload["observedBytes"].as_u64().is_none()
                || payload["complete"].as_bool().is_none()
                || payload["retainedBytes"].as_u64().is_none()
            {
                return Err(invalid("Invalid or repeated saved body representation"));
            }
            body.representation = Some(payload);
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == "body-completed" => {
            let boundary = parse_boundary(payload["boundary"].as_str().unwrap_or_default())?;
            row.bodies
                .entry(crate::inspector::boundary(boundary))
                .or_default()
                .body_completed = true;
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == "entry-provenance" => {
            if row.provenance.is_some() {
                return Err(invalid(
                    "Saved entry provenance exceeds its limits or is repeated",
                ));
            }
            row.provenance = Some(read_native_provenance(payload, budget, saz_evidence)?);
        }
        CaptureRecordKind::Unknown { kind, payload }
            if kind == BREAKPOINT_PREVIEW_EVIDENCE_KIND =>
        {
            let evidence: NativeBreakpointPreviewEvidence = serde_json::from_value(payload)
                .map_err(|_| invalid("Invalid breakpoint preview evidence"))?;
            if evidence.version != 1 || row.breakpoint_preview.replace(evidence).is_some() {
                return Err(invalid("Invalid or repeated breakpoint preview evidence"));
            }
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == BREAKPOINT_PREVIEW_EFFECTS_KIND => {
            let effects = BreakpointPreviewEffects::from_payload(&payload)
                .ok_or_else(|| invalid("Invalid breakpoint hook preview evidence"))?;
            row.breakpoint_effects.merge(effects);
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == "request-order" => {
            let order = payload["ordinal"]
                .as_str()
                .filter(|value| {
                    value.len() <= 20 && value.bytes().all(|byte| byte.is_ascii_digit())
                })
                .and_then(|value| value.parse::<u64>().ok());
            if payload["version"].as_u64() != Some(1)
                || order.is_none_or(|value| value == 0)
                || row.source_order.is_some()
            {
                return Err(invalid("Invalid or repeated saved request order"));
            }
            row.source_order = order;
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == OBSERVED_CLIENT_IP_KIND => {
            let ip = payload["ip"]
                .as_str()
                .and_then(|ip| ip.parse::<IpAddr>().ok())
                .filter(|ip| !ip.is_unspecified());
            if payload["version"].as_u64() != Some(1)
                || ip.is_none()
                || row.explicit_client_ip.is_some()
            {
                return Err(invalid("Invalid or repeated observed client IP"));
            }
            row.explicit_client_ip = ip;
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == MESSAGE_ADMISSION_KIND => {
            let admission: NativeMessageAdmission = serde_json::from_value(payload)
                .map_err(|_| invalid("Invalid message admission evidence"))?;
            if admission.version != 1
                || (admission.client_body_length.is_some() && row.client_body_length.is_some())
                || (admission.upstream_response_ended_at_headers
                    && row.upstream_response_ended_at_headers)
                || (admission.client_body_length.is_none()
                    && !admission.upstream_response_ended_at_headers)
            {
                return Err(invalid("Invalid or repeated message admission evidence"));
            }
            row.client_body_length = admission.client_body_length.or(row.client_body_length);
            row.upstream_response_ended_at_headers |= admission.upstream_response_ended_at_headers;
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == BREAKPOINT_LOCAL_RESPONSE_KIND => {
            let evidence: NativeBreakpointLocalResponse = serde_json::from_value(payload)
                .map_err(|_| invalid("Invalid breakpoint local response evidence"))?;
            if evidence.version != 1
                || !(200..=599).contains(&evidence.status)
                || (budget.limit != usize::MAX && evidence.headers.len() > 1024)
                || row.breakpoint_local_response.is_some()
            {
                return Err(invalid(
                    "Invalid or repeated breakpoint local response evidence",
                ));
            }
            let headers = native_headers(evidence.headers)?;
            charge_native_headers(budget, &headers)?;
            row.breakpoint_local_response = Some(ObservedBreakpointLocalResponse {
                head: ResponseHead {
                    status: evidence.status,
                    headers,
                    source_version: HttpLegVersion::Http1,
                },
                body_length: evidence.body_length,
            });
        }
        CaptureRecordKind::Performance(evidence) => {
            if !evidence.valid_for_capture(budget.limit == usize::MAX) {
                return Err(invalid(
                    "Saved performance evidence exceeds its limits or has invalid fields",
                ));
            }
            // DER is intentionally excluded from serde and shared across rows.
            // It survives the reader in certificate Arcs, so charge each digest
            // once per import, in addition to the expanded per-row metadata.
            for tls in evidence
                .transports
                .iter()
                .filter_map(|transport| transport.tls.as_ref())
            {
                for certificate in tls.server_chain.iter().chain(&tls.client_chain) {
                    if certificates.insert(certificate.sha256.clone()) {
                        charge_native_index(budget, certificate.der.len())?;
                    }
                }
            }
            row.performance.merge_recorded(&evidence);
            let bytes = serde_json::to_vec(&row.performance)
                .map_err(|_| invalid("Invalid saved performance evidence"))?
                .len();
            budget.used = budget
                .used
                .saturating_sub(row.performance_bytes)
                .saturating_add(bytes);
            row.performance_bytes = bytes;
        }
        CaptureRecordKind::ExchangeStarted {
            client_addr,
            client_identity,
            listener_addr,
            authority,
            started_unix_nanos,
        } => {
            if let ClientIdentity::LocalProcess {
                name: Some(name), ..
            } = &client_identity
            {
                charge_native_index(budget, name.len())?;
            }
            row.client = client_addr.parse().ok();
            row.listener = listener_addr.parse().ok();
            row.caller = client_identity;
            charge_native_index(budget, authority.len())?;
            row.started_authority = Some(authority);
            row.started = u64::try_from(started_unix_nanos)
                .ok()
                .and_then(|nanos| SystemTime::UNIX_EPOCH.checked_add(Duration::from_nanos(nanos)));
        }
        CaptureRecordKind::RequestHead {
            boundary,
            method,
            target,
            headers,
        } => {
            if !matches!(
                boundary,
                ExchangeBoundary::ClientRequest | ExchangeBoundary::UpstreamRequest
            ) {
                return Err(invalid("Saved request head has a response boundary"));
            }
            let head = if let Some(target) = transmog_saz::recorded_asterisk_target(
                &method,
                &target,
                row.started_authority.as_deref(),
            ) {
                RequestHead {
                    method,
                    target,
                    headers: native_headers(headers)?,
                    source_version: HttpLegVersion::Http1,
                }
            } else {
                archive_request(&method, &target, headers)?
            };
            let target = &head.target;
            let target_bytes = target.scheme.len()
                + target.authority.len()
                + target.host.len()
                + target.path.len()
                + target.query.as_ref().map_or(0, String::len);
            // The catalog keeps the observed head, terminal head and original
            // target; body descriptors also retain copies of the headers.
            charge_native_index(
                budget,
                target_bytes
                    .saturating_mul(3)
                    .saturating_add(head.method.len().saturating_mul(2)),
            )?;
            charge_native_headers(budget, &head.headers)?;
            row.requests.retain(|request| request.boundary != boundary);
            row.requests.push(ObservedRequestHead { boundary, head });
        }
        CaptureRecordKind::ResponseHead {
            boundary,
            status,
            headers,
        } => {
            if !matches!(
                boundary,
                ExchangeBoundary::ClientResponse | ExchangeBoundary::UpstreamResponse
            ) || !(100..=999).contains(&status)
            {
                return Err(invalid(
                    "Saved response head has an invalid boundary or status",
                ));
            }
            let headers = native_headers(headers)?;
            charge_native_headers(budget, &headers)?;
            let head = ResponseHead {
                status,
                headers,
                source_version: HttpLegVersion::Http1,
            };
            row.responses
                .retain(|response| response.boundary != boundary);
            row.responses.push(ObservedResponseHead {
                boundary,
                head,
                ended_at_headers: false,
            });
        }
        CaptureRecordKind::BodySegment {
            boundary,
            byte_count,
            bytes,
            truncated,
        } => {
            let body = row
                .bodies
                .entry(crate::inspector::boundary(boundary))
                .or_default();
            if body.body_completed {
                return Err(invalid("Body data appears after its completion marker"));
            }
            // Samples are prefixes of individual segments. After omitted bytes,
            // later samples must not be exposed as adjacent bytes of one body.
            // A lost observer event may itself contain body bytes. Its size
            // is unknown, so later samples cannot extend a known prefix either.
            let contiguous = row.loss == 0 && body.retained == body.observed;
            body.observed = body
                .observed
                .checked_add(byte_count as u64)
                .ok_or_else(|| invalid("Saved body byte count overflows its limit"))?;
            let captured = frame
                .body
                .map_or_else(|| bytes.as_ref().map_or(0, Vec::len), |index| index.bytes);
            if captured > byte_count {
                return Err(invalid("Saved body retains more bytes than were observed"));
            }
            body.incomplete |= truncated || captured != byte_count;
            if captured > 0 && contiguous {
                body.retained = body
                    .retained
                    .checked_add(captured as u64)
                    .ok_or_else(|| invalid("Saved body retained size overflows its limit"))?;
                body.pieces.push(NativeBodyPiece {
                    body_offset: body.retained - captured as u64,
                    bytes: captured as u64,
                    codec: frame.codec,
                });
                budget.used = budget
                    .used
                    .saturating_add(std::mem::size_of::<NativeBodyPiece>());
            }
        }
        CaptureRecordKind::Completed => row.completed = true,
        CaptureRecordKind::Failed { category, message } => {
            row.failed = true;
            budget.used = budget.used.saturating_add(category.len() + message.len());
            if keep_diagnostic {
                let mut diagnostic = format!("Saved failure ({category}): {message}");
                if !local && diagnostic.len() > MAX_SAVED_EVIDENCE_VALUE_BYTES {
                    let suffix = "… (full explanation retained in failure metadata)";
                    let mut end = MAX_SAVED_EVIDENCE_VALUE_BYTES - suffix.len();
                    while !diagnostic.is_char_boundary(end) {
                        end -= 1;
                    }
                    diagnostic.truncate(end);
                    diagnostic.push_str(suffix);
                }
                row.diagnostics.push(diagnostic);
            }
            row.failure = Some((category, message));
        }
        CaptureRecordKind::Trailers { boundary, headers } => {
            let trailers = native_headers(headers)?;
            charge_trailers(&mut budget.used, &trailers, budget.limit)?;
            row.bodies
                .entry(crate::inspector::boundary(boundary))
                .or_default()
                .trailers = Some(trailers);
        }
        CaptureRecordKind::HookEffect {
            hook_id,
            hook_name,
            phase,
            action,
            changed,
            chain_position,
            response_snapshot,
            effect_sequence,
            header_edit,
            body_edit,
            script_report,
        } => {
            if (header_edit.is_some()
                || response_snapshot.is_some()
                || body_edit.is_some()
                || script_report.is_some())
                && (effect_sequence == 0
                    || hook_id.len() > 512
                    || hook_name.len() > 512
                    || chain_position > 16_384
                    || row.response_effects.len() >= 4_096
                    || row
                        .response_effects
                        .last()
                        .is_some_and(|previous| previous.sequence >= effect_sequence))
            {
                return Err(invalid(
                    "Saved hook identity or execution sequence is invalid",
                ));
            }
            if let Some(report) = script_report {
                use transmog_core::intercept::{
                    HookEffect, HookEffectAction, HookPhase, InterceptorId, InterceptorIdentity,
                };
                let phase = match phase.as_str() {
                    "request-head" => HookPhase::RequestHead,
                    "request-body" => HookPhase::RequestBody,
                    "response-head" => HookPhase::ResponseHead,
                    "response-body" => HookPhase::ResponseBody,
                    "completed" => HookPhase::Completed,
                    "failed" => HookPhase::Failed,
                    _ => return Err(invalid("Saved script phase is invalid")),
                };
                if action != "script-report"
                    || changed
                    || header_edit.is_some()
                    || body_edit.is_some()
                    || response_snapshot.is_some()
                    || !report.diagnostics.is_empty()
                    || report.execution.is_some()
                    || !report.logs.is_empty()
                    || report.exception.is_some()
                    || report.details_omitted
                    || report.annotations.len() > 16
                    || report.annotations.iter().any(|a| {
                        a.note.is_empty()
                            || a.note.len() > 2048
                            || a.tags.len() > 8
                            || a.tags.iter().any(|t| {
                                t.is_empty() || t.len() > 64 || t.chars().any(char::is_control)
                            })
                    })
                {
                    return Err(invalid("Saved script annotations are invalid"));
                }
                budget.used = budget.used.saturating_add(
                    serde_json::to_vec(&report)
                        .map_err(|_| invalid("Invalid script annotations"))?
                        .len()
                        + hook_id.len()
                        + hook_name.len(),
                );
                row.response_effects.push(HookEffect {
                    sequence: effect_sequence,
                    interceptor: InterceptorIdentity {
                        id: InterceptorId::new(hook_id.clone()),
                        name: hook_name.clone().into(),
                        chain_position,
                    },
                    phase,
                    action: HookEffectAction::ScriptReport(report),
                    changed: false,
                });
            }
            if let Some(report) = body_edit {
                use transmog_core::intercept::{
                    HookEffect, HookEffectAction, HookPhase, InterceptorId, InterceptorIdentity,
                };
                let body_limit = if hook_id == transmog_session::INTERACTIVE_CONTROL_HOOK_ID {
                    crate::breakpoints::DESKTOP_BODY_LIMIT
                } else {
                    1024 * 1024
                };
                if phase != "response-body"
                    || action != "body-edit"
                    || header_edit.is_some()
                    || response_snapshot.is_some()
                    || ![
                        "applied",
                        "not-found",
                        "unchanged",
                        "count-mismatch",
                        "invalid-text",
                        "invalid-encoding",
                        "partial-response",
                        "input-limit",
                        "output-limit",
                    ]
                    .contains(&report.outcome.as_str())
                    || report.matches.is_some_and(|v| v > 1024 * 1024)
                    || report.replacements > 1024 * 1024
                    || [report.before_bytes, report.after_bytes]
                        .into_iter()
                        .flatten()
                        .any(|v| v > body_limit)
                    || [&report.before_sha256, &report.after_sha256]
                        .into_iter()
                        .flatten()
                        .any(|h| h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Err(invalid("Saved body-edit evidence is invalid"));
                }
                budget.used = budget
                    .used
                    .saturating_add(hook_id.len() + hook_name.len() + 512);
                row.response_effects.push(HookEffect {
                    sequence: effect_sequence,
                    interceptor: InterceptorIdentity {
                        id: InterceptorId::new(hook_id.clone()),
                        name: hook_name.clone().into(),
                        chain_position,
                    },
                    phase: HookPhase::ResponseBody,
                    action: HookEffectAction::BodyEdit(*report),
                    changed,
                });
            }
            if let Some(edit) = header_edit {
                use transmog_core::intercept::{
                    HeaderEditSnapshot, HookEffect, HookPhase, InterceptorId, InterceptorIdentity,
                };
                let (expected_phase, expected_action, headers) = match &edit {
                    HeaderEditSnapshot::Request(changes) => {
                        ("request-head", "replace-request-head", &changes.headers)
                    }
                    HeaderEditSnapshot::Response(changes) => {
                        ("response-head", "replace-response-head", &changes.headers)
                    }
                };
                let names = headers
                    .added
                    .iter()
                    .chain(&headers.removed)
                    .chain(&headers.changed)
                    .collect::<Vec<_>>();
                if (phase != expected_phase && phase != expected_phase.replace("-head", "-body"))
                    || action != expected_action
                    || response_snapshot.is_some()
                    || names.len() > 768
                    || names.iter().any(|name| {
                        name.len() > 64 * 1024
                            || transmog_core::HeaderField::try_new(name.as_bytes(), Vec::new())
                                .is_err()
                    })
                {
                    return Err(invalid("Saved header-edit evidence is invalid"));
                }
                budget.used = budget.used.saturating_add(
                    hook_id.len()
                        + hook_name.len()
                        + names.iter().map(|name| name.len()).sum::<usize>()
                        + 128,
                );
                row.response_effects.push(HookEffect {
                    sequence: effect_sequence,
                    interceptor: InterceptorIdentity {
                        id: InterceptorId::new(hook_id.clone()),
                        name: hook_name.clone().into(),
                        chain_position,
                    },
                    phase: match phase.as_str() {
                        "request-head" => HookPhase::RequestHead,
                        "request-body" => HookPhase::RequestBody,
                        "response-body" => HookPhase::ResponseBody,
                        _ => HookPhase::ResponseHead,
                    },
                    action: edit.into_action(),
                    changed,
                });
            }
            if let Some(snapshot) = response_snapshot {
                use transmog_core::intercept::{
                    HookEffect, HookEffectAction, HookPhase, InterceptorId, InterceptorIdentity,
                };
                if action != "respond"
                    || phase != "request-head"
                    || !(200..600).contains(&snapshot.status)
                    || snapshot.sha256.len() != 64
                    || !snapshot.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                    || snapshot.content_codings.len() > 4
                    || snapshot.content_codings.iter().any(|s| {
                        s.len() > 32 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
                    || hook_id.len() > 512
                    || hook_name.len() > 512
                    || chain_position > 16_384
                    || row.response_effects.len() >= 4_096
                {
                    return Err(invalid("Saved local response snapshot metadata is invalid"));
                }
                budget.used = budget
                    .used
                    .saturating_add(hook_id.len() + hook_name.len() + 512);
                row.response_effects.push(HookEffect {
                    sequence: effect_sequence,
                    interceptor: InterceptorIdentity {
                        id: InterceptorId::new(hook_id),
                        name: hook_name.clone().into(),
                        chain_position,
                    },
                    phase: HookPhase::RequestHead,
                    action: HookEffectAction::Respond {
                        status: snapshot.status,
                        body_frames: 0,
                        body_bytes: usize::try_from(snapshot.body_bytes).unwrap_or(usize::MAX),
                        snapshot: Some(snapshot),
                    },
                    changed,
                });
            }
            if keep_diagnostic {
                row.diagnostics.push(format!(
                    "Saved hook {hook_name} / {phase}: {action} (changed: {changed})"
                ));
            }
        }
        CaptureRecordKind::RouteSelected { policy_id, reason } => {
            if keep_diagnostic {
                row.diagnostics
                    .push(format!("Saved route {policy_id}: {reason}"));
            }
            let previous = row.route_selection.as_ref().map_or(0, |(policy, reason)| {
                policy.len().saturating_add(reason.len())
            });
            budget.used = budget.used.saturating_sub(previous);
            charge_native_index(budget, policy_id.len().saturating_add(reason.len()))?;
            row.route_selection = Some((policy_id.into(), reason.into()));
        }
        CaptureRecordKind::RouteAttempt { protocol, outcome } => {
            let version = match protocol.as_str() {
                "Http1" | "HTTP/1.0" | "HTTP/1.1" => Some(HttpLegVersion::Http1),
                "Http2" | "HTTP/2" | "HTTP/2.0" => Some(HttpLegVersion::Http2),
                "Http3" | "HTTP/3" | "HTTP/3.0" => Some(HttpLegVersion::Http3),
                _ => None,
            };
            if budget.limit == usize::MAX
                && let Some(protocol) = version
            {
                use transmog_core::observe::ObservedRouteAttempt;
                charge_native_index(
                    budget,
                    outcome
                        .len()
                        .saturating_add(std::mem::size_of::<ObservedRouteAttempt>()),
                )?;
                row.route_attempts.push(ObservedRouteAttempt {
                    protocol,
                    outcome: outcome.into(),
                });
            } else if keep_diagnostic {
                row.diagnostics
                    .push(format!("Saved upstream attempt {protocol}: {outcome}"));
            }
        }
        CaptureRecordKind::Loss { count, .. } => row.loss = row.loss.saturating_add(count),
        _ => {}
    }
    for value in row.diagnostics.iter_mut().skip(old_diagnostics) {
        if !local {
            *value = value.chars().take(2048).collect();
        }
        budget.used = budget.used.saturating_add(value.len());
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn append_native(
    result: &mut ImportData,
    reader: &SourceReader,
    trace_id: &str,
    id: ExchangeId,
    original: u128,
    mut row: NativeSession,
) -> Result<(), AppError> {
    let protocol_known = row
        .performance
        .protocols
        .iter()
        .any(|item| item.boundary == "client-request");
    let ingress = row
        .performance
        .protocols
        .iter()
        .find(|item| item.boundary == "client-request")
        .map_or(HttpLegVersion::Http1, |item| {
            if item.version.starts_with("HTTP/2") {
                HttpLegVersion::Http2
            } else if item.version.starts_with("HTTP/3") {
                HttpLegVersion::Http3
            } else {
                HttpLegVersion::Http1
            }
        });
    if !protocol_known
        && !row.route_selection.as_ref().is_some_and(|(policy, _)| {
            policy.as_ref() == crate::composer_response::COMPOSER_DIRECT_ROUTE
        })
        && !result
            .notes
            .iter()
            .any(|note| note.starts_with("Some native entries"))
    {
        result.notes.push("Some native entries predate timing and protocol retention; unavailable fields are left blank.".into());
    }
    // Restore before cloning the selected heads into the terminal snapshot.
    for observed in &mut row.requests {
        restore_native_version(
            &row.performance,
            observed.boundary,
            &mut observed.head.source_version,
        );
    }
    for observed in &mut row.responses {
        restore_native_version(
            &row.performance,
            observed.boundary,
            &mut observed.head.source_version,
        );
    }
    let request = row
        .requests
        .iter()
        .find(|head| head.boundary == ExchangeBoundary::ClientRequest)
        .or_else(|| row.requests.first())
        .map(|head| head.head.clone());
    let response = row
        .responses
        .iter()
        .find(|head| head.boundary == ExchangeBoundary::ClientResponse)
        .or_else(|| row.responses.last())
        .map(|head| head.head.clone());
    let target = request
        .as_ref()
        .map_or_else(unknown_target, |head| head.target.clone());
    let mut metadata = metadata(
        id,
        target,
        row.client
            .unwrap_or_else(|| "127.0.0.1:0".parse().expect("constant peer")),
        row.caller,
        ingress,
        row.started.unwrap_or(SystemTime::UNIX_EPOCH),
    );
    // Admission can precede the first observed head in an interrupted recording.
    Arc::make_mut(&mut metadata).client_body_length = row.client_body_length;
    if let Some(listener) = row.listener {
        Arc::make_mut(&mut metadata).listener_addr = listener;
    }
    if row
        .breakpoint_preview
        .as_ref()
        .is_some_and(|evidence| evidence.extended_websocket_handshake)
        && request.as_ref().is_some_and(|head| {
            head.method == "CONNECT"
                && matches!(
                    head.source_version,
                    HttpLegVersion::Http2 | HttpLegVersion::Http3
                )
        })
    {
        Arc::make_mut(&mut metadata).websocket_requested = true;
    }
    if row.upstream_response_ended_at_headers {
        let head = row
            .responses
            .iter_mut()
            .find(|head| head.boundary == ExchangeBoundary::UpstreamResponse)
            .ok_or_else(|| invalid("Message admission evidence lacks an upstream response"))?;
        head.ended_at_headers = true;
    }
    let mut snapshot = empty_snapshot(metadata, request.clone(), response.clone(), None);
    snapshot.hook_effects = row.response_effects;
    snapshot.stream = row.stream;
    snapshot.stream_history = row.stream_history;
    snapshot.request_heads = row.requests;
    snapshot.response_heads = row.responses;
    snapshot.breakpoint_local_response = row.breakpoint_local_response;
    snapshot.sequence_loss = row.loss;
    snapshot.last_sequence = row.sequence;
    snapshot.terminal_at = row
        .performance
        .points
        .iter()
        .find(|point| {
            point.milestone == transmog_core::performance::Milestone::ExchangeDone
                && point.unix_millis > 0
        })
        .and_then(|point| {
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(point.unix_millis))
        });
    if snapshot.terminal_at.is_none() {
        snapshot.terminal_at = row
            .provenance
            .as_ref()
            .and_then(|saved| saved.terminal_unix_millis)
            .filter(|millis| *millis > 0)
            .and_then(|millis| SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(millis)));
    }
    snapshot.performance = row.performance;
    snapshot.route_selection = row.route_selection;
    snapshot.route_attempts = row.route_attempts;
    if !row.completed || row.failed {
        snapshot.terminal = Some(saved_failure(
            snapshot.metadata.clone(),
            row.failure.as_ref().map(|failure| failure.0.as_str()),
            row.failure.as_ref().map(|failure| failure.1.as_str()),
        ));
    }
    if row.completed
        && !row.failed
        && response.is_none()
        && row
            .provenance
            .as_ref()
            .is_some_and(|saved| saved.source.followed_browser_redirect())
    {
        // The browser completed a local redirect without recording a network response.
        snapshot.terminal = Some(SessionTerminal::BrowserLocalRedirect);
    }
    let completion = row
        .provenance
        .as_ref()
        .and_then(|saved| saved.source.timings.get("NetLog completion"))
        .map(String::as_str);
    if row.completed
        && !row.failed
        && response.is_none()
        && matches!(
            completion,
            Some(
                crate::netlog_evidence::CACHED_RESPONSE
                    | crate::netlog_evidence::CACHED_REDIRECT
                    | crate::netlog_evidence::ENDED_WITHOUT_HEAD
            )
        )
    {
        snapshot.terminal = Some(SessionTerminal::BrowserResponse {
            cached: completion != Some(crate::netlog_evidence::ENDED_WITHOUT_HEAD),
        });
    }
    let incomplete_stream = !row.completed && !row.failed
        || row
            .failure
            .as_ref()
            .is_some_and(|(category, _)| category == "incomplete");
    if incomplete_stream && completion == Some(crate::netlog_evidence::END_MISSING) {
        snapshot.terminal = None;
    }
    if incomplete_stream
        && snapshot
            .stream
            .as_ref()
            .is_some_and(|stream| stream.status.is_active())
    {
        // An absent terminal or explicit save boundary is not an observed HTTP failure.
        // Preserve this distinction when an open capture is saved again.
        snapshot.terminal = None;
    }
    finish_native_stream(&mut snapshot, row.completed, row.failed, incomplete_stream);
    // A completed empty body often has no segment record. Preserve that
    // case, but do not manufacture a complete empty body when a declared
    // entity was omitted from the saved file.
    for (boundary, headers, bodyless) in snapshot
        .request_heads
        .iter()
        .map(|head| (head.boundary, &head.head.headers, false))
        .chain(snapshot.response_heads.iter().map(|head| {
            (
                head.boundary,
                &head.head.headers,
                snapshot.request_heads.iter().any(|request| {
                    request.boundary
                        == if head.boundary == ExchangeBoundary::ClientResponse {
                            ExchangeBoundary::ClientRequest
                        } else {
                            ExchangeBoundary::UpstreamRequest
                        }
                        && (request.head.method == "HEAD"
                            || request.head.method == "CONNECT"
                                && (200..300).contains(&head.head.status))
                }) || (100..200).contains(&head.head.status)
                    || [204, 205, 304].contains(&head.head.status),
            )
        }))
    {
        let body = row
            .bodies
            .entry(crate::inspector::boundary(boundary))
            .or_default();
        if body.representation.is_some() {
            continue;
        }
        if bodyless {
            // The head proves an empty entity only. Unexpected bytes need
            // independent completion evidence, regardless of Content-Length.
            body.framing_complete = body.observed == 0;
            continue;
        }
        // Transfer coding overrides Content-Length. Only a completion event
        // proves the end of a chunked body, including its terminal chunk.
        if headers
            .iter()
            .any(|field| field.name_eq("transfer-encoding"))
        {
            continue;
        }
        // Only decimal digits and HTTP field whitespace are valid here.
        // Integer parsing alone also accepts a leading plus sign.
        let mut lengths = headers.values("content-length").peekable();
        let declared = lengths.peek().is_some();
        body.framing_complete = declared
            && lengths.all(|value| {
                std::str::from_utf8(value).is_ok_and(|text| {
                    let digits = text.trim_matches([' ', '\t']);
                    digits.as_bytes().iter().all(u8::is_ascii_digit)
                        && digits.parse::<u64>() == Ok(body.observed)
                })
            });
        body.incomplete |= declared && !body.framing_complete;
    }
    for (name, body) in row.bodies {
        let boundary = parse_boundary(&name)?;
        let mut response_head = snapshot
            .response_heads
            .iter()
            .find(|head| head.boundary == boundary)
            .map(|head| head.head.clone());
        let mut headers = response_head
            .as_ref()
            .map(|head| head.headers.clone())
            .or_else(|| {
                snapshot
                    .request_heads
                    .iter()
                    .find(|head| head.boundary == boundary)
                    .map(|head| head.head.headers.clone())
            })
            .unwrap_or_default();
        let observed = body
            .representation
            .as_ref()
            .and_then(|rep| rep["observedBytes"].as_u64())
            .unwrap_or(body.observed);
        if let Some(representation) = &body.representation {
            headers.remove_all("content-encoding");
            headers.remove_all("transfer-encoding");
            headers.remove_all("content-type");
            headers.remove_all("content-length");
            if let Some(media) = representation["mediaType"].as_str() {
                let content_type = representation["charset"].as_str().map_or_else(
                    || media.into(),
                    |charset| format!("{media}; charset={charset}"),
                );
                headers.push(
                    HeaderField::try_new("Content-Type", content_type)
                        .map_err(|_| invalid("Invalid saved body content type"))?,
                );
            }
            if let Some(codings) = representation["contentCodings"].as_array() {
                for coding in codings {
                    headers.push(
                        HeaderField::try_new(
                            "Content-Encoding",
                            coding
                                .as_str()
                                .ok_or_else(|| invalid("Invalid saved body coding"))?,
                        )
                        .map_err(|_| invalid("Invalid saved body coding"))?,
                    );
                }
            }
            headers.push(
                HeaderField::try_new("Content-Length", body.retained.to_string())
                    .expect("decimal length"),
            );
            if let Some(response) = &mut response_head {
                response.headers = headers.clone();
            }
        }
        // Saved boundary completeness is independent of the exchange's later outcome.
        let finished = body.representation.as_ref().map_or(
            row.completed && !row.failed || body.framing_complete || body.body_completed,
            |representation| {
                representation["complete"].as_bool() == Some(true)
                    && representation["retainedBytes"].as_u64() == Some(body.retained)
            },
        );
        // Admission measures raw client bytes. A decoded or edited copy can differ in size.
        let size_mismatch = boundary == ExchangeBoundary::ClientRequest
            && body.representation.is_none()
            && row
                .client_body_length
                .is_some_and(|length| length != body.observed);
        let complete = finished && !body.incomplete && !size_mismatch && row.loss == 0;
        snapshot.bodies.push(BodySnapshot {
            boundary,
            observed_bytes: observed,
            retained_prefix: bytes::Bytes::new(),
            truncated: !complete,
            trailers: body.trailers,
        });
        result.bodies.push(ImportedBody {
            id,
            boundary,
            headers,
            response: response_head,
            source: Arc::new(NativeBodySource {
                reader: reader.clone(),
                pieces: Arc::from(body.pieces),
                bytes: body.retained,
            }),
            observed,
            complete,
        });
    }
    let mut entry = if let Some(mut saved) = row.provenance {
        let source = source_namespace(trace_id, &saved.source.trace_id);
        if !result.sources.contains_key(&source) {
            return Err(invalid("Saved entry refers to missing source metadata"));
        }
        saved.source.trace_id = source;
        saved.source
    } else {
        TraceEntry {
            marker_anchor: None,
            started_authority: None,
            trace_id: trace_id.into(),
            original_id: format!("{original:032x}"),
            original_number: None,
            saz_source: None,
            raw_headers: None,
            timings: BTreeMap::new(),
            protocol_known,
            target_known: request.is_some(),
            request_head_gaps: RequestHeadGaps::default(),
            request_body_utf8: false,
            response_body_utf8: false,
            saz_response_flattened: false,
            request_ended_before_breakpoints: false,
            breakpoint_effects: BreakpointPreviewEffects::default(),
            client_ip: None,
            diagnostics: row.diagnostics,
        }
    };
    entry.started_authority = row
        .started_authority
        .filter(|authority| *authority != snapshot.metadata.original_target.as_target().authority)
        .map(String::into_boxed_str);
    entry.client_ip = row
        .client
        .and_then(recorded_socket_ip)
        .or(row.explicit_client_ip);
    entry.request_ended_before_breakpoints = row.request_ended_before_breakpoints;
    entry.breakpoint_effects = row.breakpoint_effects;
    entry.breakpoint_effects.request_body_changed |= row.breakpoint_request_body.changed();
    if let Some(evidence) = row.breakpoint_preview {
        entry.request_head_gaps = evidence.request_head_gaps;
        entry.request_body_utf8 = evidence.request_body_utf8;
        entry.response_body_utf8 = evidence.response_body_utf8;
        entry.saz_response_flattened = evidence.saz_response_flattened;
        entry.request_ended_before_breakpoints |= evidence.request_ended_before_breakpoints;
    }
    result.entries.insert(format!("{:032x}", id.0), entry);
    result.sessions.push(snapshot);
    Ok(())
}

#[derive(Default)]
struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn trace_metadata_bytes(source: &TraceMetadataView) -> Result<usize, serde_json::Error> {
    let mut bytes = ByteCount::default();
    serde_json::to_writer(&mut bytes, source)?;
    Ok(bytes.0.saturating_add(json_heap_bytes(&source.context)))
}

pub(crate) const TEXT_PAGE_BYTES: usize = 256 * 1024;

struct PreviewAllowance(usize);

impl std::io::Write for PreviewAllowance {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(buffer.len())
            .ok_or_else(|| std::io::Error::other("Capture metadata exceeds its preview size"))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Like the NetLog summary, keep this pair independent of the variable-size
// preview budget. The resolver cache alone can fill the entire first page.
fn netlog_preview_clock(constants: &Value) -> Option<Value> {
    let scalar = |value: &Value| {
        value.is_number()
            || value.as_str().is_some_and(|text| {
                text.len() <= 32 && text.parse::<f64>().is_ok_and(f64::is_finite)
            })
    };
    let date = &constants["clientInfo"]["numericDate"];
    let offset = &constants["timeTickOffset"];
    (scalar(date) && scalar(offset))
        .then(|| serde_json::json!({"clientInfo":{"numericDate":date},"timeTickOffset":offset}))
}

// Limit each variable-size diagnostic collection independently. The full
// summary stays in the capture and the event index can still find all sources.
fn netlog_summary_preview(summary: &Value) -> Option<Value> {
    let summary = summary.as_object()?;
    let mut preview = serde_json::Map::new();
    let mut shortened = false;
    for (name, value) in summary {
        if name == "requests"
            && serde_json::to_writer(
                &mut PreviewAllowance(crate::netlog_evidence::MAX_REQUEST_EVIDENCE_BYTES),
                value,
            )
            .is_err()
        {
            shortened = true;
            preview.insert("requestEvidencePaged".into(), true.into());
            continue;
        }
        if matches!(name.as_str(), "dns" | "connections")
            && let Some(rows) = value.as_array()
        {
            let mut allowance = PreviewAllowance(TEXT_PAGE_BYTES);
            let count = rows
                .iter()
                .take_while(|row| serde_json::to_writer(&mut allowance, row).is_ok())
                .count();
            if count < rows.len() {
                shortened = true;
                preview.insert(format!("{name}Total"), rows.len().into());
                preview.insert(name.clone(), Value::Array(rows[..count].to_vec()));
                continue;
            }
        }
        preview.insert(name.clone(), value.clone());
    }
    shortened.then_some(Value::Object(preview))
}

fn metadata_preview(context: &Value, notes: &mut Vec<String>) -> Option<Value> {
    let shortened = "Capture information is shortened in the preview.";
    let Some(source) = context.as_object() else {
        if serde_json::to_writer_pretty(&mut PreviewAllowance(TEXT_PAGE_BYTES), context).is_ok() {
            return None;
        }
        notes.push(shortened.into());
        return Some(Value::Null);
    };
    let mut remaining = TEXT_PAGE_BYTES;
    let mut omitted = false;
    // Prefer browser state used by the DNS, Connections and Browser tabs to
    // large numeric constant tables when both cannot fit in the preview.
    let state = source
        .iter()
        .find(|(key, _)| key.as_str() == "polledData")
        .filter(|_| source.contains_key("netlog"));
    let fields = state
        .into_iter()
        .chain(
            source
                .iter()
                .filter(|(key, _)| state.is_none() || key.as_str() != "polledData"),
        )
        .filter_map(|(key, value)| {
            if key == "netlog"
                && let Some(preview) = netlog_summary_preview(value)
            {
                omitted = true;
                return Some((key.clone(), preview));
            }
            if !matches!(
                key.as_str(),
                "netlog"
                    | "incidentMarkers"
                    | "markerReview"
                    | "partial"
                    | "archiveMember"
                    | "container"
                    | "fileFormat"
            ) {
                // Capture details pretty-prints these values. Count indentation as
                // well as payload bytes so compact nested arrays stay displayable.
                let mut allowance = PreviewAllowance(remaining);
                if serde_json::to_writer_pretty(&mut allowance, &(key, value)).is_err() {
                    omitted = true;
                    if key == "constants" && state.is_some() {
                        return netlog_preview_clock(value).map(|clock| (key.clone(), clock));
                    }
                    return None;
                }
                remaining = allowance.0;
            }
            Some((key.clone(), value.clone()))
        })
        .collect();
    if !omitted {
        return None;
    }
    notes.push(shortened.into());
    Some(Value::Object(fields))
}

// Serialized JSON can be much smaller than its retained Value tree. Charge
// vector capacity, map entries (including conservative node overhead), keys,
// and string buffers. Input nesting is bounded by serde_json's reader.
fn json_heap_bytes(value: &Value) -> usize {
    match value {
        Value::String(value) => value.capacity(),
        Value::Array(values) => values.iter().fold(
            values
                .capacity()
                .saturating_mul(std::mem::size_of::<Value>()),
            |total, value| total.saturating_add(json_heap_bytes(value)),
        ),
        Value::Object(values) => {
            // A one-entry BTreeMap still allocates a full node. Reserve the
            // first node separately, then allow for partially occupied nodes
            // and allocator overhead as the map grows.
            values.iter().fold(
                usize::from(!values.is_empty()) * 1024,
                |total, (key, value)| {
                    total
                        .saturating_add(
                            std::mem::size_of::<Value>() + std::mem::size_of::<String>() + 128,
                        )
                        .saturating_add(key.capacity())
                        .saturating_add(json_heap_bytes(value))
                },
            )
        }
        _ => 0,
    }
}

struct NativeIndex {
    used: usize,
    limit: usize,
}

fn charge_native_index(budget: &mut NativeIndex, bytes: usize) -> Result<(), AppError> {
    budget.used = budget.used.saturating_add(bytes);
    if budget.used > budget.limit {
        return Err(invalid(
            "Native trace metadata exceeds the viewer index limit",
        ));
    }
    Ok(())
}

fn charge_native_headers(budget: &mut NativeIndex, headers: &HeaderBlock) -> Result<(), AppError> {
    for field in headers.iter() {
        let bytes = std::mem::size_of::<HeaderField>()
            .saturating_add(field.name().len())
            .saturating_add(field.value().len());
        charge_native_index(budget, bytes.saturating_mul(4))?;
    }
    Ok(())
}

fn native_headers(headers: Vec<CapturedHeader>) -> Result<HeaderBlock, AppError> {
    Ok(HeaderBlock::from_fields(
        headers
            .into_iter()
            .map(|header| match header.value {
                Some(value) => HeaderField::from_recorded(header.name, value),
                None => HeaderField::from_redacted(header.name, header.original_value_bytes),
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid("Saved trace contains an invalid header"))?,
    ))
}

fn restore_native_version(
    performance: &transmog_core::performance::PerformanceEvidence,
    boundary: ExchangeBoundary,
    version: &mut HttpLegVersion,
) {
    if let Some(observed) = performance
        .protocols
        .iter()
        .find(|item| item.boundary == crate::inspector::boundary(boundary))
    {
        *version = match observed.version.as_str() {
            "HTTP/2" | "HTTP/2.0" => HttpLegVersion::Http2,
            "HTTP/3" | "HTTP/3.0" => HttpLegVersion::Http3,
            "HTTP/0.9" | "HTTP/1.0" | "HTTP/1.1" => HttpLegVersion::Http1,
            _ => return,
        };
    }
}

fn archive_request(
    method: &str,
    target: &str,
    headers: Vec<CapturedHeader>,
) -> Result<RequestHead, AppError> {
    // A recorded target is one field. Do not let the start-line parser
    // normalize trailing whitespace or split it into additional tokens.
    if target.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return Err(invalid("Saved trace contains an invalid request target"));
    }
    let headers = native_headers(headers)?;
    let message = transmog_saz::ArchiveMessage {
        start_line: format!("{method} {target} HTTP/1.1"),
        headers,
        pseudo_headers: BTreeMap::new(),
        raw_head: Vec::new(),
        body: transmog_saz::ArchiveBody {
            member: 0,
            offset: 0,
            wire_bytes: 0,
            chunked: false,
            transfer_codings: Vec::new(),
            unsupported_transfer: false,
            dropped: false,
            stored_prefix_bytes: None,
        },
    };
    message
        .request_head(&transmog_saz::ArchiveMetadata::default())
        .map_err(|_| invalid("Saved trace contains an invalid request target"))
}

pub(crate) fn recorded_socket_ip(address: SocketAddr) -> Option<IpAddr> {
    let ip = address.ip();
    // Older exports could record the ambiguous endpoint used when imports had no client address.
    (!ip.is_unspecified() && (ip != IpAddr::V4(Ipv4Addr::LOCALHOST) || address.port() != 0))
        .then_some(ip)
}

fn metadata(
    id: ExchangeId,
    target: Target,
    client: SocketAddr,
    caller: ClientIdentity,
    version: HttpLegVersion,
    started: SystemTime,
) -> Arc<ExchangeMetadata> {
    Arc::new(ExchangeMetadata::from_session_at(
        &SessionMetadata {
            session_id: SessionId(id.0),
            downstream_connection_id: ConnectionId(id.0),
            stream_id: StreamId(id.0),
            client_addr: client,
            client_identity: caller,
            proxy_addr: "127.0.0.1:0".parse().expect("constant listener"),
            ingress_version: version,
            egress_version: None,
        },
        target,
        started,
    ))
}
fn empty_snapshot(
    metadata: Arc<ExchangeMetadata>,
    request: Option<RequestHead>,
    response: Option<ResponseHead>,
    ended: Option<SystemTime>,
) -> SessionSnapshot {
    let terminal = if let (Some(request), Some(response)) = (&request, &response) {
        SessionTerminal::Completed(CompletedExchange {
            metadata: metadata.clone(),
            request_head: request.clone(),
            response_head: response.clone(),
        })
    } else {
        import_failure(metadata.clone())
    };
    SessionSnapshot {
        request_number: 0,
        imported: true,
        local_evidence: false,
        performance: transmog_core::performance::PerformanceEvidence::default(),
        exchange_id: metadata.exchange_id,
        metadata,
        last_sequence: 0,
        sequence_loss: 0,
        request_heads: request
            .into_iter()
            .map(|head| ObservedRequestHead {
                boundary: ExchangeBoundary::ClientRequest,
                head,
            })
            .collect(),
        response_heads: response
            .into_iter()
            .map(|head| ObservedResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                head,
                ended_at_headers: false,
            })
            .collect(),
        breakpoint_local_response: None,
        bodies: Vec::new(),
        initialization_diagnostics: Vec::new(),
        hook_effects: Vec::new(),
        route_selection: None,
        route_attempts: Vec::new(),
        terminal: Some(terminal),
        terminal_at: ended,
        websocket: None,
        stream: None,
        stream_history: transmog_core::stream::StreamHistory::default(),
    }
}
fn import_failure(metadata: Arc<ExchangeMetadata>) -> SessionTerminal {
    saved_failure(metadata, None, None)
}
fn finish_native_stream(
    snapshot: &mut SessionSnapshot,
    completed: bool,
    failed: bool,
    incomplete: bool,
) {
    use transmog_core::stream::{StreamProtocol, StreamStatus};
    let interrupted = matches!(&snapshot.terminal, Some(SessionTerminal::Failed(failure))
        if matches!(failure.kind, ExchangeFailureKind::Cancelled | ExchangeFailureKind::Shutdown));
    if let Some(stream) = &mut snapshot.stream
        && stream.status.is_active()
        && !incomplete
        && (stream.protocol == StreamProtocol::Sse && (completed || failed)
            || interrupted && failed)
    {
        stream.status = if interrupted {
            StreamStatus::Interrupted
        } else if failed {
            StreamStatus::Failed
        } else {
            StreamStatus::Closed
        };
        // HTTP completion ends SSE, but only its recorded terminal timestamp can date that end.
        // Missing timing remains unavailable rather than reusing Open or lastActivity.
        stream.at_millis = snapshot
            .terminal_at
            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
            .and_then(|duration| u64::try_from(duration.as_millis()).ok())
            .unwrap_or(0);
        snapshot.stream_history.observe_state(stream, false);
    }
}

fn saved_failure(
    metadata: Arc<ExchangeMetadata>,
    category: Option<&str>,
    message: Option<&str>,
) -> SessionTerminal {
    SessionTerminal::Failed(ExchangeFailure {
        metadata,
        stage: ExchangeStage::Terminal,
        kind: match category {
            Some("HookInitialization") => ExchangeFailureKind::HookInitialization,
            Some("HookTimedOut") => ExchangeFailureKind::HookTimedOut,
            Some("HookPanicked") => ExchangeFailureKind::HookPanicked,
            Some("HookAborted(Rejected)") => {
                ExchangeFailureKind::HookAborted(transmog_core::intercept::HookAbort::Rejected)
            }
            Some("HookAborted(Policy)") => ExchangeFailureKind::HookAborted(
                transmog_core::intercept::HookAbort::Policy(message.unwrap_or_default().into()),
            ),
            Some("Upstream") => ExchangeFailureKind::Upstream,
            Some("Route") => ExchangeFailureKind::Route,
            Some("Cancelled") => ExchangeFailureKind::Cancelled,
            Some("Shutdown") => ExchangeFailureKind::Shutdown,
            Some("RequestTranslation") => ExchangeFailureKind::RequestTranslation,
            Some("ResponseTranslation") => ExchangeFailureKind::ResponseTranslation,
            _ => ExchangeFailureKind::Body,
        },
        request_committed: false,
        response_committed: false,
        message: message
            .unwrap_or(transmog_capture::IMPORTED_INCOMPLETE_MESSAGE)
            .into(),
    })
}
fn unknown_target() -> Target {
    Target {
        scheme: String::new(),
        authority: String::new(),
        host: "Unknown target".into(),
        port: 0,
        path: String::new(),
        query: None,
    }
}
fn parse_boundary(value: &str) -> Result<ExchangeBoundary, AppError> {
    match value {
        "client-request" => Ok(ExchangeBoundary::ClientRequest),
        "upstream-request" => Ok(ExchangeBoundary::UpstreamRequest),
        "client-response" => Ok(ExchangeBoundary::ClientResponse),
        "upstream-response" => Ok(ExchangeBoundary::UpstreamResponse),
        _ => Err(invalid("Unknown saved body boundary")),
    }
}
fn timestamp(value: &str) -> Option<SystemTime> {
    let time =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()?;
    let nanos = time.unix_timestamp_nanos();
    let absolute = nanos.unsigned_abs();
    let duration = Duration::new(
        u64::try_from(absolute / 1_000_000_000).ok()?,
        u32::try_from(absolute % 1_000_000_000).ok()?,
    );
    if nanos < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(duration)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(duration)
    }
}
fn millis(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}
pub(crate) fn invalid(message: &str) -> AppError {
    AppError::new(ErrorCategory::InvalidInput, message, false)
}
fn bounded_source_notes(notes: impl Iterator<Item = String>) -> Vec<String> {
    let mut result = Vec::new();
    let mut omitted = 0_usize;
    for note in notes {
        if result.len() < 127 {
            result.push(note.chars().take(2048).collect());
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        result.push(format!("{omitted} additional source notes omitted; inspect individual entries for missing evidence."));
    }
    result
}
fn charge_trailers(
    budget: &mut usize,
    trailers: &HeaderBlock,
    limit: usize,
) -> Result<(), AppError> {
    for field in trailers.iter() {
        *budget = budget
            .saturating_add(64)
            .saturating_add(field.name().len())
            .saturating_add(field.value().len());
    }
    if *budget > limit {
        return Err(invalid(
            "Saved trace trailers exceed the viewer index limit",
        ));
    }
    Ok(())
}

fn unavailable(message: &str) -> AppError {
    AppError::new(ErrorCategory::Unavailable, message, true)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedEntry {
    source: TraceEntry,
    terminal_unix_millis: Option<u64>,
}
impl SavedEntry {
    fn valid(&self, local: bool) -> bool {
        let source = &self.source;
        source.trace_id.len() <= 256
            && source
                .marker_anchor
                .as_deref()
                .is_none_or(transmog_capture::support::valid_id)
            && source.original_number.as_ref().is_none_or(|number| {
                number.version == 1
                    && number.value.len() <= 20
                    && number.value.bytes().all(|byte| byte.is_ascii_digit())
                    && number.value.parse::<u64>().is_ok()
                    && !number.provenance.is_empty()
                    && number.provenance.len() <= 256
            })
            && source.original_id.len() <= 128
            && source
                .raw_headers
                .as_ref()
                .is_none_or(|raw| raw.valid(local))
            && (local
                || source.timings.len() <= MAX_SAVED_TIMERS
                    && source.timings.iter().all(|(name, value)| {
                        name.len() <= 256 && value.len() <= MAX_SAVED_EVIDENCE_VALUE_BYTES
                    }))
            && source.saz_source.as_ref().is_none_or(|saz| {
                saz.annotations.len() <= 6
                    && saz.annotations.iter().all(|(name, value)| {
                        name.starts_with("ui-")
                            && name.len() <= 32
                            && (local || value.len() <= 4096)
                    })
                    && (local
                        || saz.metrics.len() <= MAX_SAVED_SAZ_METRICS
                            && saz.metrics.iter().all(|(name, value)| {
                                name.len() <= MAX_SAVED_EVIDENCE_NAME_BYTES
                                    && value.len() <= MAX_SAVED_EVIDENCE_VALUE_BYTES
                            })
                            && saz
                                .metrics
                                .iter()
                                .map(|(name, value)| name.len() + value.len())
                                .sum::<usize>()
                                <= MAX_SAVED_SAZ_METRIC_BYTES)
            })
            && (local
                || source.diagnostics.len() <= MAX_SAVED_DIAGNOSTICS
                    && source
                        .diagnostics
                        .iter()
                        .all(|note| note.len() <= MAX_SAVED_EVIDENCE_VALUE_BYTES))
            && self
                .terminal_unix_millis
                .is_none_or(|millis| millis <= 253_402_300_799_999)
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedSource {
    id: String,
    name: String,
    format: String,
    path: PathBuf,
    sessions: usize,
    imported_at: u64,
    context: Value,
    notes: Vec<String>,
}
fn source_namespace(parent: &str, source: &str) -> String {
    format!(
        "{parent}-{:016x}",
        u64::from_le_bytes(
            Sha256::digest(source.as_bytes())[..8]
                .try_into()
                .expect("digest length")
        )
    )
}
fn saved_source(
    value: Value,
    parent: &str,
    max_sessions: usize,
) -> Result<TraceMetadataView, AppError> {
    let source: SavedSource =
        serde_json::from_value(value).map_err(|_| invalid("Invalid saved trace source"))?;
    if source.id.len() > 256
        || source.path.as_os_str().len() > 32768
        || (source.format != "netlog" && source.sessions > max_sessions)
        || (max_sessions != ImportLimits::Local.sessions()
            && (source.name.len() > 1024
                || source.notes.len() > 128
                || source.notes.iter().any(|note| note.len() > 8192)))
    {
        return Err(invalid("Saved source metadata exceeds its limits"));
    }
    transmog_capture::support::validate_context(&source.context)
        .map_err(|e| invalid(&e.to_string()))?;
    let format = match source.format.as_str() {
        "saz" => "saz",
        "har" => "har",
        "netlog" => "netlog",
        "native" => "native",
        "live" => "live",
        _ => return Err(invalid("Unknown saved source format")),
    };
    Ok(TraceMetadataView {
        context_truncated: false,
        id: source_namespace(parent, &source.id),
        name: source.name,
        format,
        path: source.path,
        sessions: source.sessions,
        imported_at: source.imported_at,
        context: source.context,
        notes: source.notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppConfig, Application, BodyStoreConfig, RequestCommandFormat, SessionQueryInput};
    use std::io::{Cursor, Write};
    use transmog_capture::{CaptureRecord, CaptureWriter};

    #[test]
    fn saved_source_note_limits_are_specific_to_restricted_imports() {
        let mut payload = serde_json::json!({
            "id":"key", "name":"Source", "format":"native", "path":"",
            "sessions":1, "importedAt":0, "context":null, "notes":[]
        });
        for notes in [vec!["a".to_owned(); 129], vec!["a".repeat(8193)]] {
            payload["notes"] = serde_json::json!(notes);
            assert!(
                saved_source(
                    payload.clone(),
                    "trace",
                    ImportLimits::Restricted.sessions()
                )
                .is_err()
            );
            let local =
                saved_source(payload.clone(), "trace", ImportLimits::Local.sessions()).unwrap();
            assert_eq!(local.notes, notes);
        }
    }

    #[test]
    fn netlog_preview_keeps_browser_state_ahead_of_the_constant_table() {
        let context = serde_json::json!({
            "constants":{"table":"a".repeat(TEXT_PAGE_BYTES - 100)},
            "netlog":{"eventCount":1},
            "polledData":{"hostResolverInfo":{"cache":{"entries":[{"hostname":"missing.example"}]}}}
        });
        let preview = metadata_preview(&context, &mut Vec::new()).unwrap();
        assert_eq!(preview["polledData"], context["polledData"]);
        assert!(preview.get("constants").is_none());
    }

    #[test]
    fn netlog_preview_keeps_dns_expiry_clock_when_constant_tables_are_paged() {
        let mut context = serde_json::json!({
            "constants":{
                "clientInfo":{"numericDate":1_767_225_620_000_u64,"name":"Chromium"},
                "timeTickOffset":"1767225600000",
                "table":"a".repeat(TEXT_PAGE_BYTES)
            },
            "netlog":{"eventCount":1,"captureEndMs":100},
            "polledData":[{"hostResolverInfo":{"cache":{"entries":[{"expiration":"10000"}]}}}]
        });
        // Give polledData exactly one page so that even a small constants
        // table would be paged out.
        context["polledData"][0]["padding"] = Value::String(String::new());
        let bytes = serde_json::to_vec_pretty(&("polledData", &context["polledData"]))
            .unwrap()
            .len();
        context["polledData"][0]["padding"] = Value::String("a".repeat(TEXT_PAGE_BYTES - bytes));
        let preview = metadata_preview(&context, &mut Vec::new()).unwrap();
        assert_eq!(preview["polledData"], context["polledData"]);
        assert_eq!(
            preview["constants"],
            serde_json::json!({
                "clientInfo":{"numericDate":1_767_225_620_000_u64},
                "timeTickOffset":"1767225600000"
            })
        );
        context["constants"]["clientInfo"]["numericDate"] =
            Value::String("x".repeat(TEXT_PAGE_BYTES));
        let preview = metadata_preview(&context, &mut Vec::new()).unwrap();
        assert!(preview.get("constants").is_none());
    }

    #[test]
    fn netlog_preview_bounds_source_collections_without_losing_counts() {
        let row = serde_json::json!({"sourceId":3,"fields":["x".repeat(1024)]});
        let context = serde_json::json!({"netlog":{
            "connections":vec![row.clone();512],
            "dns":vec![row;512],
            "indexedEventCount":1024,
            "requests": {"7:1":{"status":200}},
        }});
        let preview = metadata_preview(&context, &mut vec![]).unwrap();
        let summary = &preview["netlog"];
        for key in ["dns", "connections"] {
            let count = summary[key].as_array().unwrap().len();
            assert!((1..512).contains(&count));
            assert_eq!(summary[format!("{key}Total")], 512);
            assert_eq!(context["netlog"][key].as_array().unwrap().len(), 512);
        }
        assert_eq!(summary["indexedEventCount"], 1024);
        assert_eq!(summary["requests"]["7:1"]["status"], 200);
    }

    #[test]
    fn netlog_metadata_preview_accounts_for_indentation() {
        let mut nested = serde_json::json!(vec![0; 4000]);
        for _ in 0..48 {
            nested = serde_json::json!({"nested": std::mem::take(&mut nested)});
        }
        let context = serde_json::json!({"constants":nested,"polledData":{"small":true},"netlog":{"eventCount":1}});
        assert!(context.to_string().len() < TEXT_PAGE_BYTES);
        let mut notes = Vec::new();
        let preview = metadata_preview(&context, &mut notes).unwrap();
        assert!(preview.get("constants").is_none());
        assert_eq!(preview["polledData"]["small"], true);
        assert_eq!(preview["netlog"]["eventCount"], 1);
        assert_eq!(notes.len(), 1);
    }

    fn browser_picker_fixture(path: &std::path::Path, browser: &str, second: &str) {
        let mut archive = zip::ZipWriter::new(File::create(path).unwrap());
        let capture = serde_json::json!({"constants":{"logFormatVersion":1,"clientInfo":{"name":browser}}, "events":[]});
        for member in ["chosen.json", second] {
            archive
                .start_file(member, zip::write::SimpleFileOptions::default())
                .unwrap();
            serde_json::to_writer(&mut archive, &capture).unwrap();
        }
        archive.finish().unwrap();
    }

    #[tokio::test]
    async fn netlog_viewer_close_cancels_operations_and_releases_archive_choices() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("capture.zip");
        browser_picker_fixture(&path, "Original", "second.json");
        let workspace = app(root.path());
        let import = |operation| request(path.clone(), operation);
        workspace
            .import_trace_with_archive_picker(import("chooser"), None, Arc::new(|_| {}))
            .await
            .unwrap_err();
        assert!(workspace.netlog_archive_choice_pending("chooser"));
        let worker = Arc::new(AtomicBool::default());
        workspace
            .traces
            .lock()
            .operations
            .insert("importing".into(), worker.clone());

        workspace.close_trace_viewer();

        assert!(worker.load(Ordering::Acquire));
        assert!(!workspace.netlog_archive_choice_pending("chooser"));
        let error = workspace
            .import_trace_with_archive_picker(import("late"), None, Arc::new(|_| {}))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::Unavailable);
        assert_eq!(workspace.loaded_capture_ids(), [] as [String; 0]);
    }

    #[tokio::test]
    async fn browser_archive_picker_keeps_the_validated_source_when_the_path_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("capture.zip");
        browser_picker_fixture(&path, "Original", "original.json");
        let workspace = app(root.path());
        let second = app(&root.path().join("second-workspace"));
        let inspect = || crate::ImportRequest {
            path: path.clone(),
            max_file_bytes: u64::MAX,
            password: None,
        };
        let import = || request(path.clone(), "traffic-picker");
        let error = workspace
            .import_trace_with_archive_picker(import(), None, Arc::new(|_| {}))
            .await
            .unwrap_err();
        assert!(!error.message.contains("original.json"));
        workspace
            .inspect_trace_with_archive_picker(inspect(), "inspect-picker".into(), None)
            .await
            .unwrap_err();
        assert!(second.netlog_archive_choices("traffic-picker").is_err());

        std::fs::rename(&path, root.path().join("old.zip")).unwrap();
        browser_picker_fixture(&path, "Replacement", "replacement.json");
        assert_eq!(
            workspace.netlog_archive_choices("traffic-picker").unwrap(),
            ["chosen.json", "original.json"]
        );
        assert_eq!(
            workspace
                .traces
                .archive_members("traffic-picker", 0, 1)
                .unwrap(),
            (vec!["chosen.json".to_owned()], true)
        );
        assert_eq!(
            workspace
                .netlog_archive_choice_page("traffic-picker", 1)
                .unwrap(),
            (vec!["original.json".to_owned()], false)
        );
        assert_eq!(
            workspace.netlog_archive_choices("inspect-picker").unwrap(),
            ["chosen.json", "original.json"]
        );
        let inspected = workspace
            .inspect_trace_with_archive_picker(
                inspect(),
                "inspect-picker".into(),
                Some("chosen.json".into()),
            )
            .await
            .unwrap();
        assert_eq!(
            inspected.context["constants"]["clientInfo"]["name"],
            "Original"
        );
        assert!(inspected.context["netlog"].is_object());
        assert!(
            inspected.context["netlog"]
                .get("originalEventsAvailable")
                .is_none()
        );
        assert!(workspace.netlog_archive_choices("inspect-picker").is_err());
        assert_eq!(workspace.loaded_capture_ids(), [] as [String; 0]);
        let imported = workspace
            .import_trace_with_archive_picker(
                import(),
                Some("chosen.json".into()),
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        assert_eq!(
            imported.trace.context["constants"]["clientInfo"]["name"],
            "Original"
        );
        assert_eq!(
            imported.trace.context["netlog"]["originalEventsAvailable"],
            true
        );
        assert!(workspace.netlog_archive_choices("traffic-picker").is_err());

        let prepared = workspace
            .prepare_trace_import(request(path.clone(), "prepared"))
            .unwrap();
        workspace
            .import_prepared_trace(prepared.clone(), None, Arc::new(|_| {}))
            .await
            .unwrap_err();
        assert!(prepared.archive_member_required());
    }

    #[tokio::test]
    async fn large_netlog_reports_malformed_input_and_allows_retry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("capture.netlog");
        let body = br#"{"constants":{"logFormatVersion":1},"events":[]}"#;
        let mut file = File::create(&path).unwrap();
        file.write_all(body).unwrap();
        // NUL padding makes the root invalid at the former prompt threshold.
        file.set_len(500_000_000).unwrap();
        drop(file);
        let workspace = app(root.path());
        let import = || request(path.clone(), "large-netlog");
        let error = workspace
            .import_trace_with_archive_picker(import(), None, Arc::new(|_| {}))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidInput);
        assert_eq!(workspace.loaded_capture_ids(), Vec::<String>::new());
        assert!(!workspace.netlog_archive_choice_pending("large-netlog"));

        std::fs::write(&path, body).unwrap();
        workspace
            .import_trace_with_archive_picker(import(), None, Arc::new(|_| {}))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn netlog_prepared_import_charges_the_event_store_to_the_shared_index_budget() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("budget.netlog");
        let events = (0..1_000)
            .map(|id| serde_json::json!({"source": {"id": id, "type": "SOCKET"}, "type": "SOCKET_ALIVE"}))
            .collect::<Vec<_>>();
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "constants": {"logFormatVersion": 1},
                "events": events,
            }))
            .unwrap(),
        )
        .unwrap();
        let workspace = app(root.path());
        let prepared = workspace
            .prepare_trace_import(request(path, "netlog-budget"))
            .unwrap();
        let error = workspace
            .import_prepared_trace(
                prepared.clone().with_index_limit(16 * 1024),
                None,
                Arc::new(|_| {}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::Limit);
        assert_eq!(workspace.imported_index_bytes(), 0);
        workspace
            .import_prepared_trace(prepared, None, Arc::new(|_| {}))
            .await
            .unwrap();
        assert!(workspace.imported_index_bytes() > 16 * 1024);
    }

    #[tokio::test]
    async fn browser_archive_picker_consumes_choices_after_cancel_or_rejection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("capture.zip");
        browser_picker_fixture(&path, "Original", "original.json");
        let workspace = app(root.path());
        let import = |operation| request(path.clone(), operation);
        for (operation, first_member) in [("cancel", None), ("bad-choice", Some("absent.json"))] {
            workspace
                .import_trace_with_archive_picker(import(operation), None, Arc::new(|_| {}))
                .await
                .unwrap_err();
            assert!(workspace.netlog_archive_choice_pending(operation));
            if let Some(invalid_member) = first_member {
                workspace
                    .import_trace_with_archive_picker(
                        import(operation),
                        Some(invalid_member.into()),
                        Arc::new(|_| {}),
                    )
                    .await
                    .unwrap_err();
            } else {
                workspace.cancel_trace_import(operation);
            }
            assert!(workspace.netlog_archive_choices(operation).is_err());
            assert_eq!(
                workspace
                    .import_trace_with_archive_picker(
                        import(operation),
                        Some("chosen.json".into()),
                        Arc::new(|_| {})
                    )
                    .await
                    .unwrap_err()
                    .category,
                ErrorCategory::Unavailable
            );
        }
        assert_eq!(workspace.loaded_capture_ids(), [] as [String; 0]);
    }

    #[tokio::test]
    async fn traffic_copy_preserves_reviewed_prefix_without_enabling_replay() {
        use crate::TraceSaveFormat::{Native, SazExtended, SazStrict};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("prefix.tmcap");
        native(&source, Some(b"prefix".to_vec()), 12);
        let workspace = app(root.path());
        workspace
            .import_trace(request(source, "prefix"), Arc::new(|_| {}))
            .await
            .unwrap();
        for (format, name) in [
            (Native, "copy.tmcap"),
            (SazStrict, "strict.saz"),
            (SazExtended, "extended.saz"),
        ] {
            let review = workspace.review_traffic_export(None).unwrap();
            assert_eq!(review.retained_body_bytes, 6);
            assert_eq!(review.incomplete_bodies, 1);
            let path = root.path().join(name);
            let result = workspace
                .save_traffic_trace(
                    path.clone(),
                    crate::TraceSaveOptions {
                        format,
                        review_id: Some(review.id),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(result.incomplete_bodies, 1);
            let reader = app(&root.path().join("reader"));
            reader
                .import_trace(request(path, "reopen"), Arc::new(|_| {}))
                .await
                .unwrap();
            let session = reader
                .query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions
                .remove(0);
            let body = reader
                .read_body_range(crate::BodyRangeRequest {
                    session_id: session.id.clone(),
                    boundary: "client-request".into(),
                    offset: "0".into(),
                    max_bytes: None,
                })
                .await
                .unwrap();
            assert_eq!(body.bytes, b"prefix", "{format:?}");
            assert_eq!(body.metadata.retained_bytes, 6);
            assert_eq!(body.metadata.availability, crate::BodyAvailability::Lost);
            if format == Native {
                assert_eq!(body.metadata.observed_bytes, 12);
            }
            assert!(
                reader
                    .request_command(&session.id, RequestCommandFormat::Curl)
                    .unwrap()
                    .body_file_required
            );
        }
    }

    #[tokio::test]
    async fn workspace_saves_preserve_readable_prefixes_without_claiming_a_complete_body() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("prefix.tmcap");
        native(&path, Some(b"prefix".to_vec()), 12);
        let workspace = app(root.path());
        workspace
            .import_trace(request(path, "source"), Arc::new(|_| {}))
            .await
            .unwrap();
        let saved = root.path().join("saved.tmcap");
        let review = workspace.review_traffic_export(None).unwrap();
        let result = workspace
            .save_workspace_capture(saved.clone(), review.id)
            .await
            .unwrap();
        assert_eq!(result.incomplete_bodies, 1);
        workspace
            .checkpoint_workspace_traffic(root.path())
            .await
            .unwrap();
        for path in [
            saved,
            root.path().join(Application::WORKSPACE_TRAFFIC_CHECKPOINT),
        ] {
            let opened = app(&root.path().join("reader"));
            opened
                .import_trace(request(path, "reopen"), Arc::new(|_| {}))
                .await
                .unwrap();
            let session = opened
                .query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions
                .remove(0);
            let body = opened
                .read_body_range(crate::BodyRangeRequest {
                    session_id: session.id,
                    boundary: "client-request".into(),
                    offset: "0".into(),
                    max_bytes: None,
                })
                .await
                .unwrap();
            assert_eq!(body.bytes, b"prefix");
            assert_eq!(body.metadata.retained_bytes, 6);
            assert_eq!(body.metadata.observed_bytes, 12);
            assert_eq!(body.metadata.availability, crate::BodyAvailability::Lost);
        }
    }

    #[tokio::test]
    async fn prepared_index_budget_rejects_before_publishing_any_capture_context() {
        let root = tempfile::tempdir().unwrap();
        let session = app(root.path());
        let path = root.path().join("empty.har");
        std::fs::write(
            &path,
            br#"{"log":{"version":"1.2","creator":{"name":"Fixture","version":"1"},"entries":[]}}"#,
        )
        .unwrap();
        let source = session
            .prepare_trace_import(request(path, "bounded"))
            .unwrap();
        let error = session
            .import_prepared_trace(source.clone().with_index_limit(0), None, Arc::new(|_| {}))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::Limit);
        assert_eq!(session.loaded_capture_ids(), [] as [String; 0]);
        assert_eq!(session.imported_index_bytes(), 0);
        session
            .import_prepared_trace(source, None, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(session.loaded_capture_ids().len(), 1);
    }

    #[tokio::test]
    async fn capture_groups_unload_all_supported_sources_and_release_readers() {
        let root = tempfile::tempdir().unwrap();
        let parent = app(root.path());
        let native_path = root.path().join("source.tmcap");
        native(&native_path, Some(b"body".to_vec()), 4);
        let saved = app(&root.path().join("saved"));
        saved
            .import_trace(request(native_path.clone(), "seed"), Arc::new(|_| {}))
            .await
            .unwrap();
        let mut paths = vec![(native_path, None)];
        for (name, format, encrypted) in [
            ("strict.saz", crate::TraceSaveFormat::SazStrict, false),
            ("extended.saz", crate::TraceSaveFormat::SazExtended, false),
            ("encrypted.saz", crate::TraceSaveFormat::SazExtended, true),
            ("encrypted.tmcap", crate::TraceSaveFormat::Native, true),
            ("source.har", crate::TraceSaveFormat::Har, false),
        ] {
            let password = encrypted
                .then(|| transmog_capture::CapturePassword::new("capture password".into()));
            let path = root.path().join(name);
            saved
                .save_traffic_trace(
                    path.clone(),
                    crate::TraceSaveOptions {
                        format,
                        password: password.clone(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            paths.push((path, password));
        }
        saved.discard_traffic().unwrap();
        drop(saved);
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/browser");
        paths.extend(
            ["placeholder.netlog", "placeholder.jsonl"].map(|name| (fixtures.join(name), None)),
        );
        for (index, (path, password)) in paths.into_iter().enumerate() {
            let session = parent
                .create_inspection_session(root.path().join(format!("session-{index}")))
                .unwrap();
            let pinned = session
                .prepare_trace_import(request(path.clone(), "load"))
                .unwrap();
            if password.is_some() {
                assert_eq!(
                    session
                        .import_prepared_trace(pinned.clone(), None, Arc::new(|_| {}))
                        .await
                        .unwrap_err()
                        .category,
                    ErrorCategory::PasswordRequired
                );
            }
            let result = session
                .import_prepared_trace(pinned.clone(), password, Arc::new(|_| {}))
                .await
                .unwrap();
            drop(pinned);
            assert_eq!(
                parent
                    .query_sessions(SessionQueryInput::default())
                    .unwrap()
                    .sessions,
                [] as [crate::SessionSummary; 0]
            );
            session.unload_capture(&result.trace.id).unwrap();
            assert!(session.trace_metadata_list().is_empty());
            assert_eq!(session.imported_index_bytes(), 0);
            assert_eq!(
                session
                    .query_sessions(SessionQueryInput::default())
                    .unwrap()
                    .sessions,
                [] as [crate::SessionSummary; 0]
            );
            assert!(path.exists());
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt as _;
                let _exclusive = std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(&path)
                    .expect("unload releases the source reader");
            }
        }
    }

    #[tokio::test]
    async fn unloading_one_empty_file_preserves_other_empty_capture_context() {
        let root = tempfile::tempdir().unwrap();
        let session = app(root.path());
        let a = root.path().join("a.har");
        let b = root.path().join("b.har");
        for path in [&a, &b] {
            std::fs::write(path,br#"{"log":{"version":"1.2","creator":{"name":"Fixture","version":"1"},"entries":[]}}"#).unwrap();
        }
        let a = session
            .import_trace(request(a, "a"), Arc::new(|_| {}))
            .await
            .unwrap();
        let b = session
            .import_trace(request(b, "b"), Arc::new(|_| {}))
            .await
            .unwrap();
        session.unload_capture(&a.trace.id).unwrap();
        assert_eq!(session.trace_metadata_list().len(), 1);
        assert!(session.trace_metadata(&b.trace.id).is_ok());
        session.unload_capture(&b.trace.id).unwrap();
        assert!(session.trace_metadata_list().is_empty());
    }

    #[test]
    fn related_context_requires_known_original_target_provenance() {
        let app = Application::new(AppConfig::default()).unwrap();
        let registry = &app.traces;
        let id = "000000000000000000000000000000ab";
        let metadata = metadata(
            ExchangeId(0xab),
            unknown_target(),
            "127.0.0.1:0".parse().unwrap(),
            ClientIdentity::default(),
            HttpLegVersion::Http1,
            SystemTime::now(),
        );
        app.session_service()
            .catalog()
            .import_sessions(vec![empty_snapshot(metadata, None, None, None)])
            .unwrap();
        registry.lock().entries.insert(
            id.into(),
            TraceEntry {
                marker_anchor: None,
                started_authority: None,
                trace_id: "capture-a".into(),
                original_id: "source-entry".into(),
                original_number: None,
                saz_source: None,
                raw_headers: None,
                timings: BTreeMap::new(),
                protocol_known: true,
                target_known: false,
                request_head_gaps: RequestHeadGaps::default(),
                request_body_utf8: false,
                response_body_utf8: false,
                saz_response_flattened: false,
                request_ended_before_breakpoints: false,
                breakpoint_effects: BreakpointPreviewEffects::default(),
                client_ip: None,
                diagnostics: Vec::new(),
            },
        );
        assert_eq!(registry.source_id(id).as_deref(), Some("capture-a"));
        assert!(registry.context_source_id(id).is_none());
        for key in [id.to_owned(), id.to_ascii_uppercase()] {
            let error = app.copy_message_url(&key, "original").unwrap_err();
            assert_eq!(error.message, "The original URL was not captured");
        }
        registry.lock().entries.get_mut(id).unwrap().target_known = true;
        assert_eq!(registry.context_source_id(id).as_deref(), Some("capture-a"));
        registry.lock().entries.get_mut(id).unwrap().trace_id = "live".into();
        assert!(registry.context_source_id(id).is_none());
        assert!(registry.context_source_id("absent").is_none());
    }

    fn app(root: &std::path::Path) -> Application {
        Application::new(AppConfig {
            body_store: Some(BodyStoreConfig::product_default(root.join("cache"))),
            ..AppConfig::default()
        })
        .unwrap()
    }
    fn request(path: PathBuf, operation_id: &str) -> TraceImportRequest {
        TraceImportRequest {
            password: None,
            path,
            operation_id: operation_id.into(),
            max_file_bytes: 64 * 1024 * 1024,
        }
    }

    #[tokio::test]
    async fn conventional_saz_https_flags_are_visible_without_invented_der_or_trust() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("https-flags.saz");
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name,bytes) in [("raw/1_c.txt",b"GET https://localhost/flags HTTP/1.1\r\nHost: localhost\r\n\r\n".as_slice()),("raw/1_s.txt",b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".as_slice()),("raw/1_m.xml",b"<Session SID=\"1\" BitFlags=\"1\"><SessionFlags><SessionFlag N=\"HTTPS-SERVER-CIPHER\" V=\"Aes256 256bits\"/><SessionFlag N=\"HTTPS-CLIENT-CERTIFICATE\" V=\"Original certificate filename\"/></SessionFlags></Session>".as_slice())] {
            zip.start_file(name,zip::write::SimpleFileOptions::default()).unwrap();zip.write_all(bytes).unwrap();
        }
        std::fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
        let workspace = app(root.path());
        workspace
            .import_trace(request(path, "https-flags"), Arc::new(|_| {}))
            .await
            .unwrap();
        let rows = workspace
            .query_sessions(SessionQueryInput::default())
            .unwrap();
        let inspection = workspace
            .inspect_certificates(&rows.sessions[0].id)
            .unwrap();
        assert!(inspection.certificates.is_empty());
        assert_eq!(inspection.connections.len(), 2);
        assert!(
            inspection
                .connections
                .iter()
                .flat_map(|connection| &connection.fields)
                .any(|field| field.label == "Cipher" && field.value == "Aes256 256bits")
        );
        assert!(
            inspection
                .connections
                .iter()
                .flat_map(|connection| &connection.fields)
                .chain(
                    inspection
                        .connections
                        .iter()
                        .flat_map(|connection| &connection.diagnostic_fields)
                )
                .any(|field| field.label == "HTTPS-CLIENT-CERTIFICATE"
                    && field.value == "Original certificate filename")
        );
    }

    #[tokio::test]
    async fn metadata_inspection_never_imports_traffic() {
        let root = tempfile::tempdir().unwrap();
        let workspace = app(root.path());
        for (name, format, count) in [
            ("trace.tmcap", "native", 1),
            ("trace.saz", "saz", 1),
            ("trace.har", "har", 0),
        ] {
            let path = root.path().join(name);
            match format {
                "native" => native(&path, Some(vec![1, 2, 3]), 3),
                "saz" => saz(&path),
                _ => std::fs::write(&path, r#"{"log":{"version":"1.2","entries":[]}}"#).unwrap(),
            }
            let metadata = workspace
                .inspect_trace_metadata(crate::ImportRequest {
                    password: None,
                    path: path.clone(),
                    max_file_bytes: u64::MAX,
                })
                .await
                .unwrap();
            assert_eq!(metadata.path, path);
            assert!(metadata.path.is_absolute());
            assert_eq!(metadata.format, format);
            assert_eq!(metadata.sessions, count);
            if format == "native" {
                assert_eq!(metadata.context["networkContext"], "original machine");
            }
            assert_eq!(
                workspace
                    .query_sessions(SessionQueryInput::default())
                    .unwrap()
                    .sessions,
                [] as [crate::SessionSummary; 0]
            );
            assert!(workspace.trace_metadata_list().is_empty());
        }
    }

    #[tokio::test]
    async fn saz_save_replaces_existing_destination_with_a_labeled_missing_response() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("incomplete.tmcap");
        native(&source, Some(vec![1, 2, 3]), 3);
        let capture =
            transmog_capture::recover(File::open(&source).unwrap(), CaptureLimits::default())
                .unwrap();
        let mut writer =
            CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default()).unwrap();
        for record in &capture.records {
            if !matches!(
                record.kind,
                CaptureRecordKind::ResponseHead { .. } | CaptureRecordKind::Seal { .. }
            ) {
                writer.append(record).unwrap();
            }
        }
        writer.seal().unwrap();
        drop(writer);
        let workspace = app(root.path());
        workspace
            .import_trace(request(source, "incomplete"), Arc::new(|_| {}))
            .await
            .unwrap();
        let destination = root.path().join("existing.saz");
        std::fs::write(&destination, b"keep existing destination").unwrap();
        let saved = workspace
            .save_traffic_trace(
                destination.clone(),
                crate::TraceSaveOptions {
                    format: crate::TraceSaveFormat::SazStrict,
                    ..crate::TraceSaveOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(saved.entries, 1);
        assert_eq!(saved.placeholder_entries, 1);
        let mut archive = zip::ZipArchive::new(File::open(destination).unwrap()).unwrap();
        let mut response = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("raw/1_s.txt").unwrap(), &mut response)
            .unwrap();
        assert!(response.starts_with("HTTP/1.1 599 Transmog response not captured"));
    }

    #[tokio::test]
    async fn save_traffic_as_saz_reads_lazy_websocket_payloads_after_http_completion() {
        use transmog_core::stream::{StreamMessage, StreamProtocol, StreamState, StreamStatus};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("websocket.tmcap");
        let payload = vec![0xab; 256 * 1024];
        let records = [
            CaptureRecordKind::RequestHead {
                boundary: ExchangeBoundary::ClientRequest,
                method: "CONNECT".into(),
                target: "https://example.test/socket".into(),
                headers: vec![],
            },
            CaptureRecordKind::ResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                status: 200,
                headers: vec![],
            },
            CaptureRecordKind::Completed,
            CaptureRecordKind::StreamState(StreamState::now(
                StreamProtocol::WebSocket,
                StreamStatus::Open,
                None,
            )),
            CaptureRecordKind::StreamMessage(StreamMessage::new(
                "server",
                "binary",
                payload.clone().into(),
            )),
        ];
        let mut writer =
            CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default()).unwrap();
        for (sequence, kind) in records.into_iter().enumerate() {
            writer
                .append(&CaptureRecord {
                    exchange_id: 1,
                    sequence: sequence as u64 + 1,
                    kind,
                })
                .unwrap();
        }
        writer.seal().unwrap();
        drop(writer);
        let workspace = app(root.path());
        workspace
            .import_trace(request(source, "websocket"), Arc::new(|_| {}))
            .await
            .unwrap();
        for format in [
            crate::TraceSaveFormat::SazStrict,
            crate::TraceSaveFormat::SazExtended,
        ] {
            let destination = root.path().join("websocket.saz");
            let saved = workspace
                .save_traffic_trace(
                    destination.clone(),
                    crate::TraceSaveOptions {
                        format,
                        ..crate::TraceSaveOptions::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(saved.entries, 1);
            let mut archive = zip::ZipArchive::new(File::open(destination).unwrap()).unwrap();
            let mut messages = Vec::new();
            std::io::Read::read_to_end(&mut archive.by_name("raw/1_w.txt").unwrap(), &mut messages)
                .unwrap();
            assert!(messages.starts_with(b"\r\nResponse-Length: 262154\r\nID: 1\r\n"));
            assert!(messages.ends_with(&[payload.as_slice(), b"\r\n"].concat()));
        }
    }

    #[tokio::test]
    async fn save_traffic_as_saz_round_trips_and_preserves_encryption_and_sources() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.saz");
        saz(&source);
        let workspace = app(root.path());
        workspace
            .import_trace(request(source, "source"), Arc::new(|_| {}))
            .await
            .unwrap();
        for (format, encrypted) in [
            (crate::TraceSaveFormat::SazStrict, false),
            (crate::TraceSaveFormat::SazExtended, true),
        ] {
            let path = root.path().join(if encrypted {
                "encrypted.saz"
            } else {
                "strict.saz"
            });
            let password =
                encrypted.then(|| transmog_capture::CapturePassword::new("fixture-secret".into()));
            let saved = workspace
                .save_traffic_trace(
                    path.clone(),
                    crate::TraceSaveOptions {
                        format,
                        password: password.clone(),
                        ..crate::TraceSaveOptions::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(saved.entries, 1);
            assert_eq!(saved.incomplete_bodies, 0);
            let mut archive = transmog_saz::SazArchive::with_password(
                Cursor::new(std::fs::read(&path).unwrap()),
                transmog_saz::SazImportLimits::default(),
                password.clone(),
            )
            .unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            assert_eq!(
                index.sessions[0].metadata.flags["x-processinfo"],
                "browser.exe:42"
            );
            let reopened = app(&root
                .path()
                .join(if encrypted { "encrypted" } else { "strict" }));
            let mut input = request(path, "reopen");
            if encrypted {
                assert_eq!(
                    reopened
                        .import_trace(input.clone(), Arc::new(|_| {}))
                        .await
                        .unwrap_err()
                        .category,
                    crate::ErrorCategory::PasswordRequired
                );
            }
            input.password = password;
            reopened
                .import_trace(input, Arc::new(|_| {}))
                .await
                .unwrap();
            let rows = reopened
                .query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].status, Some(404));
            assert_eq!(rows[0].caller.process_name.as_deref(), Some("browser.exe"));
            assert_eq!(rows[0].caller.process_id, Some(42));
            assert_eq!(
                reopened.composer_source(&rows[0].id).unwrap().body,
                "616263"
            );
            if encrypted {
                assert!(
                    reopened
                        .trace_metadata_list()
                        .iter()
                        .any(|trace| trace.name == "source.saz")
                );
            }
        }
    }
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn saz_save_reopens_complete_bodies_without_erasing_exchange_failure() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("failed.tmcap");
        native(&path, Some(b"abc".to_vec()), 3);
        let source =
            transmog_capture::recover(File::open(&path).unwrap(), CaptureLimits::default())
                .unwrap();
        let mut writer =
            CaptureWriter::new(File::create(&path).unwrap(), CaptureLimits::default()).unwrap();
        let mut sequence = 0;
        for mut record in source.records {
            if matches!(record.kind, CaptureRecordKind::Seal { .. }) {
                continue;
            }
            if let CaptureRecordKind::ResponseHead {
                status, headers, ..
            } = &mut record.kind
            {
                *status = 200;
                headers.push(CapturedHeader {
                    name: b"Content-Length".to_vec(),
                    value: Some(b"3".to_vec()),
                    original_value_bytes: None,
                });
            }
            if matches!(record.kind, CaptureRecordKind::Completed) {
                for kind in [
                    CaptureRecordKind::BodySegment {
                        boundary: ExchangeBoundary::ClientResponse,
                        byte_count: 3,
                        bytes: Some(b"res".to_vec()),
                        truncated: false,
                    },
                    CaptureRecordKind::Unknown {
                        kind: "body-completed".into(),
                        payload: serde_json::json!({"boundary":"client-request"}),
                    },
                    CaptureRecordKind::Unknown {
                        kind: "body-completed".into(),
                        payload: serde_json::json!({"boundary":"client-response"}),
                    },
                ] {
                    sequence += 1;
                    writer
                        .append(&CaptureRecord {
                            exchange_id: 7,
                            sequence,
                            kind,
                        })
                        .unwrap();
                }
                record.kind = CaptureRecordKind::Failed {
                    category: "Body".into(),
                    message: "downstream response-body consumer closed".into(),
                };
            }
            if record.exchange_id != 0 {
                sequence += 1;
                record.sequence = sequence;
            }
            writer.append(&record).unwrap();
        }
        writer.seal().unwrap();
        drop(writer);
        let workspace = app(&root.path().join("source"));
        workspace
            .import_trace(request(path, "source"), Arc::new(|_| {}))
            .await
            .unwrap();
        for (profile, format) in [
            ("strict", crate::TraceSaveFormat::SazStrict),
            ("extended", crate::TraceSaveFormat::SazExtended),
        ] {
            let path = root.path().join(format!("{profile}.saz"));
            let saved = workspace
                .save_traffic_trace(
                    path.clone(),
                    crate::TraceSaveOptions {
                        format,
                        ..crate::TraceSaveOptions::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(saved.incomplete_bodies, 0);
            let reopened = app(&root.path().join(profile));
            reopened
                .import_trace(request(path, profile), Arc::new(|_| {}))
                .await
                .unwrap();
            let rows = reopened
                .query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions;
            assert_eq!(rows[0].terminal, "failed");
            assert_eq!(rows[0].status, Some(200));
            let snapshots = reopened
                .session_service()
                .catalog()
                .project_retained(Clone::clone);
            let Some(SessionTerminal::Failed(failure)) = &snapshots[0].terminal else {
                panic!("Recorded failure was not restored")
            };
            assert_eq!(failure.message, "downstream response-body consumer closed");
            let detail = reopened.session_detail(&rows[0].id).unwrap();
            assert_eq!(detail.terminal_state, "failed");
            for (boundary, expected) in [("client-request", "abc"), ("client-response", "res")] {
                let metadata = detail
                    .stored_bodies
                    .iter()
                    .find(|body| body.boundary == boundary)
                    .unwrap();
                assert_eq!(
                    metadata.availability,
                    crate::BodyAvailability::Complete,
                    "{profile}/{boundary}: {metadata:?}"
                );
                assert_eq!(metadata.retained_bytes, 3);
                assert_eq!(metadata.reason, None);
                let body = reopened
                    .inspect_body(crate::BodyInspectionRequest {
                        session_id: rows[0].id.clone(),
                        boundary: boundary.into(),
                        representation: crate::BodyRepresentation::OriginalText,
                        decode_content: true,
                        offset: 0,
                        max_bytes: None,
                    })
                    .await
                    .unwrap();
                assert_eq!(body.display, expected);
            }
        }
    }

    #[tokio::test]
    async fn a_new_trace_preserves_a_destination_created_during_export() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.tmcap");
        native(&source, Some(b"abc".to_vec()), 3);
        let workspace = app(&root.path().join("original"));
        workspace
            .import_trace(request(source, "original"), Arc::new(|_| {}))
            .await
            .unwrap();
        for (format, extension) in [
            (crate::TraceSaveFormat::Native, "tmcap"),
            (crate::TraceSaveFormat::Har, "har"),
        ] {
            let destination = root.path().join(format!("saved.{extension}"));
            let competing_destination = destination.clone();
            let failure = crate::trace_save::save(
                workspace.clone(),
                destination.clone(),
                crate::TraceSaveOptions {
                    format,
                    ..Default::default()
                },
                crate::trace_save::DestinationPolicy::CreateNew,
                crate::trace_save::SaveScope::Traffic,
                Arc::new(move |event| {
                    if event.phase == "finalizing" {
                        let mut file = std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&competing_destination)
                            .unwrap();
                        std::io::Write::write_all(&mut file, b"keep the other file").unwrap();
                    }
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(failure.category, crate::ErrorCategory::Conflict);
            assert_eq!(std::fs::read(destination).unwrap(), b"keep the other file");
        }
    }

    #[tokio::test]
    async fn saz_save_preserves_missing_heads_as_labeled_placeholders_and_reports_progress() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("missing.tmcap");
        native(&source, Some(b"abc".to_vec()), 3);
        let capture =
            transmog_capture::recover(File::open(&source).unwrap(), CaptureLimits::default())
                .unwrap();
        let mut writer =
            CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default()).unwrap();
        for id in [7, 8, 9] {
            for mut record in capture.records.clone() {
                if record.exchange_id == 0 {
                    continue;
                }
                if id == 8 && matches!(record.kind, CaptureRecordKind::ResponseHead { .. }) {
                    continue;
                }
                if id == 9 && matches!(record.kind, CaptureRecordKind::RequestHead { .. }) {
                    continue;
                }
                record.exchange_id = id;
                writer.append(&record).unwrap();
            }
        }
        writer.seal().unwrap();
        drop(writer);
        let workspace = app(&root.path().join("original"));
        workspace
            .import_trace(request(source, "original"), Arc::new(|_| {}))
            .await
            .unwrap();
        for format in [
            crate::TraceSaveFormat::SazStrict,
            crate::TraceSaveFormat::SazExtended,
        ] {
            let output = root.path().join(format!("{format:?}.saz"));
            std::fs::write(&output, b"previous destination").unwrap();
            let progress = Arc::new(std::sync::Mutex::new(Vec::new()));
            let events = progress.clone();
            let saved = workspace
                .save_traffic_trace_with_progress(
                    output.clone(),
                    crate::TraceSaveOptions {
                        format,
                        ..crate::TraceSaveOptions::default()
                    },
                    Arc::new(move |event| events.lock().unwrap().push(event)),
                )
                .await
                .unwrap();
            assert_eq!(saved.entries, 3);
            assert_eq!(saved.placeholder_entries, 2);
            {
                let events = progress.lock().unwrap();
                for phase in ["writing", "converting"] {
                    assert!(events.iter().any(|event| event.phase == phase
                        && event.completed == 3
                        && event.total == 3));
                }
                assert_eq!(events.last().unwrap().phase, "finalizing");
            }
            let reopened = app(&root.path().join(format!("{format:?}")));
            let imported = reopened
                .import_trace(request(output, "reopened"), Arc::new(|_| {}))
                .await
                .unwrap();
            assert_eq!(imported.trace.sessions, 3);
            let snapshots = reopened
                .session_service()
                .catalog()
                .project_retained(Clone::clone);
            assert_eq!(
                snapshots
                    .iter()
                    .filter(|snapshot| snapshot.request_heads.is_empty())
                    .count(),
                1
            );
            assert_eq!(
                snapshots
                    .iter()
                    .filter(|snapshot| snapshot.response_heads.is_empty())
                    .count(),
                1
            );
            assert!(
                !snapshots
                    .iter()
                    .flat_map(|snapshot| &snapshot.response_heads)
                    .any(|head| head.head.status == 599)
            );
        }
    }

    #[tokio::test]
    async fn earlier_strict_saz_restores_dns_outcomes_from_labeled_connection_rows() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("earlier.saz");
        let mut zip = zip::ZipWriter::new(File::create(&source).unwrap());
        for (name, bytes) in [
            (
                "raw/1_c.txt",
                "GET https://example.invalid/ HTTP/1.1\r\nHost: example.invalid\r\n\r\n",
            ),
            (
                "raw/1_s.txt",
                "HTTP/1.1 502 Transmog - DNS Lookup Failed\r\nContent-Length: 0\r\n\r\n",
            ),
            (
                "raw/1_m.xml",
                "<Session SID=\"1\" BitFlags=\"1\"><SessionFlags><SessionFlag N=\"https-client-protocol\" V=\"TLSv1.3\"/><SessionFlag N=\"x-transmog-client-connection-id\" V=\"client\"/><SessionFlag N=\"x-transmog-connect-destination\" V=\"example.invalid:443\"/><SessionFlag N=\"x-transmog-server-connection-id\" V=\"origin\"/><SessionFlag N=\"x-transmog-missing-response-head\" V=\"true\"/></SessionFlags></Session>",
            ),
            (
                "raw/2_c.txt",
                "CONNECT example.invalid:443 HTTP/1.1\r\nHost: example.invalid:443\r\n\r\n",
            ),
            (
                "raw/2_s.txt",
                "HTTP/1.1 502 Transmog - DNS Lookup Failed\r\nContent-Length: 0\r\n\r\n",
            ),
            (
                "raw/2_m.xml",
                "<Session SID=\"2\" BitFlags=\"400\"><SessionFlags><SessionFlag N=\"x-transmog-connection-context\" V=\"true\"/><SessionFlag N=\"x-transmog-server-connection-id\" V=\"origin\"/></SessionFlags></Session>",
            ),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(bytes.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let workspace = app(root.path());
        workspace
            .import_trace(request(source, "import"), Arc::new(|_| {}))
            .await
            .unwrap();
        let snapshots = workspace
            .session_service()
            .catalog()
            .project_retained(Clone::clone);
        assert_eq!(snapshots.len(), 1);
        assert_eq!(
            snapshots[0].response_heads,
            [] as [transmog_session::ObservedResponseHead; 0]
        );
        assert_eq!(
            snapshots[0]
                .performance
                .transports
                .iter()
                .find(|transport| transport.leg == "upstream")
                .unwrap()
                .outcome,
            transmog_core::performance::TransportOutcome::DnsFailed
        );
        let output = root.path().join("again.saz");
        let saved = workspace
            .save_traffic_trace(
                output.clone(),
                crate::TraceSaveOptions {
                    format: crate::TraceSaveFormat::SazStrict,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!((saved.entries, saved.connection_entries), (1, 1));
        let mut archive = SazArchive::open(
            Cursor::new(std::fs::read(output).unwrap()),
            SazImportLimits::default(),
        )
        .unwrap();
        let index = archive.index(|_, _| {}, || false).unwrap();
        assert!(
            index
                .sessions
                .iter()
                .all(|session| session.response.as_ref().unwrap().start_line
                    == "HTTP/1.1 502 Transmog - DNS Lookup Failed")
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // Exercise each setup outcome through repeated archive saves.
    async fn strict_and_extended_saz_preserve_recorded_connection_outcomes_on_resave() {
        use transmog_core::performance::{
            PerformanceEvidence, TransportObservation, TransportOutcome,
        };
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("outcomes.tmcap");
        let outcomes = [
            TransportOutcome::Connected,
            TransportOutcome::DnsFailed,
            TransportOutcome::TcpFailed,
            TransportOutcome::TlsFailed,
            TransportOutcome::PolicyRejected,
        ];
        let mut writer =
            CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default()).unwrap();
        for (position, outcome) in outcomes.iter().copied().enumerate() {
            let id = position as u128 + 1;
            let mut records = vec![
                CaptureRecordKind::RequestHead {
                    boundary: ExchangeBoundary::ClientRequest,
                    method: "GET".into(),
                    target: "https://example.invalid/".into(),
                    headers: vec![],
                },
                CaptureRecordKind::Unknown {
                    kind: "body-completed".into(),
                    payload: serde_json::json!({"boundary":"client-request"}),
                },
                CaptureRecordKind::Performance(PerformanceEvidence {
                    transports: vec![
                        TransportObservation {
                            leg: "client".into(),
                            connection_id: format!("client-{id}"),
                            outcome: TransportOutcome::Connected,
                            tunnel_destination: Some("example.invalid:443".into()),
                            tls_version: Some("TLSv1.3".into()),
                            ..Default::default()
                        },
                        TransportObservation {
                            leg: "upstream".into(),
                            connection_id: format!("origin-{id}"),
                            outcome,
                            tls_version: (outcome == TransportOutcome::Connected)
                                .then(|| "TLSv1.3".into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
            ];
            if outcome == TransportOutcome::Connected {
                records.push(CaptureRecordKind::ResponseHead {
                    boundary: ExchangeBoundary::ClientResponse,
                    status: 200,
                    headers: vec![],
                });
                records.push(CaptureRecordKind::Completed);
            } else {
                records.push(CaptureRecordKind::Failed {
                    category: "Upstream".into(),
                    message: format!("Recorded {outcome:?}"),
                });
            }
            for (sequence, kind) in records.into_iter().enumerate() {
                writer
                    .append(&CaptureRecord {
                        exchange_id: id,
                        sequence: sequence as u64 + 1,
                        kind,
                    })
                    .unwrap();
            }
        }
        writer.seal().unwrap();
        drop(writer);
        for format in [
            crate::TraceSaveFormat::SazStrict,
            crate::TraceSaveFormat::SazExtended,
        ] {
            let mut input = source.clone();
            for generation in 0..3 {
                let workspace = app(&root.path().join(format!("{format:?}-{generation}")));
                workspace
                    .import_trace(request(input, "import"), Arc::new(|_| {}))
                    .await
                    .unwrap();
                let snapshots = workspace
                    .session_service()
                    .catalog()
                    .project_retained(Clone::clone);
                assert_eq!(snapshots.len(), outcomes.len());
                let mut actual = snapshots
                    .iter()
                    .flat_map(|snapshot| &snapshot.performance.transports)
                    .filter(|transport| transport.leg == "upstream")
                    .map(|transport| transport.outcome.as_str())
                    .collect::<Vec<_>>();
                let mut expected = outcomes
                    .iter()
                    .map(|outcome| outcome.as_str())
                    .collect::<Vec<_>>();
                actual.sort_unstable();
                expected.sort_unstable();
                assert_eq!(actual, expected);
                input = root.path().join(format!("{format:?}-{generation}.saz"));
                let saved = workspace
                    .save_traffic_trace(
                        input.clone(),
                        crate::TraceSaveOptions {
                            format,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!((saved.entries, saved.connection_entries), (5, 5));
                let mut archive = SazArchive::open(
                    Cursor::new(std::fs::read(&input).unwrap()),
                    SazImportLimits::default(),
                )
                .unwrap();
                let index = archive.index(|_, _| {}, || false).unwrap();
                let mut reasons = index
                    .sessions
                    .iter()
                    .filter(|session| {
                        session
                            .metadata
                            .flags
                            .get("x-transmog-connection-context")
                            .is_some_and(|value| value == "true")
                    })
                    .map(|session| session.response.as_ref().unwrap().start_line.clone())
                    .collect::<Vec<_>>();
                reasons.sort_unstable();
                assert_eq!(
                    reasons,
                    vec![
                        "HTTP/1.1 200 Connection Established",
                        "HTTP/1.1 502 Transmog - Connection Failed",
                        "HTTP/1.1 502 Transmog - Connection Rejected",
                        "HTTP/1.1 502 Transmog - DNS Lookup Failed",
                        "HTTP/1.1 502 Transmog - TLS Handshake Failed"
                    ]
                );
            }
        }
    }

    #[tokio::test]
    async fn long_failure_explanations_survive_native_and_saz_saves() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("long-failure.tmcap");
        native(&source, Some(b"abc".to_vec()), 3);
        let recovered =
            transmog_capture::recover(File::open(&source).unwrap(), CaptureLimits::default())
                .unwrap();
        let explanation =
            "拒否された <policy> explanation.\r\n\tNext line & details.\n".repeat(400);
        let kind = ExchangeFailureKind::HookAborted(transmog_core::intercept::HookAbort::Policy(
            explanation.clone(),
        ));
        let mut writer =
            CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default()).unwrap();
        for mut record in recovered.records {
            if record.exchange_id == 0 {
                continue;
            }
            if matches!(record.kind, CaptureRecordKind::Completed) {
                record.kind = CaptureRecordKind::Failed {
                    category: kind.category().into(),
                    message: explanation.clone(),
                };
            }
            writer.append(&record).unwrap();
        }
        writer.seal().unwrap();
        drop(writer);
        for format in [
            crate::TraceSaveFormat::Native,
            crate::TraceSaveFormat::SazStrict,
            crate::TraceSaveFormat::SazExtended,
        ] {
            let mut input = source.clone();
            for generation in 0..2 {
                let workspace = app(&root.path().join(format!("{format:?}-{generation}")));
                workspace
                    .import_trace(request(input, "import"), Arc::new(|_| {}))
                    .await
                    .unwrap();
                let snapshots = workspace
                    .session_service()
                    .catalog()
                    .project_retained(Clone::clone);
                let Some(SessionTerminal::Failed(failure)) = &snapshots[0].terminal else {
                    panic!("Failure was lost")
                };
                assert_eq!(failure.kind.category(), kind.category());
                assert_eq!(failure.message, explanation);
                let id = format!("{:032x}", snapshots[0].exchange_id.0);
                assert!(workspace.session_detail(&id).unwrap().raw_data_truncated);
                let raw = workspace.capture_raw_page(&id, 0).unwrap();
                let data: Value = serde_json::from_str(&raw.text).unwrap();
                assert!(data["terminal"].as_str().unwrap().ends_with(&explanation));
                let extension = if format == crate::TraceSaveFormat::Native {
                    "tmcap"
                } else {
                    "saz"
                };
                input = root
                    .path()
                    .join(format!("{format:?}-{generation}.{extension}"));
                workspace
                    .save_traffic_trace(
                        input.clone(),
                        crate::TraceSaveOptions {
                            format,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn generated_connection_summaries_do_not_become_traffic_or_multiply_after_reimport() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("connected.tmcap");
        native(&source, Some(b"abc".to_vec()), 3);
        let capture =
            transmog_capture::recover(File::open(&source).unwrap(), CaptureLimits::default())
                .unwrap();
        let mut writer =
            CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default()).unwrap();
        let mut sequence = 0;
        for mut record in capture.records {
            if record.exchange_id == 0 {
                continue;
            }
            if matches!(record.kind, CaptureRecordKind::Completed) {
                sequence += 1;
                writer
                    .append(&CaptureRecord {
                        exchange_id: 7,
                        sequence,
                        kind: CaptureRecordKind::Performance(
                            transmog_core::performance::PerformanceEvidence {
                                transports: vec![
                                    transmog_core::performance::TransportObservation {
                                        leg: "client".into(),
                                        connection_id: "physical-client".into(),
                                        tunnel_destination: Some("example.invalid:443".into()),
                                        tls_version: Some("TLSv1.3".into()),
                                        tls: Some(transmog_core::TlsEvidence {
                                            server_name: Some("example.invalid".into()),
                                            ..Default::default()
                                        }),
                                        ..Default::default()
                                    },
                                ],
                                ..Default::default()
                            },
                        ),
                    })
                    .unwrap();
            }
            sequence += 1;
            record.sequence = sequence;
            writer.append(&record).unwrap();
        }
        writer.seal().unwrap();
        drop(writer);
        let workspace = app(&root.path().join("source"));
        workspace
            .import_trace(request(source, "source"), Arc::new(|_| {}))
            .await
            .unwrap();
        for format in [
            crate::TraceSaveFormat::SazStrict,
            crate::TraceSaveFormat::SazExtended,
        ] {
            let output = root.path().join(format!("{format:?}.saz"));
            let saved = workspace
                .save_traffic_trace(
                    output.clone(),
                    crate::TraceSaveOptions {
                        format,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(saved.entries, 1);
            assert_eq!(saved.connection_entries, 1);
            let reopened = app(&root.path().join(format!("{format:?}")));
            let imported = reopened
                .import_trace(request(output, "reopen"), Arc::new(|_| {}))
                .await
                .unwrap();
            assert_eq!(imported.trace.sessions, 1);
            let rows = reopened
                .query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].method, "POST");
            let saved = reopened
                .save_traffic_trace(
                    root.path().join(format!("again-{format:?}.saz")),
                    crate::TraceSaveOptions {
                        format,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(saved.entries, 1);
            assert_eq!(saved.connection_entries, 1);
        }
    }

    #[tokio::test]
    async fn opaque_connect_context_survives_repeated_saves_without_losing_recorded_headers() {
        let recorded_counts = [
            ("Transmog-Tunnel-Bytes-Sent", "captured-legacy-count"),
            ("ClientToServerBytes", "captured-sent"),
            ("ServerToClientBytes", "captured-received"),
        ];
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("opaque.saz");
        let mut zip = zip::ZipWriter::new(File::create(&source).unwrap());
        for (name, bytes) in [
            (
                "raw/1_c.txt",
                "CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\nUser-Agent: captured\r\n\r\n",
            ),
            (
                "raw/1_s.txt",
                "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nTransmog-Peer: recorded-value\r\nTransmog-Tunnel-Bytes-Sent: captured-legacy-count\r\nCLIENTTOSERVERBYTES: captured-sent\r\nServerToClientBytes: captured-received\r\n\r\n",
            ),
            (
                "raw/1_m.xml",
                "<Session SID=\"1\" BitFlags=\"1000\"><TunnelInfo BytesEgress=\"456\" BytesIngress=\"123\"/></Session>",
            ),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(bytes.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        for format in [
            crate::TraceSaveFormat::SazStrict,
            crate::TraceSaveFormat::SazExtended,
        ] {
            let mut input = source.clone();
            for generation in 0..3 {
                let workspace = app(&root.path().join(format!("{format:?}-{generation}")));
                workspace
                    .import_trace(request(input, "import"), Arc::new(|_| {}))
                    .await
                    .unwrap();
                let snapshots = workspace
                    .session_service()
                    .catalog()
                    .project_retained(Clone::clone);
                let snapshot = &snapshots[0];
                let head = &snapshot.response_heads[0].head;
                assert_eq!(
                    head.headers.values("Transmog-Peer").next(),
                    Some(b"recorded-value".as_slice())
                );
                assert!(head.headers.values("Transmog-Tunnel").next().is_none());
                for (name, value) in recorded_counts {
                    assert_eq!(
                        head.headers.values(name).next(),
                        Some(value.as_bytes()),
                        "{format:?}, generation {generation}: {name}"
                    );
                }
                assert!(
                    snapshot
                        .performance
                        .transports
                        .iter()
                        .all(|transport| transport.tls.is_none())
                );
                assert_eq!(snapshot.performance.transports[0].bytes_read, Some(123));
                input = root.path().join(format!("{format:?}-{generation}.saz"));
                let saved = workspace
                    .save_traffic_trace(
                        input.clone(),
                        crate::TraceSaveOptions {
                            format,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!((saved.entries, saved.connection_entries), (1, 0));
                let mut archive = transmog_saz::SazArchive::open(
                    Cursor::new(std::fs::read(&input).unwrap()),
                    SazImportLimits::default(),
                )
                .unwrap();
                let indexed = archive.index(|_, _| {}, || false).unwrap();
                let response = indexed.sessions[0].response.as_ref().unwrap();
                assert_eq!(response.headers.values("Transmog-Tunnel").count(), 1);
                assert_eq!(response.headers.values("Transmog-Peer").count(), 1);
                for (name, value) in recorded_counts {
                    assert_eq!(
                        response.headers.values(name).collect::<Vec<_>>(),
                        vec![value.as_bytes()]
                    );
                    assert!(
                        !indexed.sessions[0].metadata.flags["x-transmog-connect-export-headers"]
                            .split(',')
                            .any(|added| added.eq_ignore_ascii_case(name))
                    );
                }
                assert_eq!(response.start_line, "HTTP/1.1 200 Connection Established");
            }
        }
    }

    #[tokio::test]
    #[ignore = "Requires TRANSMOG_TEST_TRACE pointing to a local trace"]
    async fn local_trace_saz_save_roundtrip() {
        let processes = |application: &Application| {
            let mut counts = BTreeMap::new();
            for snapshot in application
                .session_service()
                .catalog()
                .project_retained(Clone::clone)
            {
                if matches!(
                    snapshot.metadata.client_identity,
                    ClientIdentity::LocalProcess { .. }
                ) {
                    let identity =
                        serde_json::to_string(&snapshot.metadata.client_identity).unwrap();
                    *counts.entry(identity).or_insert(0_usize) += 1;
                }
            }
            counts
        };
        let source = PathBuf::from(
            std::env::var_os("TRANSMOG_TEST_TRACE").expect("Set TRANSMOG_TEST_TRACE"),
        );
        let root = tempfile::tempdir().unwrap();
        let workspace = app(&root.path().join("source"));
        let imported = workspace
            .import_trace(request(source, "original"), Arc::new(|_| {}))
            .await
            .unwrap();
        let original_processes = processes(&workspace);
        for format in [
            crate::TraceSaveFormat::SazStrict,
            crate::TraceSaveFormat::SazExtended,
        ] {
            let output = root.path().join(format!("{format:?}.saz"));
            let saved = workspace
                .save_traffic_trace(
                    output.clone(),
                    crate::TraceSaveOptions {
                        format,
                        ..crate::TraceSaveOptions::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(saved.entries, imported.trace.sessions);
            eprintln!(
                "{format:?}: {} entries, {} placeholders, {} bytes",
                saved.entries, saved.placeholder_entries, saved.bytes
            );
            let reopened = app(&root.path().join(format!("{format:?}")));
            let reimported = reopened
                .import_trace(request(output, "reopened"), Arc::new(|_| {}))
                .await
                .unwrap();
            assert_eq!(reimported.trace.sessions, imported.trace.sessions);
            assert_eq!(processes(&reopened), original_processes);
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // Exercise both missing boundaries through SAZ and native saves.
    async fn complete_bodies_without_heads_survive_saz_reimport_and_another_save() {
        let root = tempfile::tempdir().unwrap();
        for missing in [
            ExchangeBoundary::ClientRequest,
            ExchangeBoundary::ClientResponse,
        ] {
            let source = root.path().join(format!("{missing:?}.tmcap"));
            native(&source, Some(b"abc".to_vec()), 3);
            let capture =
                transmog_capture::recover(File::open(&source).unwrap(), CaptureLimits::default())
                    .unwrap();
            let mut writer =
                CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default())
                    .unwrap();
            let mut sequence = 0;
            for mut record in capture.records {
                if record.exchange_id == 0
                    || matches!(&record.kind,
                    CaptureRecordKind::RequestHead { boundary, .. } | CaptureRecordKind::ResponseHead { boundary, .. } if *boundary == missing)
                {
                    continue;
                }
                if matches!(record.kind, CaptureRecordKind::Completed) {
                    for kind in [
                        CaptureRecordKind::BodySegment {
                            boundary: ExchangeBoundary::ClientResponse,
                            byte_count: 3,
                            bytes: Some(b"res".to_vec()),
                            truncated: false,
                        },
                        CaptureRecordKind::Unknown {
                            kind: "body-completed".into(),
                            payload: serde_json::json!({"boundary":"client-request"}),
                        },
                        CaptureRecordKind::Unknown {
                            kind: "body-completed".into(),
                            payload: serde_json::json!({"boundary":"client-response"}),
                        },
                    ] {
                        sequence += 1;
                        writer
                            .append(&CaptureRecord {
                                sequence,
                                exchange_id: 7,
                                kind,
                            })
                            .unwrap();
                    }
                }
                sequence += 1;
                record.sequence = sequence;
                writer.append(&record).unwrap();
            }
            writer.seal().unwrap();
            drop(writer);
            let workspace = app(&root.path().join(format!("source-{missing:?}")));
            workspace
                .import_trace(request(source, "source"), Arc::new(|_| {}))
                .await
                .unwrap();
            for format in [
                crate::TraceSaveFormat::SazStrict,
                crate::TraceSaveFormat::SazExtended,
            ] {
                let output = root.path().join(format!("{missing:?}-{format:?}.saz"));
                workspace
                    .save_traffic_trace(
                        output.clone(),
                        crate::TraceSaveOptions {
                            format,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                let reopened = app(&root.path().join(format!("{missing:?}-{format:?}")));
                reopened
                    .import_trace(request(output, "reopen"), Arc::new(|_| {}))
                    .await
                    .unwrap();
                let saved = root
                    .path()
                    .join(format!("again-{missing:?}-{format:?}.tmcap"));
                reopened
                    .save_traffic_trace(saved.clone(), crate::TraceSaveOptions::default())
                    .await
                    .unwrap();
                let recovered =
                    transmog_capture::recover(File::open(saved).unwrap(), CaptureLimits::default())
                        .unwrap();
                for (boundary, expected) in [
                    (ExchangeBoundary::ClientRequest, b"abc".as_slice()),
                    (ExchangeBoundary::ClientResponse, b"res".as_slice()),
                ] {
                    let bytes = recovered
                        .records
                        .iter()
                        .filter_map(|record| match &record.kind {
                            CaptureRecordKind::BodySegment {
                                boundary: found,
                                bytes: Some(bytes),
                                ..
                            } if *found == boundary => Some(bytes.as_slice()),
                            _ => None,
                        })
                        .flatten()
                        .copied()
                        .collect::<Vec<_>>();
                    assert_eq!(bytes, expected, "{missing:?}/{format:?}/{boundary:?}");
                }
            }
        }
    }

    fn native(path: &std::path::Path, bytes: Option<Vec<u8>>, count: usize) {
        let mut writer =
            CaptureWriter::new(File::create(path).unwrap(), CaptureLimits::default()).unwrap();
        let kinds = [
            CaptureRecordKind::ExchangeStarted {
                client_addr: "192.0.2.5:1234".into(),
                client_identity: ClientIdentity::Remote,
                listener_addr: "0.0.0.0:8888".into(),
                authority: "example.invalid".into(),
                started_unix_nanos: 1_800_000_000_000_000_000,
            },
            CaptureRecordKind::RequestHead {
                boundary: ExchangeBoundary::ClientRequest,
                method: "POST".into(),
                target: "https://example.invalid/path".into(),
                headers: vec![
                    CapturedHeader {
                        name: "Content-Length".into(),
                        value: Some(count.to_string().into_bytes()),
                        original_value_bytes: None,
                    },
                    CapturedHeader {
                        name: "Authorization".into(),
                        value: None,
                        original_value_bytes: None,
                    },
                ],
            },
            CaptureRecordKind::ResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                status: 204,
                headers: Vec::new(),
            },
            CaptureRecordKind::BodySegment {
                boundary: ExchangeBoundary::ClientRequest,
                byte_count: count,
                bytes,
                truncated: false,
            },
            CaptureRecordKind::Completed,
        ];
        writer
            .append(&CaptureRecord {
                sequence: 0,
                exchange_id: 0,
                kind: CaptureRecordKind::Unknown {
                    kind: "trace-metadata".into(),
                    payload: serde_json::json!({"networkContext":"original machine"}),
                },
            })
            .unwrap();
        for (index, kind) in kinds.into_iter().enumerate() {
            writer
                .append(&CaptureRecord {
                    sequence: index as u64 + 1,
                    exchange_id: 7,
                    kind,
                })
                .unwrap();
        }
        writer.seal().unwrap();
    }
    #[tokio::test]
    async fn saved_cancellation_reopens_with_clear_status_details_and_timeline() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.tmcap");
        native(&source, Some(b"abc".to_vec()), 3);
        let records =
            transmog_capture::recover(File::open(source).unwrap(), CaptureLimits::default())
                .unwrap()
                .records;
        for (response_started, manual) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let message = if manual {
                "Request canceled in Transmog."
            } else {
                "The caller closed or reset the request before a response was returned."
            };
            let path = root
                .path()
                .join(format!("cancelled-{response_started}-{manual}.tmcap"));
            let mut writer =
                CaptureWriter::new(File::create(&path).unwrap(), CaptureLimits::default()).unwrap();
            let mut sequence = 0;
            for mut record in records.clone() {
                if matches!(record.kind, CaptureRecordKind::Seal { .. })
                    || (!response_started
                        && matches!(record.kind, CaptureRecordKind::ResponseHead { .. }))
                {
                    continue;
                }
                if matches!(record.kind, CaptureRecordKind::Completed) {
                    record.kind = CaptureRecordKind::Failed {
                        category: "Cancelled".into(),
                        message: message.into(),
                    };
                }
                if record.exchange_id != 0 {
                    sequence += 1;
                    record.sequence = sequence;
                }
                writer.append(&record).unwrap();
            }
            writer.seal().unwrap();
            drop(writer);
            let workspace = app(&root.path().join(format!("app-{response_started}-{manual}")));
            workspace
                .import_trace(request(path, "cancelled"), Arc::new(|_| {}))
                .await
                .unwrap();
            let rows = workspace
                .query_sessions(SessionQueryInput {
                    terminal: Some(true),
                    filters: vec![crate::SessionColumnFilter {
                        column: crate::workspace::TrafficColumn::State,
                        operator: crate::FilterOperator::Equals,
                        value: "cancelled".into(),
                    }],
                    ..SessionQueryInput::default()
                })
                .unwrap()
                .sessions;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].terminal, "cancelled");
            assert_eq!(rows[0].status, response_started.then_some(204));
            let detail = workspace.session_detail(&rows[0].id).unwrap();
            assert_eq!(detail.terminal_state, "cancelled");
            assert!(detail.terminal.starts_with("Cancelled."));
            assert!(detail.terminal.contains(message));
            if manual {
                assert!(!detail.terminal.contains("caller"));
            }
            let snapshot = workspace
                .session_service()
                .catalog()
                .project_retained(Clone::clone)
                .remove(0);
            let timeline = crate::sessions::timeline_row(
                &snapshot,
                SystemTime::now(),
                &TraceRegistry::default(),
            );
            assert_eq!(timeline.terminal, "cancelled");
        }
    }

    #[tokio::test]
    async fn native_body_completion_preserves_chunked_bodies_in_failed_exchanges() {
        let root = tempfile::tempdir().unwrap();
        for (name, samples, finished, expected) in [
            (
                "finished",
                Some(b"abc".to_vec()),
                true,
                crate::BodyAvailability::Complete,
            ),
            (
                "unfinished",
                Some(b"abc".to_vec()),
                false,
                crate::BodyAvailability::Lost,
            ),
            ("omitted", None, true, crate::BodyAvailability::Lost),
        ] {
            let path = root.path().join(format!("{name}.tmcap"));
            native(&path, samples, 3);
            let records =
                transmog_capture::recover(File::open(&path).unwrap(), CaptureLimits::default())
                    .unwrap()
                    .records;
            let mut writer =
                CaptureWriter::new(File::create(&path).unwrap(), CaptureLimits::default()).unwrap();
            for mut record in records {
                if matches!(record.kind, CaptureRecordKind::Seal { .. }) {
                    continue;
                }
                if let CaptureRecordKind::RequestHead { headers, .. } = &mut record.kind {
                    headers.retain(|header| !header.name.eq_ignore_ascii_case(b"content-length"));
                }
                if matches!(record.kind, CaptureRecordKind::Completed) {
                    if finished {
                        writer
                            .append(&CaptureRecord {
                                exchange_id: record.exchange_id,
                                sequence: record.sequence,
                                kind: CaptureRecordKind::Unknown {
                                    kind: "body-completed".into(),
                                    payload: serde_json::json!({"boundary":"client-request"}),
                                },
                            })
                            .unwrap();
                        record.sequence += 1;
                    }
                    record.kind = CaptureRecordKind::Failed {
                        category: "Upstream".into(),
                        message: "connection closed".into(),
                    };
                }
                writer.append(&record).unwrap();
            }
            writer.seal().unwrap();
            drop(writer);
            let workspace = app(&root.path().join(name));
            workspace
                .import_trace(request(path, name), Arc::new(|_| {}))
                .await
                .unwrap();
            let page = workspace
                .query_sessions(SessionQueryInput::default())
                .unwrap();
            let detail = workspace.session_detail(&page.sessions[0].id).unwrap();
            assert_eq!(detail.terminal_state, "failed");
            let body = detail
                .stored_bodies
                .iter()
                .find(|body| body.boundary == "client-request")
                .unwrap();
            assert_eq!(body.availability, expected, "{name}: {body:?}");
        }
    }

    fn saz(path: &std::path::Path) {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, value) in [
            (
                "raw/1_c.txt",
                "POST https://example.invalid/path HTTP/1.1\r\nCookie: secret\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
            ),
            (
                "raw/1_s.txt",
                "HTTP/1.1 404 Custom reason\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhello",
            ),
            (
                "raw/1_m.xml",
                "<Session BitFlags='1'><SessionTimers ClientBeginRequest='2026-10-08T10:00:00Z' ClientDoneResponse='2026-10-08T10:00:00.250Z' DNSLookupTime='12'/><SessionFlags><SessionFlag N='x-clientIP' V='192.0.2.8'/><SessionFlag N='X-ProcessInfo' V='browser.exe:42'/></SessionFlags></Session>",
            ),
        ] {
            zip.start_file(
                name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
            zip.write_all(value.as_bytes()).unwrap();
        }
        std::fs::write(path, zip.finish().unwrap().into_inner()).unwrap();
    }

    #[tokio::test]
    async fn measured_native_import_restores_protocols_reason_and_submillisecond_duration() {
        use transmog_core::performance::{
            Milestone, PerformanceEvidence, ProtocolObservation, TimingPoint,
        };
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("old.tmcap");
        native(&old, Some(vec![1]), 1);
        let recovered =
            transmog_capture::recover(File::open(&old).unwrap(), CaptureLimits::default()).unwrap();
        let path = root.path().join("measured.tmcap");
        let mut writer =
            CaptureWriter::new(File::create(&path).unwrap(), CaptureLimits::default()).unwrap();
        for record in recovered
            .records
            .iter()
            .filter(|record| !matches!(record.kind, CaptureRecordKind::Seal { .. }))
        {
            writer.append(record).unwrap();
        }
        writer
            .append(&CaptureRecord {
                sequence: 6,
                exchange_id: 7,
                kind: CaptureRecordKind::Performance(PerformanceEvidence {
                    work: Vec::new(),
                    points: vec![
                        TimingPoint {
                            milestone: Milestone::RequestHeaders,
                            unix_millis: 1_800_000_000_000,
                            offset_micros: 0,
                        },
                        TimingPoint {
                            milestone: Milestone::ExchangeDone,
                            unix_millis: 1_800_000_000_000,
                            offset_micros: 550,
                        },
                    ],
                    protocols: vec![
                        ProtocolObservation {
                            boundary: "client-request".into(),
                            version: "HTTP/1.0".into(),
                            reason: None,
                        },
                        ProtocolObservation {
                            boundary: "client-response".into(),
                            version: "HTTP/1.0".into(),
                            reason: Some("Custom phrase".into()),
                        },
                    ],
                    transports: vec![],
                }),
            })
            .unwrap();
        writer.seal().unwrap();
        let application = app(root.path());
        application
            .import_trace(request(path, "measured"), Arc::new(|_| {}))
            .await
            .unwrap();
        let rows = application
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions;
        assert_eq!(rows[0].protocol, "HTTP/1.0");
        assert_eq!(rows[0].duration_ms, Some(0));
        let detail = application.session_detail(&rows[0].id).unwrap();
        assert_eq!(detail.performance.elapsed_micros(), Some(550));
        assert_eq!(detail.responses[0].protocol, "HTTP/1.0");
        let command = application
            .request_command(&rows[0].id, RequestCommandFormat::Curl)
            .unwrap();
        assert!(command.text.contains("--http1.0"));
        #[cfg(windows)]
        assert!(
            application
                .request_command(&rows[0].id, RequestCommandFormat::Powershell)
                .unwrap()
                .text
                .contains("[Version]'1.0'")
        );
        assert!(
            application
                .copy_all_headers(&rows[0].id)
                .unwrap()
                .contains("HTTP/1.0 204 Custom phrase")
        );
    }

    fn native_protocol_fixture(
        root: &std::path::Path,
        index: usize,
        client: &str,
        origin: &str,
    ) -> (
        PathBuf,
        Vec<transmog_core::performance::ProtocolObservation>,
    ) {
        use transmog_core::performance::{PerformanceEvidence, ProtocolObservation};
        let path = root.join(format!("source-{index}.tmcap"));
        native(&path, Some(vec![1]), 1);
        let recovered =
            transmog_capture::recover(File::open(&path).unwrap(), CaptureLimits::default())
                .unwrap();
        let measured = root.join(format!("measured-{index}.tmcap"));
        let mut writer =
            CaptureWriter::new(File::create(&measured).unwrap(), CaptureLimits::default()).unwrap();
        let mut sequence = 0;
        for original in recovered
            .records
            .into_iter()
            .filter(|record| !matches!(record.kind, CaptureRecordKind::Seal { .. }))
        {
            let mut record = original;
            sequence += 1;
            record.sequence = sequence;
            writer.append(&record).unwrap();
            let mut upstream = record.clone();
            match &mut upstream.kind {
                CaptureRecordKind::RequestHead { boundary, .. } => {
                    *boundary = ExchangeBoundary::UpstreamRequest;
                }
                CaptureRecordKind::ResponseHead { boundary, .. } => {
                    *boundary = ExchangeBoundary::UpstreamResponse;
                }
                _ => continue,
            }
            sequence += 1;
            upstream.sequence = sequence;
            writer.append(&upstream).unwrap();
        }
        let protocols = [
            ("client-request", client),
            ("client-response", client),
            ("upstream-request", origin),
            ("upstream-response", origin),
        ]
        .map(|(boundary, version)| ProtocolObservation {
            boundary: boundary.into(),
            version: version.into(),
            reason: None,
        })
        .to_vec();
        writer
            .append(&CaptureRecord {
                sequence: sequence + 1,
                exchange_id: 7,
                kind: CaptureRecordKind::Performance(PerformanceEvidence {
                    protocols: protocols.clone(),
                    ..PerformanceEvidence::default()
                }),
            })
            .unwrap();
        writer.seal().unwrap();
        (measured, protocols)
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // Exercise the complete save/reopen disclosure boundary with both canaries.
    async fn native_script_annotations_round_trip_without_live_diagnostics() {
        use transmog_core::intercept::{
            HookEffect, HookEffectAction, HookPhase, InterceptorId, InterceptorIdentity,
            ScriptAnnotation, ScriptReport, ScriptSeverity,
        };
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("annotations.saz");
        saz(&source);
        let imported = app(root.path());
        imported
            .import_trace(request(source, "source"), Arc::new(|_| {}))
            .await
            .unwrap();
        let id = imported
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions[0]
            .id
            .clone();
        let mut snapshot = imported
            .service
            .catalog()
            .get(ExchangeId(crate::inspector::parse_session_id(&id).unwrap()))
            .unwrap();
        snapshot.hook_effects = vec![HookEffect {
            sequence: 1,
            interceptor: InterceptorIdentity {
                id: InterceptorId::new("script/check@2"),
                name: "Check".into(),
                chain_position: 0,
            },
            phase: HookPhase::Completed,
            changed: false,
            action: HookEffectAction::ScriptReport(ScriptReport {
                execution: Some(Box::new(transmog_core::intercept::ScriptExecution {
                    callback: "onCompleted".into(),
                    outcome: transmog_core::intercept::ScriptExecutionOutcome::Succeeded,
                    reason: None,
                })),
                details_omitted: false,
                        logs:serde_json::from_value(serde_json::json!([{
"context":{"revision":"executed-build","callback":"onCompleted","invocation":1,"exchangeId":"1"},
"records":[{"sequence":1,"timeUnixMs":1,"level":"info","text":"ephemeral console canary","frames":[],"truncated":false}],"dropped":0,"incomplete":false
}])).unwrap(),
                exception: Some(serde_json::from_value(serde_json::json!({
                    "exception":{"name":"Error","message":"ephemeral exception canary","frames":[],"unavailable":false},
                    "causes":[],"truncated":false
                })).unwrap()),
                annotations: vec![ScriptAnnotation {
                    note: "Review this response".into(),
                    tags: vec!["needs-review".into()],
                    severity: ScriptSeverity::Warning,
                }],
                diagnostics: vec!["ephemeral detail".into()],
            }),
        }];
        let mut workspace = app(&root.path().join("workspace"));
        workspace.traces = imported.traces.clone();
        workspace
            .service
            .catalog()
            .import_sessions(vec![snapshot])
            .unwrap();
        assert_eq!(
            workspace
                .query_sessions(SessionQueryInput {
                    search: Some("needs-review".into()),
                    limit: Some(1),
                    ..Default::default()
                })
                .unwrap()
                .total_matched,
            1
        );
        let saved = root.path().join("annotations.tmcap");
        workspace
            .save_traffic_trace(
                saved.clone(),
                crate::TraceSaveOptions {
                    format: crate::TraceSaveFormat::Native,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let reopened = app(&root.path().join("reopened"));
        reopened
            .import_trace(request(saved, "annotations"), Arc::new(|_| {}))
            .await
            .unwrap();
        let rows = reopened
            .query_sessions(SessionQueryInput {
                search: Some("NEEDS-REVIEW".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.total_matched, 1);
        let detail = reopened.session_detail(&rows.sessions[0].id).unwrap();
        assert_eq!(detail.script_executions, Vec::new());
        let reports = detail.script_reports;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].script, "script/check@2");
        assert_eq!(reports[0].annotations[0].note, "Review this response");
        assert_eq!(reports[0].diagnostics, [] as [String; 0]);
        assert!(reports[0].exception.is_none());
        assert_eq!(reports[0].logs, Vec::new());
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "Exercises valid annotations and each forged ephemeral payload through native file import."
    )]
    async fn native_import_rejects_forged_ephemeral_script_evidence() {
        use transmog_core::intercept::{
            ScriptAnnotation, ScriptExecution, ScriptExecutionOutcome, ScriptReport, ScriptSeverity,
        };
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base.tmcap");
        native(&base, Some(b"abc".to_vec()), 3);
        let capture =
            transmog_capture::recover(File::open(base).unwrap(), CaptureLimits::default()).unwrap();
        for variant in 0..6 {
            let mut report = ScriptReport {
                annotations: vec![ScriptAnnotation {
                    note: "Saved finding".into(),
                    tags: Vec::new(),
                    severity: ScriptSeverity::Info,
                }],
                ..ScriptReport::default()
            };
            match variant {
                0 => {},
                1 => report.execution = Some(Box::new(ScriptExecution {
                    callback: "onCompleted".into(), outcome: ScriptExecutionOutcome::Skipped,
                    reason: Some("forged-sensitive-execution-reason".into()),
                })),
                2 => report.logs = serde_json::from_value(serde_json::json!([{
                    "context":{"revision":"forged-build","callback":"initializer","invocation":0,"exchangeId":null},
                    "records":[{"sequence":1,"timeUnixMs":1,"level":"info","text":"forged console output","frames":[],"truncated":false}],
                    "dropped":0,"incomplete":false
                }])).unwrap(),
                3 => report.exception = Some(serde_json::from_value(serde_json::json!({
                    "exception":{"name":"Error","message":"forged exception","frames":[],"unavailable":false},
                    "causes":[],"truncated":false
                })).unwrap()),
                4 => report.details_omitted = true,
                5 => report.diagnostics.push("forged runtime diagnostic".into()),
                _ => unreachable!(),
            }
            let source = root.path().join(format!("script-{variant}.tmcap"));
            let mut writer =
                CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default())
                    .unwrap();
            let mut records = capture
                .records
                .iter()
                .filter(|record| !matches!(record.kind, CaptureRecordKind::Seal { .. }))
                .cloned()
                .collect::<Vec<_>>();
            let index = records
                .iter()
                .position(|record| matches!(record.kind, CaptureRecordKind::Completed))
                .unwrap();
            records.insert(
                index,
                CaptureRecord {
                    sequence: 0,
                    exchange_id: 7,
                    kind: CaptureRecordKind::HookEffect {
                        hook_id: "saved-script@1".into(),
                        hook_name: "Saved script".into(),
                        phase: "completed".into(),
                        action: "script-report".into(),
                        changed: false,
                        chain_position: 0,
                        effect_sequence: 1,
                        script_report: Some(report),
                        header_edit: None,
                        body_edit: None,
                        response_snapshot: None,
                    },
                },
            );
            for (index, record) in records.iter_mut().enumerate() {
                record.sequence = u64::try_from(index).unwrap();
                writer.append(record).unwrap();
            }
            writer.seal().unwrap();
            drop(writer);
            let workspace = app(&root.path().join(format!("workspace-{variant}")));
            let result = workspace
                .import_trace(request(source, "script evidence"), Arc::new(|_| {}))
                .await;
            if variant == 0 {
                result.unwrap();
                assert_eq!(
                    workspace
                        .query_sessions(SessionQueryInput::default())
                        .unwrap()
                        .total_matched,
                    1
                );
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .message
                        .contains("Saved script annotations are invalid")
                );
                assert_eq!(
                    workspace
                        .query_sessions(SessionQueryInput::default())
                        .unwrap()
                        .total_matched,
                    0
                );
            }
        }
    }

    #[tokio::test]
    async fn native_save_reopen_preserves_each_protocol_boundary_and_head_family() {
        let root = tempfile::tempdir().unwrap();
        for (index, client, origin) in [
            (0, "HTTP/1.0", "HTTP/3"),
            (1, "HTTP/2", "HTTP/1.1"),
            (2, "HTTP/3", "HTTP/2"),
            (3, "HTTP/2.0", "HTTP/1.1"),
            (4, "HTTP/3.0", "HTTP/2.0"),
        ] {
            let (measured, protocols) = native_protocol_fixture(root.path(), index, client, origin);
            let application = app(root.path());
            application
                .import_trace(request(measured, "protocols"), Arc::new(|_| {}))
                .await
                .unwrap();
            let id = application
                .query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions[0]
                .id
                .clone();
            let snapshot = application
                .service
                .catalog()
                .get(ExchangeId(crate::inspector::parse_session_id(&id).unwrap()))
                .unwrap();
            assert_eq!(snapshot.performance.protocols, protocols);
            let family = |version| match version {
                "HTTP/2" | "HTTP/2.0" => HttpLegVersion::Http2,
                "HTTP/3" | "HTTP/3.0" => HttpLegVersion::Http3,
                _ => HttpLegVersion::Http1,
            };
            for head in &snapshot.request_heads {
                assert_eq!(
                    head.head.source_version,
                    family(if head.boundary == ExchangeBoundary::ClientRequest {
                        client
                    } else {
                        origin
                    })
                );
            }
            for head in &snapshot.response_heads {
                assert_eq!(
                    head.head.source_version,
                    family(if head.boundary == ExchangeBoundary::ClientResponse {
                        client
                    } else {
                        origin
                    })
                );
            }
            let saved = root.path().join(format!("saved-{index}.tmcap"));
            application
                .save_traffic_trace(
                    saved.clone(),
                    crate::TraceSaveOptions {
                        format: crate::TraceSaveFormat::Native,
                        password: None,
                        redact_sensitive_headers: false,
                        include_network_context: false,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let reopened = app(root.path());
            reopened
                .import_trace(request(saved, "reopened"), Arc::new(|_| {}))
                .await
                .unwrap();
            let row = reopened
                .query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions
                .remove(0);
            assert_eq!(row.protocol, client);
            assert_eq!(
                reopened
                    .session_detail(&row.id)
                    .unwrap()
                    .performance
                    .protocols,
                protocols
            );
        }
    }

    #[tokio::test]
    async fn redacted_export_omits_raw_secrets_and_preserves_retained_source() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.saz");
        saz(&source);
        let original = std::fs::read(&source).unwrap();
        let workspace = app(root.path());
        workspace
            .import_trace(request(source.clone(), "privacy"), Arc::new(|_| {}))
            .await
            .unwrap();
        let id = workspace
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions[0]
            .id
            .clone();
        assert!(
            workspace
                .copy_all_headers(&id)
                .unwrap()
                .contains("Cookie: secret")
        );
        let destination = root.path().join("redacted.tmcap");
        workspace
            .save_traffic_trace(
                destination.clone(),
                crate::TraceSaveOptions {
                    format: crate::TraceSaveFormat::Native,
                    password: None,
                    redact_sensitive_headers: true,
                    include_network_context: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(
            !std::fs::read(&destination)
                .unwrap()
                .windows(6)
                .any(|bytes| bytes == b"secret")
        );
        assert_eq!(std::fs::read(&source).unwrap(), original);
        assert!(
            workspace
                .copy_all_headers(&id)
                .unwrap()
                .contains("Cookie: secret")
        );
        let reopened = app(&root.path().join("reopened"));
        reopened
            .import_trace(request(destination, "redacted"), Arc::new(|_| {}))
            .await
            .unwrap();
        let id = reopened
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions[0]
            .id
            .clone();
        assert!(!reopened.copy_all_headers(&id).unwrap().contains("secret"));
        let detail = reopened.session_detail(&id).unwrap();
        assert!(
            detail.requests[0]
                .headers
                .iter()
                .any(|field| field.name == "Cookie" && field.sensitive)
        );
    }

    #[tokio::test]
    async fn saved_merged_workspace_keeps_original_sources_bodies_and_duration() {
        let root = tempfile::tempdir().unwrap();
        let native_path = root.path().join("original.tmcap");
        let saz_path = root.path().join("original.saz");
        native(&native_path, Some(vec![0, 255, 7]), 3);
        saz(&saz_path);
        let workspace = app(root.path());
        workspace
            .import_trace(request(native_path, "native"), Arc::new(|_| {}))
            .await
            .unwrap();
        workspace
            .import_trace(request(saz_path, "saz"), Arc::new(|_| {}))
            .await
            .unwrap();
        let path = root.path().join("merged.tmcap");
        let saved = workspace
            .save_traffic_trace(
                path.clone(),
                crate::TraceSaveOptions {
                    format: crate::TraceSaveFormat::Native,
                    password: None,
                    redact_sensitive_headers: false,
                    include_network_context: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(saved.entries, 2);
        assert_eq!(saved.incomplete_bodies, 0);
        assert_eq!(&std::fs::read(&path).unwrap()[..9], b"TMCAP001\0");
        let reopened = app(&root.path().join("reopened"));
        reopened
            .import_trace(request(path, "merged"), Arc::new(|_| {}))
            .await
            .unwrap();
        let rows = reopened
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions;
        assert_eq!(rows.len(), 2);
        assert_eq!(reopened.trace_metadata_list().len(), 3);
        let native_row = rows
            .iter()
            .find(|row| {
                reopened
                    .trace_metadata(row.trace_id.as_deref().unwrap())
                    .unwrap()
                    .name
                    == "original.tmcap"
            })
            .unwrap();
        let native_context = reopened
            .trace_metadata(native_row.trace_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(native_context.context["networkContext"], "original machine");
        assert_eq!(
            reopened
                .session_detail(&native_row.id)
                .unwrap()
                .original_id
                .as_deref(),
            Some("00000000000000000000000000000007")
        );
        let saz_row = rows
            .iter()
            .find(|row| {
                reopened
                    .trace_metadata(row.trace_id.as_deref().unwrap())
                    .unwrap()
                    .name
                    == "original.saz"
            })
            .unwrap();
        assert_eq!(saz_row.duration_ms, Some(250));
        assert!(
            reopened
                .copy_all_headers(&saz_row.id)
                .unwrap()
                .contains("404 Custom reason")
        );
        assert_eq!(
            reopened.composer_source(&saz_row.id).unwrap().body,
            "616263"
        );
    }

    #[test]
    fn trailer_metadata_is_charged_before_publication() {
        let trailers = HeaderBlock::from_fields(vec![
            HeaderField::try_new(b"X-Trailer".to_vec(), b"value".to_vec()).unwrap(),
        ]);
        let mut budget = MAX_HEAD_BYTES - 4;
        assert!(charge_trailers(&mut budget, &trailers, MAX_HEAD_BYTES).is_err());
    }
    #[tokio::test]
    async fn warning_heavy_imports_keep_bounded_reopenable_source_notes() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("warnings.saz");
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for id in 1..=140 {
            zip.start_file(
                format!("raw/{id}_c.txt"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            write!(
                zip,
                "GET http://example.invalid/{id} HTTP/1.1\r\nContent-Length: 0\r\n\r\n"
            )
            .unwrap();
        }
        std::fs::write(&source, zip.finish().unwrap().into_inner()).unwrap();
        let workspace = app(root.path());
        let imported = workspace
            .import_trace(request(source, "warnings"), Arc::new(|_| {}))
            .await
            .unwrap();
        assert!(imported.trace.notes.len() <= 128);
        assert!(
            imported
                .trace
                .notes
                .last()
                .unwrap()
                .contains("additional source notes omitted")
        );
        let saved = root.path().join("warnings.tmcap");
        workspace
            .save_traffic_trace(saved.clone(), crate::TraceSaveOptions::default())
            .await
            .unwrap();
        let reopened = app(&root.path().join("reopened"));
        reopened
            .import_trace(request(saved, "reopen"), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(
            reopened.service.catalog().project_retained(|_| ()).len(),
            140
        );
    }

    #[tokio::test]
    async fn native_and_extended_saz_preserve_structured_redacted_trailers() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("original.tmcap");
        native(&source, Some(vec![1, 2, 3]), 3);
        let mut recovered =
            transmog_capture::recover(File::open(&source).unwrap(), CaptureLimits::default())
                .unwrap();
        recovered
            .records
            .retain(|record| !matches!(record.kind, CaptureRecordKind::Seal { .. }));
        recovered.records.push(CaptureRecord {
            exchange_id: 7,
            sequence: 6,
            kind: CaptureRecordKind::Trailers {
                boundary: ExchangeBoundary::ClientRequest,
                headers: vec![CapturedHeader {
                    name: b"Cookie".to_vec(),
                    value: Some(b"secret".to_vec()),
                    original_value_bytes: Some(6),
                }],
            },
        });
        let mut writer =
            CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default()).unwrap();
        for record in recovered.records {
            writer.append(&record).unwrap();
        }
        writer.seal().unwrap();
        let workspace = app(root.path());
        workspace
            .import_trace(request(source, "trailers"), Arc::new(|_| {}))
            .await
            .unwrap();
        let saved = root.path().join("saved.tmcap");
        workspace
            .save_traffic_trace(
                saved.clone(),
                crate::TraceSaveOptions {
                    format: crate::TraceSaveFormat::Native,
                    password: None,
                    redact_sensitive_headers: true,
                    ..crate::TraceSaveOptions::default()
                },
            )
            .await
            .unwrap();
        for format in [
            crate::ExportFormat::Native,
            crate::ExportFormat::SazExtended,
        ] {
            let destination = root.path().join(if format == crate::ExportFormat::Native {
                "copy.tmcap"
            } else {
                "copy.saz"
            });
            workspace
                .export_capture(crate::ExportRequest {
                    password: None,
                    source_password: None,
                    source: saved.clone(),
                    destination: destination.clone(),
                    format,
                    max_source_bytes: 64 * 1024 * 1024,
                    redact_sensitive_headers: false,
                })
                .await
                .unwrap();
            let reopened = app(&root.path().join(format!("reopened-{format:?}")));
            reopened
                .import_trace(request(destination, "copy"), Arc::new(|_| {}))
                .await
                .unwrap();
            let row = &reopened
                .query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions[0];
            let snapshot = reopened
                .service
                .catalog()
                .get(ExchangeId(u128::from_str_radix(&row.id, 16).unwrap()))
                .unwrap();
            let field = snapshot
                .bodies
                .iter()
                .find(|body| body.boundary == ExchangeBoundary::ClientRequest)
                .unwrap()
                .trailers
                .as_ref()
                .unwrap()
                .iter()
                .next()
                .unwrap();
            assert!(field.is_redacted());
            assert_eq!(field.original_value_bytes(), Some(6));
        }
    }

    #[tokio::test]
    async fn extended_saz_keeps_merged_sources_and_original_entry_ids() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("original.saz");
        saz(&source);
        let workspace = app(root.path());
        workspace
            .import_trace(request(source, "source"), Arc::new(|_| {}))
            .await
            .unwrap();
        let native_path = root.path().join("workspace.tmcap");
        workspace
            .save_traffic_trace(native_path.clone(), crate::TraceSaveOptions::default())
            .await
            .unwrap();
        let destination = root.path().join("extended.saz");
        workspace
            .export_capture(crate::ExportRequest {
                password: None,
                source_password: None,
                source: native_path,
                destination: destination.clone(),
                format: crate::ExportFormat::SazExtended,
                max_source_bytes: 64 * 1024 * 1024,
                redact_sensitive_headers: true,
            })
            .await
            .unwrap();
        let reopened = app(&root.path().join("reopened"));
        reopened
            .import_trace(request(destination, "extended"), Arc::new(|_| {}))
            .await
            .unwrap();
        let row = &reopened
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions[0];
        let detail = reopened.session_detail(&row.id).unwrap();
        assert_eq!(detail.original_id.as_deref(), Some("1"));
        assert_eq!(
            reopened
                .trace_metadata(row.trace_id.as_deref().unwrap())
                .unwrap()
                .name,
            "original.saz"
        );
        assert_eq!(row.duration_ms, Some(250));
        assert!(
            reopened
                .copy_all_headers(&row.id)
                .unwrap()
                .contains("404 Custom reason")
        );
        assert!(
            !reopened
                .copy_all_headers(&row.id)
                .unwrap()
                .contains("secret")
        );
        assert_eq!(reopened.composer_source(&row.id).unwrap().body, "616263");
    }

    #[tokio::test]
    async fn workspace_save_marks_missing_bodies_excludes_removed_rows_and_preserves_existing_files_on_failure()
     {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.tmcap");
        native(&source, None, 3);
        let workspace = app(root.path());
        workspace
            .import_trace(request(source, "missing"), Arc::new(|_| {}))
            .await
            .unwrap();
        let destination = root.path().join("missing.tmcap");
        let report = workspace
            .save_traffic_trace(
                destination.clone(),
                crate::TraceSaveOptions {
                    format: crate::TraceSaveFormat::Native,
                    password: None,
                    redact_sensitive_headers: false,
                    include_network_context: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report.incomplete_bodies, 1);
        let reopened = app(&root.path().join("reopened"));
        reopened
            .import_trace(request(destination, "missing-save"), Arc::new(|_| {}))
            .await
            .unwrap();
        let rows = reopened
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions;
        assert!(
            reopened
                .request_command(&rows[0].id, RequestCommandFormat::Curl)
                .unwrap()
                .body_file_required
        );
        reopened
            .remove_traffic_entries(&[rows[0].id.clone()], false)
            .await
            .unwrap();
        let empty = reopened
            .save_traffic_trace(
                root.path().join("empty.tmcap"),
                crate::TraceSaveOptions {
                    format: crate::TraceSaveFormat::Native,
                    password: None,
                    redact_sensitive_headers: false,
                    include_network_context: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(empty.entries, 0);
        let good = root.path().join("good.tmcap");
        native(&good, Some(vec![0, 255, 7]), 3);
        let workspace = app(&root.path().join("changed"));
        workspace
            .import_trace(request(good.clone(), "changed"), Arc::new(|_| {}))
            .await
            .unwrap();
        let output = root.path().join("existing.tmcap");
        std::fs::write(&output, b"keep original").unwrap();
        std::fs::write(
            &good,
            vec![0u8; usize::try_from(std::fs::metadata(&good).unwrap().len()).unwrap()],
        )
        .unwrap();
        assert!(
            workspace
                .save_traffic_trace(
                    output.clone(),
                    crate::TraceSaveOptions {
                        format: crate::TraceSaveFormat::Native,
                        password: None,
                        redact_sensitive_headers: false,
                        include_network_context: false,
                        ..Default::default()
                    }
                )
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(output).unwrap(), b"keep original");
    }

    #[test]
    fn imported_saz_transports_reserve_the_saved_connection_context_budget() {
        let transports = [transmog_core::performance::TransportObservation {
            leg: "upstream".into(),
            connection_id: "fixture-connection".into(),
            ..Default::default()
        }];
        let old_charge = 2 * serde_json::to_vec(&transports).unwrap().len();
        let context_charge =
            transmog_capture::connection_context_index_bytes(&transports[0]).unwrap();
        assert!(context_charge > old_charge);
        let mut budget = MAX_HEAD_BYTES - context_charge;
        charge_saz_transport_index(&mut budget, &transports, MAX_HEAD_BYTES).unwrap();
        assert_eq!(budget, MAX_HEAD_BYTES);

        let mut budget = MAX_HEAD_BYTES - old_charge;
        assert!(charge_saz_transport_index(&mut budget, &transports, MAX_HEAD_BYTES).is_err());
    }

    #[test]
    fn native_provenance_prioritizes_structured_heads_over_optional_saz_evidence() {
        let mut payload = serde_json::json!({ "source": {
            "traceId": "fixture",
            "originalId": "1",
            "rawHeaders": null,
            "sazSource": { "session": 1 },
            "timings": {},
            "protocolKnown": true,
            "targetKnown": true,
            "diagnostics": [],
        }});
        let required = serde_json::to_vec(&payload).unwrap().len();
        payload["source"]["rawHeaders"] = serde_json::json!({"base64": "6Q=="});
        let value = "\\".repeat(256);
        let metric_bytes =
            "FixtureMetric".len() + value.len() + std::mem::size_of::<(String, String)>();
        payload["source"]["sazSource"]["metrics"] = serde_json::json!({"FixtureMetric": value});
        let annotation_bytes =
            "ui-comments".len() + value.len() + std::mem::size_of::<(String, String)>();
        payload["source"]["sazSource"]["annotations"] = serde_json::json!({"ui-comments": value});
        let mut budget = NativeIndex {
            used: MAX_HEAD_BYTES - required - 2,
            limit: MAX_HEAD_BYTES,
        };
        let mut optional = NativeSazEvidenceBudget::new(MAX_HEAD_BYTES);
        let mut saved = read_native_provenance(payload, &mut budget, &mut optional).unwrap();
        assert_eq!(budget.used, MAX_HEAD_BYTES - 2);
        assert_eq!(saved.source.raw_headers.as_ref().unwrap().stored_len(), 4);
        assert_eq!(
            saved.source.saz_source.as_ref().unwrap().metrics["FixtureMetric"],
            value
        );
        assert_eq!(
            saved.source.saz_source.as_ref().unwrap().annotations["ui-comments"],
            value
        );
        assert_eq!(
            optional.remaining,
            MAX_HEAD_BYTES - 4 - metric_bytes - annotation_bytes
        );
        let mut available = NativeSazEvidenceBudget::new(budget.limit - budget.used);
        available.retain(&mut saved.source);
        assert!(available.omitted_raw_headers);
        assert!(available.omitted_metrics);
        assert!(available.omitted_annotations);
        assert!(saved.source.raw_headers.is_none());
        assert!(saved.source.saz_source.as_ref().unwrap().metrics.is_empty());
        assert!(
            saved
                .source
                .saz_source
                .as_ref()
                .unwrap()
                .annotations
                .is_empty()
        );
        assert_eq!(saved.source.saz_source.as_ref().unwrap().session, Some(1));
        assert_eq!(available.remaining, 2);
    }

    #[tokio::test]
    async fn netlog_publishes_when_the_shared_viewer_index_budget_is_full() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("full-index.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"constants\",\"constants\":{}}\n",
                "{\"type\":\"event\",\"event\":{\"type\":\"URL_REQUEST_START_JOB\",\"phase\":\"PHASE_BEGIN\",\"source\":{\"id\":1,\"type\":\"URL_REQUEST\"},\"params\":{\"url\":\"https://example.invalid/\"}}}\n",
                "{\"type\":\"end\"}\n",
            ),
        )
        .unwrap();
        let application = app(root.path());
        {
            let mut state = application.traces.lock();
            state.index_bytes = MAX_HEAD_BYTES * 2;
            state.metadata_bytes = MAX_HEAD_BYTES;
        }
        let imported = application
            .import_trace(request(path, "netlog-full-index"), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(imported.trace.sessions, 1);
        assert_eq!(application.trace_metadata_list().len(), 1);
    }

    #[tokio::test]
    async fn local_imports_do_not_require_a_bounded_source_slot() {
        let root = tempfile::tempdir().unwrap();
        let application = app(root.path());
        let capture = root.path().join("source.tmcap");
        native(&capture, Some(vec![1]), 1);
        let source = application
            .import_trace(request(capture.clone(), "first"), Arc::new(|_| {}))
            .await
            .unwrap()
            .trace;
        {
            let mut state = application.traces.lock();
            for index in 1..9_999 {
                let id = format!("saved-{index}");
                state.metadata.insert(
                    id.clone(),
                    TraceMetadataView {
                        context_truncated: false,
                        id,
                        ..source.clone()
                    },
                );
            }
            state.recount_metadata_bytes();
        }
        let path = root.path().join("events.netlog");
        std::fs::write(&path, r#"{"constants":{},"events":[]}"#).unwrap();
        application
            .import_trace(request(path.clone(), "one"), Arc::new(|_| {}))
            .await
            .unwrap();
        application
            .import_trace(request(capture.clone(), "last-slot"), Arc::new(|_| {}))
            .await
            .unwrap();
        application
            .import_trace(request(capture, "over-limit"), Arc::new(|_| {}))
            .await
            .unwrap();
        application
            .import_trace(request(path, "two"), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(application.traces.lock().metadata.len(), 10_003);
    }

    #[tokio::test]
    async fn netlog_charges_leave_capacity_for_other_imports_and_markers() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large.netlog");
        std::fs::write(
            &path,
            r#"{"constants":{"timeTickOffset":"1767225600000"},"events":[{"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":"1","source":{"id":1,"type":"URL_REQUEST"},"params":{"url":"https://example.invalid/"}}]}"#,
        )
        .unwrap();
        let application = app(root.path());
        let browser = application
            .import_trace(request(path, "large-netlog"), Arc::new(|_| {}))
            .await
            .unwrap()
            .trace;
        {
            let mut state = application.traces.lock();
            // Model a retained NetLog large enough to exhaust both viewer budgets.
            state.index_bytes = MAX_HEAD_BYTES * 2;
            state.index_batches[0].bytes = state.index_bytes;
            state.metadata_bytes = MAX_HEAD_BYTES;
            let bytes = state.metadata_bytes;
            state
                .unbounded_metadata_charges
                .insert(browser.id.clone(), bytes);
        }
        let path = root.path().join("other.tmcap");
        native(&path, Some(vec![1]), 1);
        let imported = application
            .import_trace(request(path, "other-trace"), Arc::new(|_| {}))
            .await
            .unwrap()
            .trace;
        for source in [&imported, &browser] {
            let ids = application.traces.group_entries(&source.id).unwrap();
            let exchange = format!("{:032x}", ids[0].0);
            let review = application
                .add_trace_marker(&exchange, "request", "Review".into())
                .unwrap();
            assert_eq!(review.added_markers, 1);
        }
    }

    #[tokio::test]
    async fn local_import_and_export_review_accept_large_catalogs() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("trace.tmcap");
        native(&path, Some(vec![1]), 1);
        let application = app(root.path());
        application.traces.lock().index_bytes = MAX_HEAD_BYTES * 2;
        application
            .import_trace(request(path, "full-index"), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(application.review_traffic_export(None).unwrap().entries, 1);
        assert_eq!(application.trace_metadata_list().len(), 1);
    }

    #[tokio::test]
    async fn imported_large_body_loads_as_streamed_composer_source_and_spools_exact_bytes() {
        use std::io::Read;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large.tmcap");
        let count = 5 * 1024 * 1024 + 123;
        native(&path, Some(vec![0; count]), count);
        let app = app(root.path());
        app.import_trace(request(path, "large-replay"), Arc::new(|_| {}))
            .await
            .unwrap();
        let rows = app
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions;
        let source = app.composer_source(&rows[0].id).unwrap();
        assert!(source.body_available && source.body_streamed);
        assert_eq!(source.body, "");
        assert_eq!(source.body_bytes, Some(count as u64));
        let snapshot = app
            .prepare_request_file(&rows[0].id)
            .unwrap()
            .into_replay_snapshot(
                transmog_core::intercept::ExchangeCancellation::new(),
                u64::MAX,
            )
            .await
            .unwrap();
        assert_eq!(snapshot.0.len(), count);
        let mut file = snapshot.0.reader(0);
        let mut bytes = [1; 8192];
        let mut read = 0;
        loop {
            let count = file.read(&mut bytes).unwrap();
            if count == 0 {
                break;
            }
            assert!(bytes[..count].iter().all(|byte| *byte == 0));
            read += count;
        }
        assert_eq!(read, count);
    }

    #[tokio::test]
    async fn native_import_preserves_provenance_unknowns_and_body_sources() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("trace.tmg");
        native(&path, Some(vec![0, 255, 7]), 3);
        let app = app(root.path());
        let first = app
            .import_trace(request(path.clone(), "one"), Arc::new(|_| {}))
            .await
            .unwrap();
        let second = app
            .import_trace(request(path, "two"), Arc::new(|_| {}))
            .await
            .unwrap();
        let rows = app
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions;
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].id, rows[1].id);
        assert_ne!(first.trace.id, second.trace.id);
        assert_eq!(rows[0].trace_id.as_deref(), Some(first.trace.id.as_str()));
        assert_eq!(rows[0].duration_ms, None);
        assert_eq!(rows[0].protocol, "Unavailable");
        let detail = app.session_detail(&rows[0].id).unwrap();
        assert_eq!(detail.source_ip.as_deref(), Some("192.0.2.5"));
        assert_eq!(detail.requests[0].headers[1].field_bytes, None);
        assert_eq!(first.trace.context["networkContext"], "original machine");
        assert_eq!(app.composer_source(&rows[0].id).unwrap().body, "00ff07");
        assert!(
            app.request_command(&rows[0].id, RequestCommandFormat::Curl)
                .unwrap()
                .body_file_required
        );
        if cfg!(windows) {
            assert!(
                !app.request_command(&rows[0].id, RequestCommandFormat::Powershell)
                    .unwrap()
                    .body_file_required
            );
        }
        assert!(!root.path().join("cache").exists());
    }

    #[tokio::test]
    async fn encrypted_native_save_reopens_lazily_and_wrong_password_publishes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("plain.tmcap");
        native(&source, Some(b"private payload".to_vec()), 15);
        let original = app(root.path());
        original
            .import_trace(request(source, "source"), Arc::new(|_| {}))
            .await
            .unwrap();
        let encrypted = root.path().join("encrypted.tmcap");
        let password = transmog_capture::CapturePassword::new("secret phrase".into());
        original
            .save_traffic_trace(
                encrypted.clone(),
                crate::TraceSaveOptions {
                    format: crate::TraceSaveFormat::Native,
                    password: Some(password.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let bytes = std::fs::read(&encrypted).unwrap();
        assert!(!bytes.windows(15).any(|part| part == b"private payload"));
        let reopened = app(root.path());
        assert!(
            reopened
                .import_trace(
                    request(encrypted.clone(), "missing-password"),
                    Arc::new(|_| {})
                )
                .await
                .is_err()
        );
        let mut input = request(encrypted.clone(), "wrong-password");
        input.password = Some(transmog_capture::CapturePassword::new("incorrect".into()));
        assert!(
            reopened
                .import_trace(input, Arc::new(|_| {}))
                .await
                .is_err()
        );
        assert_eq!(
            reopened
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap()
                .sessions,
            [] as [crate::SessionSummary; 0]
        );
        let mut input = request(encrypted, "correct-password");
        input.password = Some(password);
        reopened
            .import_trace(input, Arc::new(|_| {}))
            .await
            .unwrap();
        let rows = reopened
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions;
        let id =
            transmog_core::intercept::ExchangeId(u128::from_str_radix(&rows[0].id, 16).unwrap());
        let range = reopened
            .body_store()
            .unwrap()
            .read_range(id, ExchangeBoundary::ClientRequest, 0, 64)
            .unwrap();
        assert_eq!(range.bytes, b"private payload");
        assert!(!root.path().join("cache").exists());
    }

    #[tokio::test]
    async fn encrypted_saz_export_import_keeps_passwords_transient() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.tmcap");
        native(&source, Some(b"private payload".to_vec()), 15);
        let exporter = app(root.path());
        let password = transmog_capture::CapturePassword::new("secret".into());
        let destination = root.path().join("protected.saz");
        exporter
            .export_capture(crate::ExportRequest {
                source_password: None,
                password: Some(password.clone()),
                redact_sensitive_headers: false,
                source,
                destination: destination.clone(),
                format: crate::ExportFormat::SazExtended,
                max_source_bytes: 64 * 1024 * 1024,
            })
            .await
            .unwrap();
        let reopened = app(root.path());
        let error = reopened
            .import_trace(request(destination.clone(), "missing"), Arc::new(|_| {}))
            .await
            .unwrap_err();
        assert_eq!(error.category, crate::ErrorCategory::PasswordRequired);
        let mut input = request(destination, "password");
        input.password = Some(password);
        reopened
            .import_trace(input, Arc::new(|_| {}))
            .await
            .unwrap();
        let rows = reopened
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions;
        let id =
            transmog_core::intercept::ExchangeId(u128::from_str_radix(&rows[0].id, 16).unwrap());
        assert_eq!(
            reopened
                .body_store()
                .unwrap()
                .read_range(id, ExchangeBoundary::ClientRequest, 0, 64)
                .unwrap()
                .bytes,
            b"private payload"
        );
        assert!(!root.path().join("cache").exists());
    }

    #[tokio::test]
    async fn missing_native_body_is_not_a_replayable_empty_body() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("trace.tmg");
        native(&path, None, 3);
        let app = app(root.path());
        app.import_trace(request(path, "lost"), Arc::new(|_| {}))
            .await
            .unwrap();
        let id = app
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions[0]
            .id
            .clone();
        assert!(!app.composer_source(&id).unwrap().body_available);
        let copied = app.copy_all_headers(&id).unwrap();
        assert!(copied.contains("HTTP/[unavailable] 204"));
        assert!(!copied.contains("No Content"));
        let command = app
            .request_command(&id, RequestCommandFormat::Curl)
            .unwrap();
        assert!(command.body_file_required);
        assert!(!command.body_file_available);
    }

    #[tokio::test]
    async fn saz_import_dechunks_for_direct_copy_and_keeps_original_heads_and_timing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("trace.SAZ");
        saz(&path);
        let app = app(root.path());
        let result = app
            .import_trace(request(path, "saz"), Arc::new(|_| {}))
            .await
            .unwrap();
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        let row = &app
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions[0];
        assert_eq!(row.duration_ms, Some(250));
        let command = app
            .request_command(&row.id, RequestCommandFormat::Curl)
            .unwrap();
        assert!(!command.body_file_required);
        assert!(command.text.contains("abc"));
        assert_eq!(app.composer_source(&row.id).unwrap().body, "616263");
        let headers = app.copy_all_headers(&row.id).unwrap();
        assert!(headers.contains("\r\n\r\n\r\nHTTP/1.1 404 Custom reason"));
        assert!(headers.contains("Cookie: secret"));
        assert_eq!(
            app.session_detail(&row.id).unwrap().saved_evidence["DNSLookupTime"],
            "12"
        );
    }

    #[tokio::test]
    async fn cancellation_and_corruption_publish_no_partial_batch() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("trace.tmg");
        native(&path, Some(vec![1, 2, 3]), 3);
        let app = app(root.path());
        let registry = app.traces.clone();
        assert!(
            app.import_trace(
                request(path.clone(), "cancel"),
                Arc::new(move |_| registry.cancel("cancel"))
            )
            .await
            .is_err()
        );
        assert!(app.trace_metadata_list().is_empty());
        assert_eq!(
            app.query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions,
            [] as [crate::SessionSummary; 0]
        );
        let mut bytes = std::fs::read(&path).unwrap();
        let end = bytes.len() - 1;
        bytes[end] ^= 255;
        std::fs::write(&path, bytes).unwrap();
        assert!(
            app.import_trace(request(path, "corrupt"), Arc::new(|_| {}))
                .await
                .is_err()
        );
        assert!(app.trace_metadata_list().is_empty());
    }
}
