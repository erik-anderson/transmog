use std::{fs::File, path::PathBuf};

use serde::{Deserialize, Serialize};
use transmog_capture::{
    CaptureExporter, CaptureLimits, CapturePolicy, CaptureReader, CaptureRecordKind, CaptureWriter,
    JsonLinesExporter,
};
use transmog_saz::{SazExporter, SazLimits, SazMode};
use transmog_session::{ApplicationSessionService, CaptureStart, CaptureStatus, SealedCapture};

use crate::{AppError, ErrorCategory};

const fn no_file_limit() -> u64 {
    u64::MAX
}
const MAX_RECORDS: usize = usize::MAX;

/// Native capture start settings; no file-size maximum by default.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureStartRequest {
    /// Transient password for an explicitly encrypted recording.
    #[serde(default, skip_serializing)]
    pub password: Option<transmog_capture::CapturePassword>,
    /// Include this machine's network configuration in original capture metadata.
    #[serde(default)]
    pub include_network_context: bool,
    /// Create-new native artifact path.
    pub path: PathBuf,
    /// Optional explicit embedding budget; omitted means no file-size maximum.
    #[serde(default = "no_file_limit")]
    pub max_file_bytes: u64,
    /// Whether redacted bounded body samples are retained.
    #[serde(default)]
    pub retain_body_samples: bool,
    /// Redact sensitive header values in this recording only.
    #[serde(default)]
    pub redact_sensitive_headers: bool,
}

/// Presentation-safe native capture state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum CaptureReadModel {
    /// No capture is active.
    Idle,
    /// Capture is streaming to a create-new path.
    Active {
        /// Destination path as selected by the caller.
        path: PathBuf,
        /// Bytes durably written as of the last event.
        bytes_written: u64,
    },
    /// Capture sealed cleanly.
    Sealed {
        /// Artifact path.
        path: PathBuf,
        /// Final bytes.
        bytes_written: u64,
    },
    /// Capture stopped after a recoverable-prefix failure.
    Failed {
        /// Artifact path, if writing had started.
        path: Option<PathBuf>,
        /// Operator-safe reason.
        message: String,
    },
    /// Capture worker has shut down.
    Shutdown,
}

/// Bounded native import settings.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportRequest {
    /// Transient password for encrypted native input.
    #[serde(default, skip_serializing)]
    pub password: Option<transmog_capture::CapturePassword>,
    /// Native capture path.
    pub path: PathBuf,
    /// Explicit maximum input bytes; omitted means no file-size maximum.
    #[serde(default = "no_file_limit")]
    pub max_file_bytes: u64,
}

/// Deterministic imported capture summary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSummaryView {
    /// Total valid records.
    pub records: usize,
    /// Distinct exchanges.
    pub exchanges: usize,
    /// Explicit loss markers.
    pub loss_markers: usize,
    /// Retained body bytes.
    pub retained_body_bytes: u64,
    /// Whether a consistent seal was present.
    pub sealed: bool,
    /// Whether a partial final frame was safely ignored.
    pub truncated_tail: bool,
    /// Bytes in the valid native prefix.
    pub valid_bytes: u64,
}

/// Supported derived capture format.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportFormat {
    /// Sealed native `TMCap` snapshot of every complete source record.
    Native,
    /// Streaming newline-delimited JSON.
    JsonLines,
    /// Conventional compatibility SAZ.
    SazStrict,
    /// SAZ plus a namespaced fidelity manifest.
    SazExtended,
}

/// Bounded create-new export request.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    /// Transient password for the source native trace.
    #[serde(default, skip_serializing)]
    pub source_password: Option<transmog_capture::CapturePassword>,
    /// Opt-in AES-256 password for native or SAZ output.
    #[serde(default, skip_serializing)]
    pub password: Option<transmog_capture::CapturePassword>,
    /// Redact sensitive header values in the exported copy only.
    #[serde(default)]
    pub redact_sensitive_headers: bool,
    /// Authoritative native source.
    pub source: PathBuf,
    /// Create-new destination.
    pub destination: PathBuf,
    /// Derived format.
    pub format: ExportFormat,
    /// Explicit maximum source bytes.
    #[serde(default = "no_file_limit")]
    pub max_source_bytes: u64,
}

/// Export report and fidelity disclosure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    /// Destination path.
    pub destination: PathBuf,
    /// Records or sessions exported.
    pub records: usize,
    /// Output bytes.
    pub bytes: u64,
    /// Whether the source was sealed.
    pub source_sealed: bool,
    /// Whether recovery ignored an interrupted tail.
    pub source_truncated_tail: bool,
    /// Human-readable format fidelity disclosure.
    pub fidelity: String,
}

pub(crate) async fn start_capture(
    service: &ApplicationSessionService,
    request: CaptureStartRequest,
    request_body_limit: Option<u64>,
) -> Result<CaptureReadModel, AppError> {
    if request.max_file_bytes <= 1024 {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "An explicit capture quota must exceed one KiB; omit it for no limit",
            false,
        ));
    }
    let network_context = if request.include_network_context {
        Some(transmog_network::context::collect().await)
    } else {
        None
    };
    // The session observer has already applied the application's privacy choice.
    let mut policy = if request.redact_sensitive_headers {
        CapturePolicy::default()
    } else {
        CapturePolicy::default().retain_sensitive_headers()
    };
    policy.retain_body_samples = request.retain_body_samples;
    policy.request_body_limit = request_body_limit;
    service
        .start_capture(CaptureStart {
            metadata: Some(serde_json::json!({"application":"Transmog", "version":env!("CARGO_PKG_VERSION"), "networkContext":network_context,"requestBodyLimit":request_body_limit})),
            path: request.path,
            limits: CaptureLimits {
                max_file_bytes: request.max_file_bytes,
                max_record_bytes: CaptureLimits::format_maximum().max_record_bytes,
                max_records: MAX_RECORDS,
            },
            policy,
            encoding: transmog_capture::CaptureEncoding { password: request.password },
        })
        .await
        .map_err(AppError::from)?;
    Ok(capture_status(service))
}

pub(crate) async fn stop_capture(
    service: &ApplicationSessionService,
) -> Result<CaptureReadModel, AppError> {
    let sealed = service.stop_capture().await.map_err(AppError::from)?;
    Ok(sealed_model(sealed))
}

pub(crate) fn capture_status(service: &ApplicationSessionService) -> CaptureReadModel {
    match service.capture().status() {
        CaptureStatus::Idle => CaptureReadModel::Idle,
        CaptureStatus::Active {
            path,
            bytes_written,
        } => CaptureReadModel::Active {
            path,
            bytes_written,
        },
        CaptureStatus::Sealed(sealed) => sealed_model(sealed),
        CaptureStatus::Failed(failure) => CaptureReadModel::Failed {
            path: failure.path,
            message: failure.message.chars().take(512).collect(),
        },
        CaptureStatus::Shutdown => CaptureReadModel::Shutdown,
    }
}

pub(crate) async fn import_capture(request: ImportRequest) -> Result<CaptureSummaryView, AppError> {
    tokio::task::spawn_blocking(move || {
        let mut reader = open_source(
            &request.path,
            request.max_file_bytes,
            request.password.as_ref(),
        )?;
        let valid_bytes = reader.valid_bytes();
        let value = reader.scan(true).map_err(AppError::from)?;
        Ok(CaptureSummaryView {
            records: value.records,
            exchanges: value.exchanges,
            loss_markers: value.loss_markers,
            retained_body_bytes: value.retained_body_bytes,
            sealed: value.sealed,
            truncated_tail: value.truncated_tail,
            valid_bytes,
        })
    })
    .await
    .map_err(|_| AppError::new(ErrorCategory::Internal, "capture import task failed", true))?
}

pub(crate) async fn export_capture(request: ExportRequest) -> Result<ExportResult, AppError> {
    tokio::task::spawn_blocking(move || export_blocking(&request))
        .await
        .map_err(|_| AppError::new(ErrorCategory::Internal, "capture export task failed", true))?
}

fn export_blocking(request: &ExportRequest) -> Result<ExportResult, AppError> {
    if request.source == request.destination {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "capture export destination must differ from its source",
            false,
        ));
    }
    if request.password.is_some() && request.format == ExportFormat::JsonLines {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "JSONL cannot be password encrypted; choose TMCap or SAZ",
            false,
        ));
    }
    let mut reader = open_source(
        &request.source,
        request.max_source_bytes,
        request.source_password.as_ref(),
    )?;
    let source_sealed = reader.sealed();
    let source_truncated_tail = reader.truncated_tail();
    let destination = &request.destination;
    if destination.symlink_metadata().is_ok() {
        return Err(export_error("destination already exists"));
    }
    // A late authentication failure must never publish a partial export.
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(export_error)?;
    let file = temporary.as_file_mut();
    let valid_bytes = reader.valid_bytes();
    let records = reader.records().map(|record| {
        let mut record = record?;
        if request.redact_sensitive_headers {
            crate::export_privacy::redact(&mut record.kind)?;
        }
        Ok(record)
    });
    let (records, bytes, fidelity) = match request.format {
        ExportFormat::Native => export_native(file, records, request.password.clone()),
        ExportFormat::JsonLines => export_json_lines(file, records),
        ExportFormat::SazStrict | ExportFormat::SazExtended => {
            let mode = if request.format == ExportFormat::SazStrict {
                SazMode::Strict
            } else {
                SazMode::Extended
            };
            // SAZ groups records by exchange and still needs a complete snapshot.
            let capture = transmog_capture::RecoveredCapture {
                records: records.collect::<Result<_, _>>().map_err(AppError::from)?,
                valid_bytes,
                sealed: source_sealed,
                truncated_tail: source_truncated_tail,
            };
            export_saz(file, mode, &capture, request.password.clone())
        }
    }?;
    temporary
        .persist_noclobber(destination)
        .map_err(|e| export_error(e.error))?;
    Ok(ExportResult {
        destination: destination.clone(),
        records,
        bytes,
        source_sealed,
        source_truncated_tail,
        fidelity: if request.redact_sensitive_headers {
            format!(
                "{fidelity} Sensitive header values redacted; bodies, URLs and metadata may still contain private data."
            )
        } else {
            fidelity
        },
    })
}

fn export_error(error: impl std::fmt::Display) -> AppError {
    AppError::new(
        ErrorCategory::Unavailable,
        format!("capture export failed: {error}"),
        true,
    )
}

type ExportOutcome = Result<(usize, u64, String), AppError>;
type SourceRecord = Result<transmog_capture::CaptureRecord, transmog_capture::CaptureError>;

fn export_native(
    file: &mut File,
    source: impl Iterator<Item = SourceRecord>,
    password: Option<transmog_capture::CapturePassword>,
) -> ExportOutcome {
    let limits = CaptureLimits {
        max_file_bytes: no_file_limit(),
        max_record_bytes: CaptureLimits::format_maximum().max_record_bytes,
        max_records: MAX_RECORDS,
    };
    let mut writer = CaptureWriter::with_encoding(
        file,
        limits,
        &transmog_capture::CaptureEncoding { password },
    )
    .map_err(export_error)?;
    let mut records = 0_usize;
    for record in source {
        let record = record?;
        if !matches!(record.kind, CaptureRecordKind::Seal { .. }) {
            writer.append(&record).map_err(export_error)?;
            records += 1;
        }
    }
    writer.seal().map_err(export_error)?;
    Ok((
        records,
        writer.bytes_written(),
        "Native TMCap snapshot preserves every complete source record available at export time; an interrupted in-flight tail, if present, is omitted."
            .to_owned(),
    ))
}

fn export_json_lines(file: &mut File, source: impl Iterator<Item = SourceRecord>) -> ExportOutcome {
    // Both source decoding and the buffered destination can return an I/O error.
    // Only a destination failure should offer a retry with a new output file.
    let mut source_failed = false;
    let report = JsonLinesExporter::new(file)
        .export_records(source.inspect(|record| source_failed = record.is_err()))
        .map_err(|error| match error {
            transmog_capture::CaptureError::Io(error) if !source_failed => export_error(error),
            other => AppError::from(other),
        })?;
    Ok((
        report.records,
        report.bytes,
        "JSONL preserves every native record and streams sequentially.".to_owned(),
    ))
}

fn export_saz(
    file: &mut File,
    mode: SazMode,
    capture: &transmog_capture::RecoveredCapture,
    password: Option<transmog_capture::CapturePassword>,
) -> ExportOutcome {
    let mut exporter =
        SazExporter::new(file, mode, SazLimits::format_maximum()).map_err(export_error)?;
    if let Some(password) = password {
        exporter = exporter.encrypted(password).map_err(export_error)?;
    }
    let report = exporter.export(capture).map_err(export_error)?;
    let detail = exporter.report().unwrap_or_default();
    Ok((
        report.records,
        report.bytes,
        format!(
            "SAZ is finalized, not streaming, and normalizes HTTP framing. Extended mode preserves local performance, original fields and source associations; compatibility mode preserves conventional timers and protocol flags. placeholder_sessions={}, incomplete_bodies={}, extended_manifest={}",
            detail.placeholder_sessions,
            detail.incomplete_bodies,
            mode == SazMode::Extended
        ),
    ))
}

fn open_source(
    path: &PathBuf,
    requested_max_bytes: u64,
    password: Option<&transmog_capture::CapturePassword>,
) -> Result<CaptureReader<File>, AppError> {
    if requested_max_bytes == 0 {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "An explicit input bound must be positive; omit it for no limit",
            false,
        ));
    }
    let metadata = std::fs::metadata(path).map_err(|_| {
        AppError::new(
            ErrorCategory::InvalidInput,
            "capture source is unavailable",
            false,
        )
    })?;
    if metadata.len() > requested_max_bytes {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "capture source exceeds the selected input bound",
            false,
        ));
    }
    let file = File::open(path).map_err(|_| {
        AppError::new(
            ErrorCategory::InvalidInput,
            "capture source is unreadable",
            false,
        )
    })?;
    CaptureReader::with_password(
        file,
        CaptureLimits {
            max_file_bytes: requested_max_bytes,
            max_record_bytes: CaptureLimits::format_maximum().max_record_bytes,
            max_records: MAX_RECORDS,
        },
        password,
    )
    .map_err(AppError::from)
}

fn sealed_model(sealed: SealedCapture) -> CaptureReadModel {
    CaptureReadModel::Sealed {
        path: sealed.path,
        bytes_written: sealed.bytes_written,
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write as _;

    use transmog_capture::{CaptureRecord, CaptureRecordKind, CaptureWriter};

    use super::*;

    fn temp(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("transmog-app-{label}-{}.tmcap", std::process::id()))
    }

    #[test]
    fn json_lines_distinguishes_failed_source_reads_from_destination_writes() {
        let output = tempfile::NamedTempFile::new().unwrap();
        let record = || Ok(transmog_capture::loss_record(1, 1, 1, "gap"));
        let input_error = transmog_capture::CaptureError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid compressed input",
        ));
        let error = export_json_lines(
            &mut output.reopen().unwrap(),
            [record(), Err(input_error)].into_iter(),
        )
        .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidInput);
        assert!(!error.retryable);

        let mut read_only = File::open(output.path()).unwrap();
        let error = export_json_lines(&mut read_only, std::iter::once(record())).unwrap_err();
        assert_eq!(error.category, ErrorCategory::Unavailable);
        assert!(error.retryable);
    }

    #[test]
    fn converted_breakpoint_headers_follow_redaction_and_leave_the_source_unchanged() {
        use transmog_capture::CapturedHeader;
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("original.tmcap");
        let limits = CaptureLimits::default();
        let header = |name: &str, value: &[u8]| CapturedHeader {
            name: name.as_bytes().to_vec(),
            value: Some(value.to_vec()),
            original_value_bytes: None,
        };
        let fields = vec![
            header("SeT-CooKie", b"private"),
            header("X-Visible", b"keep"),
            header("set-cookie", b"cookie2"),
            CapturedHeader {
                name: b"Authorization".to_vec(),
                value: None,
                original_value_bytes: Some(49),
            },
        ];
        let original = CaptureRecord {
            sequence: 1,
            exchange_id: 7,
            kind: transmog_capture::breakpoint_local_response_record_kind(202, &fields, Some(8)),
        };
        let mut writer = CaptureWriter::new(File::create_new(&source).unwrap(), limits).unwrap();
        writer.append(&original).unwrap();
        writer.seal().unwrap();
        drop(writer);
        let mut expected = fields;
        for i in [0, 2] {
            expected[i].original_value_bytes = expected[i].value.take().map(|bytes| bytes.len());
        }
        for format in [ExportFormat::Native, ExportFormat::JsonLines] {
            let destination = directory.path().join(format!("{format:?}"));
            export_blocking(&ExportRequest {
                source: source.clone(),
                destination: destination.clone(),
                format,
                password: None,
                source_password: None,
                redact_sensitive_headers: true,
                max_source_bytes: u64::MAX,
            })
            .unwrap();
            let payload = if matches!(format, ExportFormat::Native) {
                let mut reader =
                    CaptureReader::new(File::open(destination).unwrap(), limits).unwrap();
                let CaptureRecordKind::Unknown { payload, .. } =
                    reader.read_next().unwrap().unwrap().record.kind
                else {
                    panic!()
                };
                payload
            } else {
                let text = std::fs::read_to_string(destination).unwrap();
                serde_json::from_str::<serde_json::Value>(text.lines().next().unwrap()).unwrap()["payload"].take()
            };
            assert_eq!(payload["headers"], serde_json::json!(expected));
            assert_eq!(payload["bodyLength"], 8);
            assert_eq!(payload["status"], 202);
        }
        assert_eq!(
            transmog_capture::recover(File::open(source).unwrap(), limits)
                .unwrap()
                .records[0],
            original
        );
    }

    #[test]
    fn unrecognized_breakpoint_headers_prevent_publication_only_when_redacting() {
        for payload in [
            serde_json::json!({"version":2,"headers":[]}),
            serde_json::json!({"version":1,"headers":"invalid"}),
            serde_json::json!({"version":1,"headers":[{"name":null,"value":[1]}]}),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let source = directory.path().join("original.tmcap");
            let mut writer =
                CaptureWriter::new(File::create_new(&source).unwrap(), CaptureLimits::default())
                    .unwrap();
            writer
                .append(&CaptureRecord {
                    exchange_id: 7,
                    sequence: 1,
                    kind: CaptureRecordKind::Unknown {
                        kind: transmog_capture::BREAKPOINT_LOCAL_RESPONSE_KIND.into(),
                        payload,
                    },
                })
                .unwrap();
            writer.seal().unwrap();
            drop(writer);
            let mut request = ExportRequest {
                source,
                destination: directory.path().join("copy.tmcap"),
                format: ExportFormat::Native,
                password: None,
                source_password: None,
                redact_sensitive_headers: true,
                max_source_bytes: u64::MAX,
            };
            assert_eq!(
                export_blocking(&request).unwrap_err().category,
                ErrorCategory::InvalidInput
            );
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
            request.redact_sensitive_headers = false;
            export_blocking(&request).unwrap();
            assert!(request.destination.exists());
        }
    }

    #[test]
    fn late_body_corruption_leaves_no_export_or_staging_files() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.tmcap");
        let limits = CaptureLimits::default();
        let mut writer = CaptureWriter::new(Vec::new(), limits).unwrap();
        writer
            .append(&transmog_capture::loss_record(1, 1, 1, "gap"))
            .unwrap();
        writer.checkpoint().unwrap();
        // Force the body to span several blocks, separate from its index.
        let mut state = 1_u32;
        let bytes = (0..128 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state.to_le_bytes()[0]
            })
            .collect::<Vec<_>>();
        writer
            .append(&CaptureRecord {
                sequence: 2,
                exchange_id: 1,
                kind: CaptureRecordKind::BodySegment {
                    boundary: transmog_core::observe::ExchangeBoundary::ClientRequest,
                    byte_count: bytes.len(),
                    bytes: Some(bytes),
                    truncated: false,
                },
            })
            .unwrap();
        writer.seal().unwrap();
        let mut data = writer.into_inner().unwrap();
        let mut reader = CaptureReader::new(std::io::Cursor::new(&data), limits).unwrap();
        reader.read_next().unwrap().unwrap();
        let body = reader.read_next_indexed().unwrap().unwrap();
        data[usize::try_from(body.offset).unwrap() + 10] ^= 1;
        std::fs::write(&source, data).unwrap();
        for format in [ExportFormat::Native, ExportFormat::JsonLines] {
            let request = ExportRequest {
                source: source.clone(),
                destination: directory.path().join("output"),
                password: None,
                source_password: None,
                redact_sensitive_headers: false,
                format,
                max_source_bytes: u64::MAX,
            };
            let error = export_blocking(&request).unwrap_err();
            assert_eq!(error.category, ErrorCategory::InvalidInput);
            assert!(!error.retryable);
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn partial_native_tail_recovers_and_exports_without_overwrite() {
        let source = temp("partial");
        let destination = temp("export");
        let _ = std::fs::remove_file(&source);
        let _ = std::fs::remove_file(&destination);
        let file = File::create_new(&source).unwrap();
        let mut writer = CaptureWriter::new(file, CaptureLimits::default()).unwrap();
        writer
            .append(&CaptureRecord {
                sequence: 1,
                exchange_id: 1,
                kind: CaptureRecordKind::Loss {
                    first_missing_sequence: 2,
                    count: 1,
                    reason: "test".to_owned(),
                },
            })
            .unwrap();
        writer.checkpoint().unwrap();
        drop(writer);
        OpenOptions::new()
            .append(true)
            .open(&source)
            .unwrap()
            .write_all(&[1, 2, 3])
            .unwrap();
        let imported = import_capture(ImportRequest {
            password: None,
            path: source.clone(),
            max_file_bytes: 1024 * 1024,
        })
        .await
        .unwrap();
        assert!(imported.truncated_tail);
        assert_eq!(imported.records, 1);
        let request = ExportRequest {
            password: None,
            source_password: None,
            redact_sensitive_headers: false,
            source: source.clone(),
            destination: destination.clone(),
            format: ExportFormat::JsonLines,
            max_source_bytes: 1024 * 1024,
        };
        export_capture(request.clone()).await.unwrap();
        let first = std::fs::read(&destination).unwrap();
        assert!(export_capture(request).await.is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), first);
        let native_destination = temp("native-export");
        let _ = std::fs::remove_file(&native_destination);
        let native = export_capture(ExportRequest {
            password: None,
            source_password: None,
            redact_sensitive_headers: false,
            source: source.clone(),
            destination: native_destination.clone(),
            format: ExportFormat::Native,
            max_source_bytes: 1024 * 1024,
        })
        .await
        .unwrap();
        assert_eq!(native.records, 1);
        assert!(native.source_truncated_tail);
        let recovered = transmog_capture::recover(
            File::open(&native_destination).unwrap(),
            CaptureLimits::default(),
        )
        .unwrap();
        assert!(recovered.sealed);
        assert!(!recovered.truncated_tail);
        let _ = std::fs::remove_file(source);
        let _ = std::fs::remove_file(destination);
        let _ = std::fs::remove_file(native_destination);
    }
}
