//! Streaming snapshots of the retained Traffic workspace, with original sources.
use crate::{
    AppError, Application, BodyStore, ErrorCategory,
    traces::{
        OBSERVED_CLIENT_IP_KIND, RequestHeadGaps, TraceEntry, TraceRegistry, recorded_socket_ip,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use transmog_capture::{
    BREAKPOINT_PREVIEW_EVIDENCE_KIND, BreakpointPreviewEffects, CaptureLimits, CaptureRecord,
    CaptureRecordKind, CaptureWriter, CapturedHeader, breakpoint_local_response_record_kind,
    compatible_body_edit_report, message_admission_record_kind,
};
use transmog_core::{HeaderBlock, observe::ExchangeBoundary};
use transmog_session::{SessionSnapshot, SessionTerminal};

/// Explicit save choices; collection is always opt-in.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TraceSaveOptions {
    /// Optional frozen selection from explicit export review. Omitted saves all retained traffic.
    #[serde(default)]
    pub review_id: Option<String>,
    /// Keep original source notes, incident markers and optional capture context in this copy.
    #[serde(default = "include_context")]
    pub include_original_context: bool,
    /// Override marker inclusion independently of other source context.
    #[serde(default)]
    pub include_markers: Option<bool>,
    /// Native trace, SAZ archive, or standard HTTP Archive.
    #[serde(default)]
    pub format: TraceSaveFormat,
    /// Password for opt-in per-frame AES-256-GCM encryption.
    #[serde(default)]
    pub password: Option<transmog_capture::CapturePassword>,
    /// Omit sensitive header values from this copy; retained evidence is unchanged.
    #[serde(default)]
    pub redact_sensitive_headers: bool,
    /// Collect network configuration from this computer when saving.
    #[serde(default)]
    pub include_network_context: bool,
}
fn include_context() -> bool {
    true
}

fn project_sources(
    sources: &[crate::traces::TraceMetadataView],
    context: bool,
    markers: bool,
    redact: bool,
    included: &HashMap<String, HashSet<String>>,
    traces: &TraceRegistry,
) -> Result<Vec<crate::traces::TraceMetadataView>, AppError> {
    sources
        .iter()
        .map(|original| {
            let mut source = original.clone();
            if !context {
                source.context = serde_json::json!({});
                source.path = PathBuf::new();
                source.notes = vec!["Capture details omitted from this copy.".into()];
                if markers {
                    for key in ["incidentMarkers", "markerReview", "captureRunId"] {
                        if let Some(value) = original.context.get(key) {
                            source.context[key] = value.clone();
                        }
                    }
                }
            } else if !markers && let Some(object) = source.context.as_object_mut() {
                object.remove("incidentMarkers");
                object.remove("markerReview");
            }
            if let Some(summary) = source
                .context
                .get_mut("netlog")
                .and_then(serde_json::Value::as_object_mut)
            {
                summary.remove("originalEventsAvailable");
                let selected = included.get(&source.id);
                let keep = |id: &str| selected.is_some_and(|requests| requests.contains(id));
                if let Some((evidence, ids)) =
                    traces.netlog_source_evidence(&source.id).zip(selected)
                {
                    let requests = evidence.saved_observations(ids)?;
                    summary.insert("requests".into(), serde_json::Value::Object(requests));
                    summary.insert("requestEvidenceLimited".into(), false.into());
                } else if let Some(requests) = summary
                    .get_mut("requests")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    requests.retain(|id, _| keep(id));
                }
                for section in ["dns", "connections"] {
                    for row in summary
                        .get_mut(section)
                        .and_then(serde_json::Value::as_array_mut)
                        .into_iter()
                        .flatten()
                    {
                        if let Some(links) = row
                            .get_mut("originalRequestIds")
                            .and_then(serde_json::Value::as_array_mut)
                        {
                            links.retain(|id| id.as_str().is_some_and(keep));
                        }
                    }
                }
            }
            if context && redact {
                crate::netlog_evidence::redact_netlog_context(&mut source.context);
            }
            Ok(source)
        })
        .collect()
}
impl Default for TraceSaveOptions {
    fn default() -> Self {
        Self {
            review_id: None,
            include_original_context: true,
            include_markers: None,
            format: TraceSaveFormat::default(),
            password: None,
            redact_sensitive_headers: false,
            include_network_context: false,
        }
    }
}
/// Formats offered by Save trace. `NetLog` is import-only.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum TraceSaveFormat {
    /// Full-fidelity native capture.
    #[default]
    Native,
    /// HAR 1.2 HTTP exchanges and decoded response bodies.
    Har,
    /// Conventional SAZ for compatibility with other tools.
    SazStrict,
    /// SAZ with original source associations and additional evidence.
    SazExtended,
}
/// Result of saving the whole retained workspace.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceSaveResult {
    /// User-selected destination.
    pub destination: PathBuf,
    /// Number of saved exchanges, across every page and filter.
    pub entries: usize,
    /// Size of the finished file.
    pub bytes: u64,
    /// Number of unavailable or incomplete body boundaries.
    pub incomplete_bodies: usize,
    /// Entries whose missing HTTP heads were labeled with SAZ placeholders.
    pub placeholder_entries: usize,
    /// Additional generated CONNECT rows describing recorded connection evidence.
    pub connection_entries: usize,
    /// Incident markers omitted by the selected privacy/format projection.
    pub omitted_incident_markers: usize,
}

/// Observable save work; zero total denotes an indeterminate phase.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceSaveProgress {
    /// Preparing, writing, converting, or finalizing the saved trace.
    pub phase: String,
    /// Entries completed in this phase.
    pub completed: usize,
    /// Entries in this phase, or zero while the amount of work is unknown.
    pub total: usize,
}

pub(crate) type Progress = dyn Fn(TraceSaveProgress) + Send + Sync;

#[derive(Clone, Copy)]
pub(crate) enum DestinationPolicy {
    Replace,
    CreateNew,
}

pub(crate) enum SaveScope {
    Traffic,
    Workspace,
    LiveWorkspace(crate::WorkspaceComposerResponses),
    Checkpoint,
}

impl DestinationPolicy {
    pub(crate) fn publish(
        self,
        temporary: tempfile::NamedTempFile,
        destination: &Path,
    ) -> Result<(), AppError> {
        let result = match self {
            Self::Replace => temporary.persist(destination),
            Self::CreateNew => temporary.persist_noclobber(destination),
        };
        result.map(drop).map_err(|failure| {
            if matches!(self, Self::CreateNew)
                && failure.error.kind() == std::io::ErrorKind::AlreadyExists
            {
                AppError::new(
                    ErrorCategory::Conflict,
                    "A file already exists at this destination. Choose another capture name or retry.",
                    true,
                )
            } else {
                error("Trace could not be saved at this destination")
            }
        })
    }
}

pub(crate) fn notify(progress: &Progress, phase: &str, completed: usize, total: usize) {
    progress(TraceSaveProgress {
        phase: phase.into(),
        completed,
        total,
    });
}

pub(crate) fn export_sessions<'a>(
    application: &Application,
    store: &'a BodyStore,
    selected: Option<&HashSet<String>>,
    scope: &SaveScope,
) -> (
    Vec<crate::body_store::ExportBodies<'a>>,
    Vec<SessionSnapshot>,
) {
    let catalog = application.session_service().catalog();
    let mut ids = catalog.ordered_visible_ids();
    if let Some(selected) = selected {
        ids.retain(|id| selected.contains(&format!("{:032x}", id.0)));
    }
    let bodies = store.export_bodies(&ids);
    let sessions = ids
        .into_iter()
        .filter_map(|id| {
            let mut snapshot = catalog.get(id)?;
            if let SaveScope::LiveWorkspace(responses) = scope
                && snapshot.imported
                && !responses.contains_key(&id)
            {
                return None;
            }
            for body in &mut snapshot.bodies {
                body.retained_prefix = bytes::Bytes::new();
            }
            Some(snapshot)
        })
        .collect();
    (bodies, sessions)
}

pub(crate) async fn save(
    application: Application,
    destination: PathBuf,
    options: TraceSaveOptions,
    policy: DestinationPolicy,
    scope: SaveScope,
    progress: std::sync::Arc<Progress>,
) -> Result<TraceSaveResult, AppError> {
    let expected = match options.format {
        TraceSaveFormat::Native if matches!(scope, SaveScope::Checkpoint) => "tmstate",
        TraceSaveFormat::Native => "tmcap",
        TraceSaveFormat::Har => "har",
        TraceSaveFormat::SazStrict | TraceSaveFormat::SazExtended => "saz",
    };
    if !destination
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected))
    {
        return Err(error(
            "The filename extension must match the selected trace format",
        ));
    }
    if options.format == TraceSaveFormat::Har
        && (options.password.is_some() || options.include_network_context)
    {
        return Err(error(
            "HAR has no encryption or network-configuration option; choose TMCap for those options",
        ));
    }
    notify(progress.as_ref(), "preparing", 0, 0);
    let network = if options.include_network_context {
        Some(transmog_network::context::collect_for("trace-save").await)
    } else {
        None
    };
    tokio::task::spawn_blocking(move || {
        write(
            &application,
            destination,
            network.as_ref(),
            options,
            policy,
            &scope,
            progress.as_ref(),
        )
    })
    .await
    .map_err(|_| error("Trace save worker failed"))?
}
#[allow(clippy::too_many_lines)] // Keep each bounded review/save transaction auditable together.
fn write(
    application: &Application,
    destination: PathBuf,
    network: Option<&transmog_network::context::NetworkContext>,
    options: TraceSaveOptions,
    policy: DestinationPolicy,
    scope: &SaveScope,
    progress: &Progress,
) -> Result<TraceSaveResult, AppError> {
    // Exports are copies. Native overwrite consent must never replace loaded evidence.
    if !matches!(scope, SaveScope::Checkpoint)
        && let Ok(target) = std::fs::canonicalize(&destination)
        && application
            .traces
            .list()
            .iter()
            .any(|source| std::fs::canonicalize(&source.path).is_ok_and(|path| path == target))
    {
        return Err(error(
            "Choose a new filename; an imported original cannot be overwritten",
        ));
    }
    let review = application.export_scope(options.review_id.as_deref())?;
    let redact = options.redact_sensitive_headers;
    let password = options.password;
    let format = options.format;
    let mut original_sources = application
        .traces
        .marker_export_sources(review.as_deref())?;
    if matches!(scope, SaveScope::LiveWorkspace(_)) {
        original_sources.retain(|source| source.id == "live");
    }
    if matches!(scope, SaveScope::Checkpoint) {
        // Restoring a snapshot adds an import wrapper around its original sources.
        // Keep its user annotations, but don't nest empty wrappers on every restart.
        original_sources.retain(|source| {
            source.path != destination
                || source
                    .context
                    .get("incidentMarkers")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|markers| !markers.is_empty())
        });
    }
    let marker_count = original_sources
        .iter()
        .map(|s| {
            s.context
                .get("incidentMarkers")
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len)
        })
        .sum::<usize>();
    let include_markers = options
        .include_markers
        .unwrap_or(options.include_original_context);
    let omitted_markers = if include_markers
        && matches!(
            format,
            TraceSaveFormat::Native | TraceSaveFormat::SazExtended
        ) {
        0
    } else {
        marker_count
    };
    if !destination.is_absolute() || destination.file_name().is_none() {
        return Err(error("Choose an absolute trace destination"));
    }
    if format == TraceSaveFormat::Har {
        if password.is_some() || network.is_some() {
            return Err(error(
                "HAR has no encryption or network-configuration option; choose TMCap for those options",
            ));
        }
        let mut result = crate::trace_har::write(
            application,
            destination,
            redact,
            progress,
            review.as_deref().map(|r| &r.ids),
            policy,
        )?;
        result.omitted_incident_markers = omitted_markers;
        return Ok(result);
    }
    let store = application
        .body_store
        .as_ref()
        .ok_or_else(|| error("Body retention is not configured"))?;
    store
        .flush()
        .map_err(|_| error("Body metadata is temporarily unavailable"))?;
    let (bodies, sessions) =
        export_sessions(application, store, review.as_ref().map(|r| &r.ids), scope);
    if review.as_ref().is_some_and(|review| {
        sessions.len() != review.ids.len() || original_sources.len() != review.sources.len()
    }) {
        return Err(error("Export evidence changed; review the selection again"));
    }
    let browser_sources = original_sources
        .iter()
        .filter(|s| options.include_original_context && s.context["netlog"].is_object())
        .map(|s| s.id.as_str())
        .collect();
    let included_requests = application
        .traces
        .included_netlog_requests(&sessions, &browser_sources);
    if matches!(scope, SaveScope::Checkpoint) {
        // A request-bearing log belongs to its visible requests for retention.
        // Capture-level notes and logs recorded without requests have independent lifetimes.
        original_sources.retain(|source| {
            !source.context["netlog"].is_object()
                || source.is_requestless_netlog()
                || included_requests.contains_key(&source.id)
                || source.context["incidentMarkers"]
                    .as_array()
                    .is_some_and(|markers| !markers.is_empty())
        });
    }
    let native_netlog_copy = format == TraceSaveFormat::Native
        && original_sources
            .iter()
            .any(|source| source.format == "netlog");
    let includes_browser_details = options.include_original_context
        && format == TraceSaveFormat::Native
        && original_sources.iter().any(|source| {
            source
                .context
                .get("netlog")
                .is_some_and(serde_json::Value::is_object)
        });
    if matches!(scope, SaveScope::Workspace | SaveScope::LiveWorkspace(_))
        && sessions.is_empty()
        && !(include_markers && marker_count > 0)
        && !includes_browser_details
    {
        return Err(error("There is no retained traffic to save."));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| error("Choose a trace destination"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .map_err(|_| error("Trace output could not be created"))?;
    if matches!(scope, SaveScope::Checkpoint)
        && sessions.is_empty()
        && marker_count == 0
        && !includes_browser_details
    {
        // An empty checkpoint remembers the opt-in without importing an empty trace.
        policy.publish(temporary, &destination)?;
        return Ok(TraceSaveResult {
            destination,
            entries: 0,
            bytes: 0,
            incomplete_bodies: 0,
            placeholder_entries: 0,
            connection_entries: 0,
            omitted_incident_markers: 0,
        });
    }
    let mut native = if matches!(
        format,
        TraceSaveFormat::SazStrict | TraceSaveFormat::SazExtended
    ) {
        Some(tempfile::tempfile().map_err(|_| error("SAZ staging file could not be created"))?)
    } else {
        None
    };
    let incomplete = write_records(
        native.as_mut().unwrap_or_else(|| temporary.as_file_mut()),
        application,
        &sessions,
        network,
        redact,
        &transmog_capture::CaptureEncoding {
            password: password.clone(),
        },
        progress,
        options.include_original_context,
        &project_sources(
            &original_sources,
            options.include_original_context,
            include_markers,
            redact,
            &included_requests,
            &application.traces,
        )?,
    )?;
    drop(bodies);
    let (placeholder_entries, connection_entries) = if let Some(native) = native {
        write_saz(
            native,
            temporary.as_file_mut(),
            format,
            password.clone(),
            progress,
        )?
    } else {
        (0, 0)
    };
    notify(progress, "finalizing", 0, 0);
    if format != TraceSaveFormat::Native || matches!(scope, SaveScope::Checkpoint) {
        temporary
            .as_file()
            .sync_all()
            .map_err(|_| error("Trace could not be flushed"))?;
    }
    let bytes = temporary
        .as_file()
        .metadata()
        .map_err(|_| error("Trace size is unavailable"))?
        .len();
    let entries = sessions.len();
    if matches!(scope, SaveScope::Checkpoint) {
        drop(sessions);
        publish_checkpoint(temporary, &destination)?;
    } else {
        if native_netlog_copy {
            drop(sessions);
            let file = temporary
                .reopen()
                .map_err(|_| error("The staged TMCap copy could not be opened"))?;
            TraceRegistry::validate_staged_native(file, destination.clone(), password).map_err(
                |failure| {
                    AppError::new(
                        failure.category,
                        format!(
                            "The TMCap copy could not be reopened in the viewer. {}",
                            failure.message
                        ),
                        failure.retryable,
                    )
                },
            )?;
        }
        policy.publish(temporary, &destination)?;
    }
    if matches!(scope, SaveScope::Traffic | SaveScope::Workspace)
        && include_markers
        && matches!(
            format,
            TraceSaveFormat::Native | TraceSaveFormat::SazExtended
        )
    {
        application.traces.markers_saved(&original_sources)?;
    }
    Ok(TraceSaveResult {
        destination,
        entries,
        bytes,
        incomplete_bodies: incomplete,
        placeholder_entries,
        connection_entries,
        omitted_incident_markers: omitted_markers,
    })
}

fn publish_checkpoint(
    temporary: tempfile::NamedTempFile,
    destination: &Path,
) -> Result<(), AppError> {
    let file = temporary
        .reopen()
        .map_err(|_| error("The staged workspace checkpoint could not be opened"))?;
    crate::traces::TraceRegistry::validate_workspace_checkpoint(file, destination.to_owned())?;
    DestinationPolicy::Replace.publish(temporary, destination)
}

fn write_saz(
    mut native: std::fs::File,
    output: &mut std::fs::File,
    format: TraceSaveFormat,
    password: Option<transmog_capture::CapturePassword>,
    progress: &Progress,
) -> Result<(usize, usize), AppError> {
    use std::io::Seek as _;
    notify(progress, "converting", 0, 0);
    native
        .rewind()
        .map_err(|_| error("SAZ staging file could not be read"))?;
    let capture = transmog_capture::recover_with_password(
        native,
        CaptureLimits::format_maximum(),
        password.as_ref(),
    )
    .map_err(AppError::from)?;
    let mode = if format == TraceSaveFormat::SazStrict {
        transmog_saz::SazMode::Strict
    } else {
        transmog_saz::SazMode::Extended
    };
    let mut exporter =
        transmog_saz::SazExporter::new(output, mode, transmog_saz::SazLimits::format_maximum())
            .map_err(AppError::from)?;
    if let Some(password) = password {
        exporter = exporter.encrypted(password).map_err(AppError::from)?;
    }
    exporter
        .export_with_progress(&capture, |done, total| {
            notify(progress, "converting", done, total);
        })
        .map_err(AppError::from)?;
    Ok(exporter.report().map_or((0, 0), |report| {
        (report.placeholder_sessions, report.connection_sessions)
    }))
}

#[allow(clippy::too_many_arguments)] // One streaming writer applies explicit export projections.
fn write_records(
    output: &mut std::fs::File,
    application: &Application,
    sessions: &[SessionSnapshot],
    network: Option<&transmog_network::context::NetworkContext>,
    redact: bool,
    encoding: &transmog_capture::CaptureEncoding,
    progress: &Progress,
    include_original_context: bool,
    original_sources: &[crate::traces::TraceMetadataView],
) -> Result<usize, AppError> {
    let store = application
        .body_store
        .as_ref()
        .ok_or_else(|| error("Body retention is not configured"))?;
    let mut writer =
        CaptureWriter::with_encoding(output, CaptureLimits::format_maximum(), encoding)
            .map_err(|_| error("Trace writer could not start"))?;
    append(
        &mut writer,
        0,
        0,
        CaptureRecordKind::Unknown {
            kind: "trace-metadata".into(),
            payload: serde_json::json!({"application":"Transmog", "version":env!("CARGO_PKG_VERSION"),"savedAt":millis(SystemTime::now()),"networkContext":network,"sensitiveHeadersRedacted":redact,"exportSelection":{"entries":sessions.len(),"originalContextIncluded":include_original_context}}),
        },
    )?;
    for original in original_sources {
        let mut source = original.clone();
        if !include_original_context && source.context.get("incidentMarkers").is_none() {
            source.context = serde_json::Value::Null;
            source.path = std::path::PathBuf::new();
            source.notes=vec!["Original notes, profile/incident and optional context omitted from this exported copy.".into()];
        }
        append(
            &mut writer,
            0,
            0,
            CaptureRecordKind::Unknown {
                kind: "trace-source".into(),
                payload: serde_json::to_value(source)
                    .map_err(|_| error("Source metadata could not be saved"))?,
            },
        )?;
    }
    let live_source_count = sessions
        .iter()
        .filter(|session| session.is_current_run())
        .count();
    if live_source_count > 0 && !original_sources.iter().any(|source| source.id == "live") {
        append(
            &mut writer,
            0,
            0,
            CaptureRecordKind::Unknown {
                kind: "trace-source".into(),
                payload: serde_json::json!({"id":"live","name":"Live traffic","format":"live","path":"","sessions":live_source_count,"importedAt":millis(SystemTime::now()),"context":{"networkContext":network},"notes":["Network configuration, when included, was collected when this workspace was saved."]}),
            },
        )?;
    }
    let mut incomplete = 0;
    let mut body_buffer = Vec::new();
    notify(progress, "writing", 0, sessions.len());
    for (position, session) in sessions.iter().enumerate() {
        incomplete += write_session(
            &mut writer,
            application,
            store,
            session,
            redact,
            None,
            &mut body_buffer,
        )?;
        notify(progress, "writing", position + 1, sessions.len());
    }
    writer
        .seal()
        .map_err(|_| error("Trace could not be sealed"))?;
    Ok(incomplete)
}
pub(crate) fn append<W: Write>(
    writer: &mut CaptureWriter<W>,
    id: u128,
    sequence: u64,
    kind: CaptureRecordKind,
) -> Result<(), AppError> {
    let mut record = CaptureRecord {
        exchange_id: id,
        sequence,
        kind,
    };
    for (path, replacement, note) in [
        (
            "/rawHeaders",
            serde_json::Value::Null,
            "Original SAZ header text exceeded the capture record limit. Message headers remain available.",
        ),
        (
            "/sazSource/metrics",
            serde_json::Value::Object(serde_json::Map::new()),
            "Some original SAZ metrics exceeded the capture record limit.",
        ),
    ] {
        let CaptureRecordKind::Unknown { kind, payload } = &record.kind else {
            break;
        };
        if kind != "entry-provenance" {
            break;
        }
        if payload
            .get("source")
            .and_then(|source| source.pointer(path))
            .is_none_or(|value| value == &replacement)
        {
            continue;
        }
        if writer
            .metadata_record_fits(&record)
            .map_err(|_| error("Trace provenance could not be encoded"))?
        {
            break;
        }
        let CaptureRecordKind::Unknown { payload, .. } = &mut record.kind else {
            break;
        };
        if let Some(source) = payload.get_mut("source")
            && let Some(value) = source.pointer_mut(path)
        {
            *value = replacement;
            if let Some(notes) = source
                .get_mut("diagnostics")
                .and_then(serde_json::Value::as_array_mut)
                && notes.len() < 64
            {
                notes.push(note.into());
            }
        }
    }
    writer
        .append(&record)
        .map_err(|_| error("Trace output exceeded its limit or could not be written"))
}

pub(crate) fn source_entry(application: &Application, session: &SessionSnapshot) -> TraceEntry {
    let id = session.exchange_id.0;
    application
        .traces
        .entry(&format!("{id:032x}"))
        .unwrap_or_else(|| TraceEntry {
            marker_anchor: None,
            started_authority: None,
            trace_id: "live".into(),
            original_id: format!("{id:032x}"),
            original_number: None,
            saz_source: None,
            raw_headers: None,
            timings: std::collections::BTreeMap::default(),
            protocol_known: !session.performance.protocols.is_empty(),
            target_known: true,
            request_head_gaps: RequestHeadGaps::default(),
            request_body_utf8: false,
            response_body_utf8: false,
            saz_response_flattened: false,
            request_ended_before_breakpoints: false,
            breakpoint_effects: BreakpointPreviewEffects::default(),
            client_ip: None,
            diagnostics: vec![],
        })
}

#[allow(clippy::too_many_lines)]
pub(crate) fn write_session<W: Write>(
    writer: &mut CaptureWriter<W>,
    application: &Application,
    store: &BodyStore,
    session: &SessionSnapshot,
    redact: bool,
    provenance: Option<TraceEntry>,
    body_buffer: &mut Vec<u8>,
) -> Result<usize, AppError> {
    let id = session.exchange_id.0;
    let mut sequence = 0;
    let mut emit = |mut kind| {
        if redact {
            crate::export_privacy::redact(&mut kind)?;
        }
        sequence += 1;
        append(writer, id, sequence, kind)
    };
    let mut entry = provenance.unwrap_or_else(|| source_entry(application, session));
    emit(CaptureRecordKind::ExchangeStarted {
        client_addr: session.metadata.client_addr.to_string(),
        client_identity: session.metadata.client_identity.clone(),
        listener_addr: session.metadata.listener_addr.to_string(),
        authority: entry.started_authority.take().map_or_else(
            || {
                session
                    .metadata
                    .original_target
                    .as_target()
                    .authority
                    .clone()
            },
            String::from,
        ),
        started_unix_nanos: session
            .metadata
            .started_at
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    })?;
    let prepared = crate::composer_response::PREPARED_REQUEST_NOTE;
    if crate::composer_response::is_prepared_request(session)
        && entry.diagnostics.len() < 64
        && !entry.diagnostics.iter().any(|note| note == prepared)
    {
        entry.diagnostics.push(prepared.into());
    }
    // A recorded loopback IP without a port shares the legacy unknown endpoint.
    if let Some(ip) = entry.client_ip
        && recorded_socket_ip(session.metadata.client_addr).is_none()
    {
        emit(CaptureRecordKind::Unknown {
            kind: OBSERVED_CLIENT_IP_KIND.into(),
            payload: serde_json::json!({"version":1,"ip":ip}),
        })?;
    }
    let extended_websocket_handshake = session.imported && session.metadata.websocket_requested;
    if !entry.request_head_gaps.is_empty()
        || entry.request_body_utf8
        || entry.response_body_utf8
        || entry.saz_response_flattened
        || entry.request_ended_before_breakpoints
        || extended_websocket_handshake
    {
        emit(CaptureRecordKind::Unknown {
            kind: BREAKPOINT_PREVIEW_EVIDENCE_KIND.into(),
            payload: serde_json::json!({
                "version": 1,
                "requestHeadGaps": entry.request_head_gaps,
                "requestBodyUtf8": entry.request_body_utf8,
                "responseBodyUtf8": entry.response_body_utf8,
                "sazResponseFlattened": entry.saz_response_flattened,
                "requestEndedBeforeBreakpoints": entry.request_ended_before_breakpoints,
                "extendedWebsocketHandshake": extended_websocket_handshake,
            }),
        })?;
    }
    emit(CaptureRecordKind::Unknown {
        kind: "entry-provenance".into(),
        payload: serde_json::json!({"source":entry,"terminalUnixMillis":session.terminal_at.map(millis)}),
    })?;
    emit(CaptureRecordKind::Unknown {
        kind: "request-order".into(),
        payload: serde_json::json!({"version":1,"ordinal":session.request_number.to_string()}),
    })?;
    for head in &session.request_heads {
        let target = &head.head.target;
        emit(CaptureRecordKind::RequestHead {
            boundary: head.boundary,
            method: head.head.method.clone(),
            target: transmog_capture::recorded_request_target(target),
            headers: headers(&head.head.headers, redact),
        })?;
    }
    let mut upstream_response_ended_at_headers = false;
    for head in &session.response_heads {
        if head.boundary == ExchangeBoundary::UpstreamResponse {
            upstream_response_ended_at_headers = head.ended_at_headers;
        }
        emit(CaptureRecordKind::ResponseHead {
            boundary: head.boundary,
            status: head.head.status,
            headers: headers(&head.head.headers, redact),
        })?;
    }
    if let Some(response) = &session.breakpoint_local_response {
        emit(breakpoint_local_response_record_kind(
            response.head.status,
            &headers(&response.head.headers, redact),
            response.body_length,
        ))?;
    }
    if let Some(admission) = message_admission_record_kind(
        session.metadata.client_body_length,
        upstream_response_ended_at_headers,
    ) {
        emit(admission)?;
    }
    let mut breakpoint_effects = entry.breakpoint_effects;
    breakpoint_effects.request_body_changed |= crate::breakpoint_rules::body_at_breakpoint_unknown(
        session,
        ExchangeBoundary::ClientRequest,
    );
    for effect in &session.hook_effects {
        breakpoint_effects.merge(BreakpointPreviewEffects::from_effect(effect));
    }
    if let Some(record) = breakpoint_effects.record_kind() {
        emit(record)?;
    }
    emit(CaptureRecordKind::Performance(session.performance.clone()))?;
    if let Some((policy_id, reason)) = &session.route_selection {
        emit(CaptureRecordKind::RouteSelected {
            policy_id: policy_id.to_string(),
            reason: reason.to_string(),
        })?;
    }
    for attempt in &session.route_attempts {
        emit(CaptureRecordKind::RouteAttempt {
            protocol: format!("{:?}", attempt.protocol),
            outcome: attempt.outcome.to_string(),
        })?;
    }
    for effect in &session.hook_effects {
        use transmog_core::intercept::{HeaderEditSnapshot, HookEffectAction, HookPhase};
        let header_edit = HeaderEditSnapshot::from_action(&effect.action);
        let script_report = match &effect.action {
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
        };
        let body_edit = compatible_body_edit_report(effect).cloned().map(Box::new);
        let response_snapshot = match &effect.action {
            HookEffectAction::Respond { snapshot, .. } => snapshot.clone(),
            _ => None,
        };
        let terminal_request_hook = effect.phase == HookPhase::RequestHead
            && matches!(
                effect.action,
                HookEffectAction::Respond { .. } | HookEffectAction::Abort(_)
            )
            && effect.interceptor.id.as_str() != transmog_session::INTERACTIVE_CONTROL_HOOK_ID;
        if header_edit.is_none()
            && response_snapshot.is_none()
            && body_edit.is_none()
            && script_report.is_none()
            && !terminal_request_hook
        {
            continue;
        }
        let phase = match effect.phase {
            HookPhase::RequestHead => "request-head",
            HookPhase::ResponseHead => "response-head",
            HookPhase::ResponseBody => "response-body",
            HookPhase::Completed => "completed",
            HookPhase::Failed => "failed",
            HookPhase::RequestBody => "request-body",
        };
        let action = match effect.action {
            HookEffectAction::BodyEdit(_) => "body-edit",
            HookEffectAction::ScriptReport(_) => "script-report",
            HookEffectAction::ReplaceRequestHead(_) => "replace-request-head",
            HookEffectAction::ReplaceResponseHead(_) => "replace-response-head",
            HookEffectAction::Respond { .. } => "respond",
            HookEffectAction::Abort(_) => "abort",
            _ => continue,
        };
        emit(CaptureRecordKind::HookEffect {
            hook_id: effect.interceptor.id.as_str().into(),
            hook_name: effect.interceptor.name.to_string(),
            phase: phase.into(),
            action: action.into(),
            changed: effect.changed,
            chain_position: effect.interceptor.chain_position,
            effect_sequence: effect.sequence,
            header_edit,
            body_edit,
            script_report,
            response_snapshot,
        })?;
    }
    if let Some(stream) = &session.stream {
        emit(CaptureRecordKind::StreamState(stream.clone()))?;
        for item in &session.stream_history.items {
            emit(CaptureRecordKind::StreamMessage(
                item.read().map_err(|message| error(&message))?,
            ))?;
        }
        let history = &session.stream_history;
        emit(CaptureRecordKind::Unknown {
            kind: "stream-summary".into(),
            payload: serde_json::json!({
                "observed": history.observed, "evicted": history.evicted, "clientBytes": history.client_bytes_known.then_some(history.client_bytes),
                "serverBytes": history.server_bytes_known.then_some(history.server_bytes), "openedAt": history.opened_at, "lastActivity": history.last_activity,
                "establishedAt": history.established_at, "endedAt": history.ended_at,
                "observedUntil": history.observed_until, "elapsedMillis": history.elapsed_millis,
            }),
        })?;
    }

    let mut incomplete = 0;
    let bodies = store.metadata(session.exchange_id);
    for boundary in [
        ExchangeBoundary::ClientRequest,
        ExchangeBoundary::UpstreamRequest,
        ExchangeBoundary::UpstreamResponse,
        ExchangeBoundary::ClientResponse,
    ] {
        let observed = session.bodies.iter().find(|body| body.boundary == boundary);
        let metadata = bodies
            .iter()
            .find(|body| body.boundary == crate::inspector::boundary(boundary));
        if metadata.is_none() && observed.is_none() {
            continue;
        }
        let keep_retained = metadata.is_some_and(|body| body.retained_bytes > 0);
        if let Ok(body) = store.open_context(session.exchange_id, boundary, !keep_retained) {
            let recorded = body.metadata();
            let expected = body.contiguous_bytes();
            let complete = recorded.availability == crate::BodyAvailability::Complete
                && expected == recorded.retained_bytes;
            let observed_bytes = recorded.observed_bytes;
            emit(CaptureRecordKind::Unknown {
                kind: "body-representation".into(),
                payload: serde_json::json!({"boundary":crate::inspector::boundary(boundary),"observedBytes":observed_bytes,"retainedBytes":expected,"complete":complete,"mediaType":recorded.media_type,"charset":recorded.charset,"contentCodings":recorded.content_codings}),
            })?;
            let length_known = recorded.length_known;
            // Imported prefixes need an EOF read for archive integrity checks.
            // A growing live body stays bounded by the prefix described by its lease.
            let limit = if complete || session.imported {
                expected.saturating_add(1)
            } else {
                expected
            };
            let mut body = body.take(limit);
            let mut copied = 0u64;
            if body_buffer.is_empty() {
                body_buffer.resize(128 * 1024, 0);
            }
            loop {
                let count = body
                    .read(body_buffer)
                    .map_err(|_| error("Retained body changed or could not be read"))?;
                if count == 0 {
                    break;
                }
                copied = copied.saturating_add(count as u64);
                if copied > expected {
                    return Err(error("Retained body changed while saving"));
                }
                emit(CaptureRecordKind::BodySegment {
                    boundary,
                    byte_count: count,
                    bytes: Some(body_buffer[..count].to_vec()),
                    truncated: false,
                })?;
            }
            if length_known && copied != expected {
                return Err(error("Retained body is incomplete"));
            }
            if !complete {
                incomplete += 1;
                emit(CaptureRecordKind::BodySegment {
                    boundary,
                    byte_count: usize::try_from(observed_bytes.saturating_sub(copied))
                        .map_err(|_| error("Body length exceeds this platform's limit"))?,
                    bytes: None,
                    truncated: true,
                })?;
            } else if copied == 0 {
                emit(CaptureRecordKind::BodySegment {
                    boundary,
                    byte_count: 0,
                    bytes: Some(vec![]),
                    truncated: false,
                })?;
            }
        } else {
            if keep_retained {
                return Err(error("Retained body changed or could not be read"));
            }
            incomplete += 1;
            let count = metadata.map_or_else(
                || observed.map_or(0, |body| body.observed_bytes),
                |body| body.observed_bytes,
            );
            emit(CaptureRecordKind::BodySegment {
                boundary,
                byte_count: usize::try_from(count)
                    .map_err(|_| error("Body length exceeds this platform's limit"))?,
                bytes: None,
                truncated: true,
            })?;
        }
        if let Some(trailers) = observed.and_then(|body| body.trailers.as_ref()) {
            emit(CaptureRecordKind::Trailers {
                boundary,
                headers: headers(trailers, redact),
            })?;
        }
    }
    if session.sequence_loss > 0 {
        emit(CaptureRecordKind::Loss {
            first_missing_sequence: 0,
            count: session.sequence_loss,
            reason: "original capture reported sequence loss".into(),
        })?;
    }
    emit(match &session.terminal {
        Some(
            SessionTerminal::Completed(_)
            | SessionTerminal::BrowserLocalRedirect
            | SessionTerminal::BrowserResponse { .. },
        ) => CaptureRecordKind::Completed,
        Some(SessionTerminal::Failed(failure)) => CaptureRecordKind::Failed {
            category: failure.kind.category().into(),
            message: failure.message.clone(),
        },
        None => CaptureRecordKind::Failed {
            category: "incomplete".into(),
            message: "This exchange was still active when the trace was saved.".into(),
        },
    })?;
    Ok(incomplete)
}
// Skip sensitive bytes before copying or expanding them into breakpoint JSON.
// The final export projection also covers already-serialized evidence.
fn headers(block: &HeaderBlock, redact: bool) -> Vec<CapturedHeader> {
    block
        .iter()
        .map(|field| CapturedHeader {
            name: field.name().to_vec(),
            value: (!(field.is_redacted()
                || redact && crate::export_privacy::sensitive(field.name())))
            .then(|| field.value().to_vec()),
            original_value_bytes: field.original_value_bytes(),
        })
        .collect()
}
fn millis(time: SystemTime) -> u64 {
    u64::try_from(
        time.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}
fn error(message: &str) -> AppError {
    AppError::new(ErrorCategory::Unavailable, message, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_accepts_large_source_counts_but_preserves_the_previous_copy_on_invalid_data() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory
            .path()
            .join(Application::WORKSPACE_TRAFFIC_CHECKPOINT);
        let staged = |sessions| {
            let mut file = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
            let mut writer =
                CaptureWriter::new(file.as_file_mut(), CaptureLimits::default()).unwrap();
            append(
                &mut writer,
                0,
                0,
                CaptureRecordKind::Unknown {
                    kind: "trace-source".into(),
                    payload: serde_json::json!({
                        "id":"live", "name":"Live traffic", "format":"live", "path":"",
                        "sessions":sessions, "importedAt":0, "context":{}, "notes":[]
                    }),
                },
            )
            .unwrap();
            writer.seal().unwrap();
            file
        };
        publish_checkpoint(staged(1_000_000), &destination).unwrap();
        let previous = std::fs::read(&destination).unwrap();
        assert!(publish_checkpoint(staged(-1), &destination).is_err());
        assert_eq!(std::fs::read(destination).unwrap(), previous);
    }
}
