use super::*;
use std::path::Path;
use transmog_capture::{CaptureRecord, CaptureWriter};

fn write_records(path: &Path, records: Vec<CaptureRecord>) {
    let mut writer =
        CaptureWriter::new(File::create(path).unwrap(), CaptureLimits::default()).unwrap();
    for record in records {
        writer.append(&record).unwrap();
    }
    writer.seal().unwrap();
}

fn record(kind: CaptureRecordKind) -> CaptureRecord {
    CaptureRecord {
        exchange_id: 1,
        sequence: 1,
        kind,
    }
}

#[test]
fn native_request_order_uses_saved_ordinals_or_surviving_appearance() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("order.tmcap");
    let heads = [90, 2, 44].map(|id| {
        let mut record = head(format!("https://example.invalid/{id}"));
        record.exchange_id = id;
        record
    });
    write_records(&path, heads.to_vec());
    let imported = read(&path).unwrap();
    assert_eq!(
        imported
            .sessions
            .iter()
            .map(|session| session.request_heads[0].head.target.path.as_str())
            .collect::<Vec<_>>(),
        ["/90", "/2", "/44"]
    );
    let (_, trace, _) =
        TraceRegistry::read(&request(&path), &AtomicBool::new(false), &|_| {}).unwrap();
    assert!(trace.notes.iter().any(|note| note.contains("surviving")));
    let records = heads
        .into_iter()
        .zip([10, 100, 2])
        .flat_map(|(head, order)| {
            let order = CaptureRecord {
                exchange_id: head.exchange_id,
                sequence: 2,
                kind: CaptureRecordKind::Unknown {
                    kind: "request-order".into(),
                    payload: serde_json::json!({"version":1,"ordinal":order.to_string()}),
                },
            };
            [head, order]
        })
        .collect();
    write_records(&path, records);
    let imported = read(&path).unwrap();
    assert_eq!(
        imported
            .sessions
            .iter()
            .map(|session| session.request_heads[0].head.target.path.as_str())
            .collect::<Vec<_>>(),
        ["/44", "/90", "/2"]
    );
}

fn numbered_saz(path: &Path, sessions: &[(u64, u8)]) {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
    for &(id, second) in sessions {
        for (side, text) in [
            (
                "c.txt",
                format!("GET https://example.invalid/source/{id} HTTP/1.1\r\n\r\n"),
            ),
            (
                "s.txt",
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into(),
            ),
            (
                "m.xml",
                format!(
                    "<Session><SessionTimers ClientBeginRequest='2026-10-14T00:00:{second:02}Z'/></Session>"
                ),
            ),
        ] {
            zip.start_file(
                format!("raw/{id}_{side}"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
    }
    zip.finish().unwrap();
}

#[test]
fn zero_source_number_is_preserved_independently_of_positive_workspace_order() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("zero.saz");
    numbered_saz(&path, &[(0, 0)]);
    let data = read(&path).unwrap();
    let source = data.entries.into_values().next().unwrap();
    assert_eq!(source.original_number.as_ref().unwrap().value, "0");
    assert!(
        SavedEntry {
            source,
            terminal_unix_millis: None
        }
        .valid(true)
    );
}

#[tokio::test]
async fn merged_sources_and_saved_subsets_keep_source_numbers_and_relative_order() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("numbered.saz");
    numbered_saz(&path, &[(90, 0), (2, 20), (10, 10)]);
    let workspace = app(root.path());
    for operation in ["first", "second"] {
        let mut input = request(&path);
        input.operation_id = operation.into();
        workspace
            .import_trace(input, Arc::new(|_| {}))
            .await
            .unwrap();
    }
    let rows = workspace
        .query_sessions(crate::SessionQueryInput::default())
        .unwrap()
        .sessions;
    assert_eq!(
        rows.iter()
            .map(|row| row.request_number.as_str())
            .collect::<Vec<_>>(),
        ["1", "2", "3", "4", "5", "6"]
    );
    assert_eq!(
        rows.iter().map(|row| row.path.as_str()).collect::<Vec<_>>(),
        [
            "/source/2",
            "/source/10",
            "/source/90",
            "/source/2",
            "/source/10",
            "/source/90"
        ]
    );
    assert_ne!(rows[0].trace_id, rows[3].trace_id);
    workspace.session_service().catalog().dismiss(
        &[ExchangeId(u128::from_str_radix(&rows[0].id, 16).unwrap())],
        &[],
    );
    for (format, extension) in [
        (crate::TraceSaveFormat::Native, "tmcap"),
        (crate::TraceSaveFormat::SazExtended, "saz"),
    ] {
        let saved = root.path().join(format!("subset.{extension}"));
        workspace
            .save_traffic_trace(
                saved.clone(),
                crate::TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let reopened = app(root.path());
        reopened
            .import_trace(request(&path), Arc::new(|_| {}))
            .await
            .unwrap();
        let mut input = request(&saved);
        input.operation_id = "subset".into();
        reopened
            .import_trace(input, Arc::new(|_| {}))
            .await
            .unwrap();
        let entries = reopened
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions;
        assert_eq!(entries[3].request_number, "4");
        assert_eq!(entries[3].path, "/source/10");
        assert_eq!(entries[4].path, "/source/90");
        assert_eq!(entries[5].path, "/source/2");
        let detail = reopened.session_detail(&entries[3].id).unwrap();
        assert_eq!(detail.original_id.as_deref(), Some("10"));
        assert_eq!(detail.original_request_number.as_deref(), Some("10"));
        assert_eq!(
            detail.original_request_number_provenance.as_deref(),
            Some("SAZ session number")
        );
    }
}

#[test]
fn native_rejects_invalid_stream_tags_and_counts_stream_reason_storage() {
    use transmog_core::stream::{StreamMessage, StreamProtocol, StreamState, StreamStatus};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stream-metadata.tmcap");
    for sender in [true, false] {
        let mut message = StreamMessage::new("server", "text", bytes::Bytes::new());
        if sender {
            message.sender = "x".repeat(64 * 1024);
        } else {
            message.kind = "x".repeat(64 * 1024);
        }
        write_records(
            &path,
            vec![
                head("https://example.invalid/".into()),
                record(CaptureRecordKind::StreamMessage(message)),
            ],
        );
        assert!(read(&path).is_err());
    }
    let mut charges = Vec::new();
    for size in [0, 64 * 1024] {
        write_records(
            &path,
            vec![
                head("https://example.invalid/".into()),
                record(CaptureRecordKind::StreamState(StreamState::now(
                    StreamProtocol::WebSocket,
                    StreamStatus::Closed,
                    Some("x".repeat(size)),
                ))),
            ],
        );
        let imported = read(&path).unwrap();
        assert_eq!(imported.stream_index_bytes, size);
        charges.push(imported.index_bytes);
    }
    assert_eq!(charges[1] - charges[0], 64 * 1024);
}

fn read(path: &Path) -> Result<ImportData, AppError> {
    TraceRegistry::read(&request(path), &AtomicBool::new(false), &|_| {}).map(|(data, _, _)| data)
}

fn request(path: &Path) -> TraceImportRequest {
    TraceImportRequest {
        path: path.into(),
        password: None,
        operation_id: "native-review".into(),
        max_file_bytes: u64::MAX,
    }
}

fn body(count: usize, bytes: Option<Vec<u8>>) -> CaptureRecord {
    record(CaptureRecordKind::BodySegment {
        boundary: ExchangeBoundary::ClientRequest,
        byte_count: count,
        bytes,
        truncated: false,
    })
}

fn head(target: String) -> CaptureRecord {
    record(CaptureRecordKind::RequestHead {
        boundary: ExchangeBoundary::ClientRequest,
        method: "POST".into(),
        target,
        headers: vec![],
    })
}

#[tokio::test]
async fn native_save_keeps_exchange_start_and_admission_without_a_client_head() {
    let root = tempfile::tempdir().unwrap();
    for upstream in [false, true] {
        let source = root.path().join("source.tmcap");
        let started = CaptureRecordKind::ExchangeStarted {
            client_addr: "192.0.2.3:4567".into(),
            client_identity: ClientIdentity::Remote,
            listener_addr: "[::1]:8877".into(),
            authority: "original.invalid:443".into(),
            started_unix_nanos: 1_800_000_000_123_456_700,
        };
        let admission = transmog_capture::message_admission_record_kind(Some(17), false).unwrap();
        let mut records = vec![record(started.clone()), record(admission.clone())];
        if upstream {
            records.push(record(CaptureRecordKind::RequestHead {
                boundary: ExchangeBoundary::UpstreamRequest,
                method: "POST".into(),
                target: "https://rewritten.invalid/".into(),
                headers: vec![],
            }));
        }
        write_records(&source, records);
        let workspace = app(&root.path().join(format!("viewer-{upstream}")));
        workspace
            .import_trace(request(&source), Arc::new(|_| {}))
            .await
            .unwrap();
        let copy = root.path().join(format!("copy-{upstream}.tmcap"));
        workspace
            .save_traffic_trace(copy.clone(), crate::TraceSaveOptions::default())
            .await
            .unwrap();
        let saved = transmog_capture::recover(File::open(&copy).unwrap(), CaptureLimits::default())
            .unwrap();
        let first = saved
            .records
            .iter()
            .find(|r| matches!(r.kind, CaptureRecordKind::ExchangeStarted { .. }))
            .unwrap();
        assert_eq!(first.kind, started);
        assert!(saved.records.iter().any(|r| r.kind == admission));
        let reopened = read(&copy).unwrap();
        let session = &reopened.sessions[0];
        assert_eq!(
            session.metadata.listener_addr,
            "[::1]:8877".parse().unwrap()
        );
        assert_eq!(session.metadata.client_body_length, Some(17));
        assert_eq!(session.request_heads.len(), usize::from(upstream));
        assert!(
            session
                .request_heads
                .iter()
                .all(|head| head.boundary == ExchangeBoundary::UpstreamRequest)
        );
    }
}

#[tokio::test]
async fn native_route_attempts_survive_preview_and_repeated_saves() {
    let root = tempfile::tempdir().unwrap();
    let mut path = root.path().join("attempts.tmcap");
    let mut records = vec![head("https://example.test/".into())];
    let outcome = "x".repeat(3000);
    records.extend((0..65).map(|index| {
        record(CaptureRecordKind::RouteAttempt {
            protocol: "Http2".into(),
            outcome: format!("{index}-{outcome}"),
        })
    }));
    records.push(record(CaptureRecordKind::Completed));
    write_records(&path, records);
    for generation in 0..5 {
        let workspace = app(&root.path().join(format!("viewer-{generation}")));
        workspace
            .import_trace(request(&path), Arc::new(|_| {}))
            .await
            .unwrap();
        let id = workspace
            .session_service()
            .catalog()
            .project_retained(|s| format!("{:032x}", s.exchange_id.0))
            .pop()
            .unwrap();
        let preview = workspace.session_detail(&id).unwrap();
        assert!(preview.raw_data_truncated);
        let raw = workspace.capture_raw_page(&id, 0).unwrap();
        let data: Value = serde_json::from_str(&raw.text).unwrap();
        if generation < 2 {
            assert_eq!(data["attempts"].as_array().unwrap().len(), 65);
            assert_eq!(data["attempts"][64], format!("Http2: 64-{outcome}"));
            assert_eq!(data["diagnostics"].as_array().unwrap().len(), 0);
        } else {
            let attempts = data["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .filter(|note| note.starts_with("Saved upstream attempt "))
                .collect::<Vec<_>>();
            assert_eq!(attempts.len(), 65);
            assert_eq!(
                attempts[64],
                format!("Saved upstream attempt Http2: 64-{outcome}")
            );
        }
        let (format, extension) = match generation {
            0 | 3 => (crate::TraceSaveFormat::Native, "tmcap"),
            1 | 2 => (crate::TraceSaveFormat::SazExtended, "saz"),
            _ => break,
        };
        path = root
            .path()
            .join(format!("attempts-{generation}.{extension}"));
        workspace
            .save_traffic_trace(
                path.clone(),
                crate::TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn native_raw_deflate_request_opens_in_the_body_inspector() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("raw-deflate.tmcap");
    // Synthetic Compact Binary field 1 = "3.0", followed by BT_STOP.
    let decoded = [0x29, 0x03, b'3', b'.', b'0', 0x00];
    let encoded = vec![0xd3, 0x64, 0x36, 0xd6, 0x33, 0x60, 0x00, 0x00];
    let mut request_head = head("https://example.invalid/telemetry".into());
    if let CaptureRecordKind::RequestHead { headers, .. } = &mut request_head.kind {
        *headers = vec![
            header("content-type", "application/bond-compact-binary"),
            header("content-encoding", "deflate"),
            header("content-length", &encoded.len().to_string()),
        ];
    }
    let mut records = vec![
        request_head,
        body(encoded.len(), Some(encoded.clone())),
        record(CaptureRecordKind::Completed),
    ];
    for (index, record) in records.iter_mut().enumerate() {
        record.sequence = index as u64 + 1;
    }
    write_records(&path, records);
    let workspace = app(root.path());
    workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap();
    let row = workspace
        .query_sessions(crate::SessionQueryInput::default())
        .unwrap()
        .sessions
        .remove(0);
    for decode_content in [true, false] {
        let inspection = workspace
            .inspect_body(crate::BodyInspectionRequest {
                session_id: row.id.clone(),
                boundary: "client-request".into(),
                representation: crate::BodyRepresentation::Auto,
                decode_content,
                offset: 0,
                max_bytes: None,
            })
            .await
            .unwrap();
        assert_eq!(inspection.representation, "bytes");
        assert_eq!(inspection.decoded, decode_content);
        assert_eq!(inspection.warning, None);
        let expected = if decode_content {
            &decoded[..]
        } else {
            &encoded[..]
        };
        assert_eq!(inspection.display_bytes, expected.len());
        assert_eq!(
            inspection.bytes_base64.as_deref(),
            Some(
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, expected)
                    .as_str()
            )
        );
        assert_eq!(inspection.metadata.retained_bytes, encoded.len() as u64);
    }
}

#[test]
fn native_rejects_retained_bytes_exceeding_segment_observation() {
    for count in [0, 1] {
        let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::format_maximum()).unwrap();
        assert!(
            writer.append(&body(count, Some(vec![1, 2]))).is_err(),
            "accepted two saved bytes with byte_count={count}"
        );
    }
}

#[test]
#[cfg(target_pointer_width = "64")]
fn native_rejects_overflowing_observed_body_count() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("overflow.tmcap");
    write_records(&path, vec![body(usize::MAX, None), body(1, None)]);
    assert!(read(&path).is_err());
}

#[test]
fn native_charges_retained_target_and_caller_strings() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("strings.tmcap");
    for caller in [false, true] {
        let mut charges = Vec::new();
        for size in [0, 16 * 1024] {
            let record = if caller {
                record(CaptureRecordKind::ExchangeStarted {
                    client_addr: "127.0.0.1:1234".into(),
                    client_identity: ClientIdentity::LocalProcess {
                        pid: 7,
                        name: Some("x".repeat(size)),
                    },
                    listener_addr: "127.0.0.1:8888".into(),
                    authority: "example.invalid".into(),
                    started_unix_nanos: 0,
                })
            } else {
                head(format!("https://example.invalid/{}", "x".repeat(size)))
            };
            write_records(&path, vec![record]);
            charges.push(read(&path).unwrap().index_bytes);
        }
        assert!(
            charges[1] >= charges[0] + 16 * 1024,
            "uncharged caller={caller}: {charges:?}"
        );
    }
}

#[test]
fn native_charges_shared_certificate_der_once_per_import() {
    let ca = transmog_tls::ProxyCa::generate("Native import accounting test", 1).unwrap();
    let der = ca.certificate().to_der().unwrap();
    let evidence = transmog_core::performance::PerformanceEvidence {
        transports: vec![transmog_core::performance::TransportObservation {
            leg: "upstream".into(),
            connection_id: "shared".into(),
            tls: Some(transmog_core::TlsEvidence {
                server_chain: vec![transmog_core::PublicCertificate {
                    sha256: hex::encode(Sha256::digest(&der)),
                    der: der.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    let certificate_bytes: usize = evidence
        .transports
        .iter()
        .filter_map(|transport| transport.tls.as_ref())
        .flat_map(|tls| tls.server_chain.iter().chain(&tls.client_chain))
        .map(|certificate| certificate.der.len())
        .sum();
    assert!(certificate_bytes > 0);
    let serialized_bytes = serde_json::to_vec(&evidence).unwrap().len();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("certificates.tmcap");
    // Subtract an otherwise identical row's fixed cost, leaving only performance evidence.
    write_records(&path, vec![record(CaptureRecordKind::Completed)]);
    let fixed = read(&path).unwrap().index_bytes;
    let mut one = record(CaptureRecordKind::Performance(evidence));
    write_records(&path, vec![one.clone()]);
    let first = read(&path).unwrap().index_bytes;
    one.exchange_id = 2;
    write_records(
        &path,
        vec![
            CaptureRecord {
                exchange_id: 1,
                ..one.clone()
            },
            one,
        ],
    );
    let twice = read(&path).unwrap().index_bytes;
    assert_eq!(first - fixed, serialized_bytes + certificate_bytes);
    assert_eq!(twice - 2 * fixed, 2 * serialized_bytes + certificate_bytes);
}

#[test]
fn native_decoded_representation_can_exceed_original_wire_size() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("decoded.tmcap");
    write_records(
        &path,
        vec![
            record(CaptureRecordKind::Unknown {
                kind: "body-representation".into(),
                payload: serde_json::json!({"boundary":"client-request", "contentCodings":[], "observedBytes":1, "retainedBytes":3, "complete":true}),
            }),
            body(3, Some(b"abc".to_vec())),
            record(CaptureRecordKind::Completed),
        ],
    );
    let imported = read(&path).unwrap();
    assert!(imported.bodies[0].complete);
    assert_eq!(imported.bodies[0].observed, 1);
    assert_eq!(imported.bodies[0].source.length(), Some(3));
}

#[test]
fn native_rejects_mismatched_head_boundaries_and_invalid_status() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("heads.tmcap");
    let mut wrong_request = head("https://example.invalid/".into());
    if let CaptureRecordKind::RequestHead { boundary, .. } = &mut wrong_request.kind {
        *boundary = ExchangeBoundary::ClientResponse;
    }
    let cases = std::iter::once(wrong_request).chain(
        [
            (ExchangeBoundary::ClientRequest, 200),
            (ExchangeBoundary::ClientResponse, 99),
            (ExchangeBoundary::ClientResponse, 1000),
        ]
        .into_iter()
        .map(|(boundary, status)| {
            record(CaptureRecordKind::ResponseHead {
                boundary,
                status,
                headers: vec![],
            })
        }),
    );
    for bad in cases {
        write_records(&path, vec![bad]);
        assert!(read(&path).is_err());
    }
}

#[test]
fn native_metadata_growth_enforces_budget_before_retention() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("budget.tmcap");
    write_records(
        &path,
        vec![head(format!(
            "https://example.invalid/{}",
            "x".repeat(2048)
        ))],
    );
    let mut capture =
        CaptureReader::new(File::open(&path).unwrap(), CaptureLimits::default()).unwrap();
    let frame = capture.read_next_indexed().unwrap().unwrap();
    let mut row = NativeSession::default();
    let mut budget = NativeIndex {
        used: MAX_HEAD_BYTES - 1024,
        limit: MAX_HEAD_BYTES,
    };
    assert!(
        apply_native_frame(
            &mut row,
            frame,
            &SourceReader::new(File::open(&path).unwrap()).unwrap(),
            &mut budget,
            &mut NativeSazEvidenceBudget::new(MAX_HEAD_BYTES),
            &mut HashSet::new()
        )
        .is_err()
    );
    assert_eq!(
        row.requests,
        [] as [transmog_session::ObservedRequestHead; 0]
    );
}

fn app(root: &Path) -> crate::Application {
    crate::Application::new(crate::AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(root.join("cache"))),
        ..crate::AppConfig::default()
    })
    .unwrap()
}

#[tokio::test]
async fn netlog_raw_preview_rejects_a_pre_canceled_read_token() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("preview.netlog");
    let document = serde_json::json!({"constants": {}, "events": [
        {"source":{"type":"SOCKET","id":7},"type":"TCP_CONNECT","phase":"PHASE_END","time":"123","params":{"net_error":-118}},
        {"source":{"type":"URL_REQUEST","id":8},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":124,"params":{"url":"https://example.invalid/"}},
    ]});
    std::fs::write(&path, document.to_string()).unwrap();
    let id = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace
        .id;

    // IPC cancellation can arrive before the preview is registered with the worker.
    workspace.cancel_netlog_search(&id, "old-preview");
    let canceled = workspace
        .preview_netlog_event(id.clone(), 0, Some("old-preview".into()))
        .await
        .unwrap_err();
    assert_eq!(canceled.category, crate::ErrorCategory::Unavailable);

    let cleared = workspace.clear_traffic().await.unwrap();
    assert!(cleared.undoable);
    workspace.cancel_netlog_search(&id, "preview-during-clear");
    workspace
        .remove_traffic_entries(&cleared.ids, true)
        .await
        .unwrap();
    let canceled = workspace
        .preview_netlog_event(id.clone(), 0, Some("preview-during-clear".into()))
        .await
        .unwrap_err();
    assert_eq!(canceled.category, crate::ErrorCategory::Unavailable);

    let preview = workspace
        .preview_netlog_event(id, 0, Some("new-preview".into()))
        .await
        .unwrap();
    assert!(preview.json.contains("TCP_CONNECT"));
}

#[tokio::test]
async fn netlog_unsupported_request_diagnostics_include_late_sources() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let browser = root.path().join("skipped.netlog");
    let events: Vec<_> = (1..=1000)
        .map(|id| {
            serde_json::json!({
                "source":{"type":"URL_REQUEST","id":id},
                "type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":id,
                "params":{"url":"https://example.invalid/invalid target"}
            })
        })
        .collect();
    std::fs::write(
        &browser,
        serde_json::json!({"constants": {}, "events":events}).to_string(),
    )
    .unwrap();
    let loaded = workspace
        .import_trace(request(&browser), Arc::new(|_| {}))
        .await
        .unwrap();
    assert_eq!(loaded.issues.len(), 1000);
    let issues = loaded.trace.context["netlogRequestIssues"]
        .as_array()
        .unwrap();
    assert_eq!(issues.len(), 1000);
    assert!(
        issues
            .iter()
            .any(|issue| issue == "Source 1000: unsupported request URL")
    );
}

#[tokio::test]
async fn netlog_diagnostics_only_save_preserves_summary_and_releases_local_events() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let browser = root.path().join("socket.netlog");
    let document = serde_json::json!({
        "constants": {},
        "events": [{"source":{"type":"SOCKET","id":7},
            "type":"TCP_CONNECT_ATTEMPT","phase":"PHASE_END","time":"123",
            "params":{"net_error":-118,"privateExample":"original-only-evidence"}}]
    });
    std::fs::write(&browser, document.to_string()).unwrap();
    let loaded = workspace
        .import_trace(request(&browser), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    assert_eq!(loaded.sessions, 0);
    assert_eq!(loaded.context["netlog"]["failedEventCount"], 1);
    assert_eq!(loaded.context["netlog"]["dnsFailures"], 0);
    assert_eq!(loaded.context["netlog"]["originalEventsAvailable"], true);
    assert!(
        workspace
            .netlog_raw_event(&loaded.id, 0)
            .unwrap()
            .json
            .contains("original-only-evidence")
    );
    let charge = workspace.imported_index_bytes();
    let second = workspace
        .import_trace(request(&browser), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    assert!(workspace.imported_index_bytes() > charge);
    workspace.unload_capture(&second.id).unwrap();
    assert!(workspace.netlog_raw_event(&second.id, 0).is_err());
    assert_eq!(workspace.imported_index_bytes(), charge);
    let review = workspace.review_traffic_export(None).unwrap();
    assert_eq!(review.source_count, 1);
    let saved = root.path().join("socket.tmcap");
    let result = workspace
        .save_workspace_capture(saved.clone(), review.id)
        .await
        .unwrap();
    assert_eq!(result.entries, 0);
    assert!(result.bytes > 0);
    let restored = app(&root.path().join("saved"));
    restored
        .import_trace(request(&saved), Arc::new(|_| {}))
        .await
        .unwrap();
    let summary = restored
        .trace_metadata_list()
        .into_iter()
        .find(|trace| trace.context["netlog"].is_object())
        .unwrap();
    assert_eq!(summary.context["netlog"]["failedEventCount"], 1);
    assert_eq!(summary.context["netlog"]["dnsFailures"], 0);
    assert_ne!(summary.context["netlog"]["originalEventsAvailable"], true);
    assert!(
        !summary
            .context
            .to_string()
            .contains("original-only-evidence")
    );
    assert!(restored.netlog_raw_event(&summary.id, 0).is_err());
    workspace.unload_capture(&loaded.id).unwrap();
    assert_eq!(workspace.imported_index_bytes(), 0);
}

#[tokio::test]
async fn netlog_long_target_and_header_name_survive_native_save_and_reopen() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let source = root.path().join("long-url.netlog");
    let path = format!("/{}✓/../raw%2Fpath", "p".repeat(32 * 1024 - 2));
    let query = format!("key={}&key=%2B?x", "q".repeat(1024 * 1024));
    let url = format!("https://[::1]:8443{path}?{query}#fragment");
    let name = "X".repeat(65_536);
    let document = serde_json::json!({
        "constants": {},
        "events": [
            {"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB",
                "phase":"PHASE_BEGIN","time":1,"params":{"url":url,"method":"GET"}},
            {"source":{"type":"URL_REQUEST","id":7},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "time":2,"params":{"headers":["HTTP/1.1 200 OK",format!("{name}: ok")]}}
        ]
    });
    std::fs::write(&source, document.to_string()).unwrap();
    let imported = workspace
        .import_trace(request(&source), Arc::new(|_| {}))
        .await
        .unwrap();
    assert_eq!(imported.trace.sessions, 1);
    let id = workspace
        .netlog_request_link(&imported.trace.id, "7:1")
        .unwrap();
    let mut rows = workspace
        .session_summaries(std::slice::from_ref(&id))
        .unwrap();
    let full = rows[0].url.clone();
    assert!(full.ends_with(&query));
    crate::SessionSummary::prepare_desktop_rows(&mut rows);
    assert!(rows[0].url_truncated);
    assert!(rows[0].url.ends_with('…'));
    assert!(rows[0].path.ends_with('…'));
    assert_eq!(
        workspace.copy_message_url(&id, "client-request").unwrap(),
        full
    );
    let mut original = String::new();
    loop {
        let page = workspace
            .capture_url_page(&id, "original", original.len())
            .unwrap();
        original.push_str(&page.text);
        if !page.truncated {
            break;
        }
    }
    assert_eq!(original, full);
    let header = workspace
        .capture_header_page(&id, "client-response", 0, 0)
        .unwrap();
    assert_eq!(header.text, format!("{name}: ok"));
    let copy = root.path().join("long-url.tmcap");
    workspace
        .save_traffic_trace(copy.clone(), crate::TraceSaveOptions::default())
        .await
        .unwrap();
    let reopened = read(&copy).unwrap();
    let target = &reopened.sessions[0].request_heads[0].head.target;
    assert_eq!(target.authority, "[::1]:8443");
    assert_eq!(target.path, path);
    assert_eq!(target.query.as_deref(), Some(query.as_str()));
    let headers = &reopened.sessions[0].response_heads[0].head.headers;
    assert_eq!(headers.values(&name).next(), Some(b"ok".as_slice()));
}

#[test]
fn long_recorded_urls_still_validate_authority_path_and_query() {
    let long = "x".repeat(usize::from(u16::MAX));
    for target in [
        format!("https://user@example.invalid/{long}"),
        format!("https://example.invalid\r\n/{long}"),
        format!("https://example.invalid/{long}\0"),
        format!("https://example.invalid/?{long}\n"),
        format!("https://example.invalid/?{long}<"),
    ] {
        assert!(archive_request("GET", &target, vec![]).is_err());
    }
    let target = format!("https://example.invalid/{long}?");
    let head = archive_request("GET", &target, vec![]).unwrap();
    assert_eq!(head.target.query.as_deref(), Some(""));
}

#[tokio::test]
#[ignore = "large desktop import, checkpoint and restore exercise"]
async fn large_har_review_checkpoint_and_restore() {
    use std::io::Write as _;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("large.har");
    let entries = MAX_SESSIONS + 1;
    {
        let mut file = std::io::BufWriter::new(File::create(&path).unwrap());
        file.write_all(br#"{"log":{"version":"1.2","entries":["#)
            .unwrap();
        for index in 0..entries {
            if index != 0 {
                file.write_all(b",").unwrap();
            }
            file.write_all(br#"{"startedDateTime":"2026-01-01T00:00:00Z","time":1,"request":{"method":"GET","url":"https://example.invalid/","headers":[]},"response":{"status":204,"headers":[]}}"#).unwrap();
        }
        file.write_all(b"]}}").unwrap();
        file.flush().unwrap();
    }
    let workspace = app(root.path());
    let imported = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap();
    assert_eq!(imported.trace.sessions, entries);
    assert_eq!(
        workspace.review_traffic_export(None).unwrap().entries,
        entries
    );
    workspace
        .checkpoint_workspace_traffic(root.path())
        .await
        .unwrap();
    drop(workspace);
    let restored = app(&root.path().join("restored"));
    let checkpoint = root
        .path()
        .join(crate::Application::WORKSPACE_TRAFFIC_CHECKPOINT);
    let prepared = restored
        .prepare_trace_import(request(&checkpoint))
        .unwrap()
        .require_sealed_native();
    let result = restored
        .import_prepared_trace(prepared, None, Arc::new(|_| {}))
        .await
        .unwrap();
    assert_eq!(result.trace.sessions, entries);
    assert_eq!(
        restored.review_traffic_export(None).unwrap().entries,
        entries
    );
}

#[tokio::test]
async fn netlog_checkpoint_preserves_deep_polled_data() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("deep.netlog");
    let mut nested = serde_json::json!(0);
    for _ in 0..126 {
        nested = Value::Array(vec![nested]);
    }
    let mut document = serde_json::json!({
        "constants": {},
        "events": [{"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB",
            "phase":"PHASE_BEGIN","time":1,"params":{"url":"https://example.invalid/"}}],
    });
    document["polledData"] = nested.clone();
    std::fs::write(&path, document.to_string()).unwrap();
    workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap();
    workspace
        .checkpoint_workspace_traffic(root.path())
        .await
        .unwrap();
    let restored = read(
        &root
            .path()
            .join(crate::Application::WORKSPACE_TRAFFIC_CHECKPOINT),
    )
    .unwrap();
    assert_eq!(
        restored.sources.values().next().unwrap().context["polledData"],
        nested
    );

    let archive = root.path().join("deep.saz");
    workspace
        .save_traffic_trace(
            archive.clone(),
            crate::TraceSaveOptions {
                format: crate::TraceSaveFormat::SazExtended,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let viewer = app(&root.path().join("viewer"));
    viewer
        .import_trace(request(&archive), Arc::new(|_| {}))
        .await
        .unwrap();
    let id = viewer
        .session_service()
        .catalog()
        .project_retained(|s| format!("{:032x}", s.exchange_id.0))
        .pop()
        .unwrap();
    let trace_id = viewer.traces.entry(&id).unwrap().trace_id;
    assert_eq!(
        viewer.trace_metadata(&trace_id).unwrap().context["polledData"],
        nested
    );
}

#[tokio::test]
async fn netlog_oversized_metadata_follows_the_current_export_selection() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("large.netlog");
    let bytes = 16 * 1024 * 1024 + 1;
    let document = serde_json::json!({
        "constants": {},
        "events": [{"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB",
            "phase":"PHASE_BEGIN","time":1,"params":{"url":"https://example.invalid/"}}],
        "polledData": {"large":"x".repeat(bytes)}
    });
    std::fs::write(&path, document.to_string()).unwrap();
    let source = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    let inspection = workspace
        .inspect_trace_metadata(crate::ImportRequest {
            path: path.clone(),
            password: None,
            max_file_bytes: u64::MAX,
        })
        .await
        .unwrap();
    let preview = workspace
        .desktop_inspection_preview(inspection.clone())
        .unwrap();
    let snapshot = preview.inspection_id.unwrap();
    assert!(preview.preview.unwrap().ends_with('…'));
    let page = workspace.inspection_metadata_page(&snapshot, 0).unwrap();
    assert!(page.truncated && page.text.contains("polledData"));
    workspace.desktop_inspection_preview(inspection).unwrap();
    assert!(workspace.inspection_metadata_page(&snapshot, 0).is_err());
    let copy = root.path().join("large.tmcap");
    let review = workspace.review_traffic_export(None).unwrap();
    assert_eq!(review.entries, 1);
    workspace
        .save_workspace_capture(copy.clone(), review.id)
        .await
        .unwrap();
    workspace
        .checkpoint_workspace_traffic(root.path())
        .await
        .unwrap();
    for file in [
        &copy,
        &root
            .path()
            .join(crate::Application::WORKSPACE_TRAFFIC_CHECKPOINT),
    ] {
        let restored = read(file).unwrap();
        assert_eq!(restored.sessions.len(), 1);
        assert_eq!(
            restored.sources.values().next().unwrap().context["polledData"],
            document["polledData"]
        );
    }

    let id = workspace.netlog_request_link(&source.id, "7:1").unwrap();
    workspace
        .remove_traffic_entries(&[id], false)
        .await
        .unwrap();
    let review = workspace.review_traffic_export(None).unwrap();
    assert_eq!(review.entries, 0);
    assert_eq!(review.source_count, 1);
    let copy = root.path().join("diagnostics-only.tmcap");
    workspace
        .save_workspace_capture(copy.clone(), review.id)
        .await
        .unwrap();
    let reopened = read(&copy).unwrap();
    assert!(reopened.sessions.is_empty());
    let summary = reopened.sources.values().next().unwrap();
    assert_eq!(summary.sessions, 1);
    assert_eq!(summary.context["netlog"]["eventCount"], 1);
    assert_eq!(summary.context["polledData"], document["polledData"]);
    let original = workspace.trace_metadata(&source.id).unwrap();
    assert_eq!(original.context["polledData"], document["polledData"]);
}

#[tokio::test]
async fn netlog_checkpoint_respects_clear_and_unrelated_undo_expiry() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let requests = root.path().join("requests.netlog");
    let diagnostics = root.path().join("diagnostics.netlog");
    std::fs::write(&requests, r#"{"constants":{},"events":[{"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":1,"params":{"url":"https://example.invalid/"}}]}"#).unwrap();
    std::fs::write(&diagnostics, r#"{"constants":{},"events":[{"source":{"type":"HOST_RESOLVER_MANAGER_REQUEST","id":9},"type":"HOST_RESOLVER_MANAGER_REQUEST","phase":"PHASE_END","time":1,"params":{"net_error":-105}}]}"#).unwrap();
    let import = |path| workspace.import_trace(request(path), Arc::new(|_| {}));
    import(&requests).await.unwrap();
    let old_requests = workspace.service.catalog().ordered_visible_ids();
    assert_eq!(old_requests.len(), 1);
    assert!(workspace.clear_traffic().await.unwrap().undoable);
    let checkpoint = root
        .path()
        .join(crate::Application::WORKSPACE_TRAFFIC_CHECKPOINT);
    workspace
        .checkpoint_workspace_traffic(root.path())
        .await
        .unwrap();
    assert_eq!(std::fs::metadata(&checkpoint).unwrap().len(), 0);

    let log = import(&diagnostics).await.unwrap().trace;
    let expired = workspace.service.catalog().forget_dismissed(&old_requests);
    workspace.traces.forget_entries(&expired);
    assert!(workspace.netlog_raw_event(&log.id, 0).is_ok());
    workspace
        .checkpoint_workspace_traffic(root.path())
        .await
        .unwrap();
    let checkpoint_data = read(&checkpoint).unwrap();
    assert_eq!(checkpoint_data.sessions.len(), 0);
    assert_eq!(checkpoint_data.sources.len(), 1);
    assert_eq!(
        checkpoint_data.sources.values().next().unwrap().context["netlog"]["dnsFailures"],
        1
    );
    drop(checkpoint_data);

    let current = import(&requests).await.unwrap().trace;
    let cleared = workspace.clear_traffic().await.unwrap();
    assert_eq!(cleared.ids.len(), 1);
    assert!(cleared.undoable);
    assert_eq!(cleared.cleared_browser_logs, 1);
    assert_eq!(cleared.cleared_netlogs, std::slice::from_ref(&log.id));
    assert_eq!(cleared.removed_netlogs, std::slice::from_ref(&log.id));
    let mut suspended = [current.id.as_str(), log.id.as_str()];
    suspended.sort_unstable();
    assert_eq!(cleared.suspended_netlogs, suspended);
    assert!(workspace.netlog_raw_event(&log.id, 0).is_err());
    assert!(!workspace.loaded_capture_ids().contains(&log.id));
    workspace
        .checkpoint_workspace_traffic(root.path())
        .await
        .unwrap();
    assert_eq!(std::fs::metadata(&checkpoint).unwrap().len(), 0);

    let restored = workspace.undo_traffic_removal(&cleared.ids).await.unwrap();
    assert_eq!(restored.ids, cleared.ids);
    assert_eq!(restored.restored_netlogs, std::slice::from_ref(&current.id));
    workspace
        .checkpoint_workspace_traffic(root.path())
        .await
        .unwrap();
    let checkpoint_data = read(&checkpoint).unwrap();
    assert_eq!(checkpoint_data.sessions.len(), 1);
    assert_eq!(checkpoint_data.sources.len(), 1);
    assert_eq!(
        checkpoint_data.sources.values().next().unwrap().context["netlog"]["requestCount"],
        1
    );
}

#[tokio::test]
async fn netlog_exporter_follows_capture_details_and_process_filters() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let file = root.path().join("browser.netlog");
    let log = serde_json::json!({
        "constants":{"clientInfo":{"name":"Browser","command_line":"/opt/private/example --profile=hidden"}},
        "events":[{"source":{"type":"URL_REQUEST","id":7}, "type":"URL_REQUEST_START_JOB",
            "phase":"PHASE_BEGIN","time":"1","params":{"method":"GET","url":"https://site.invalid/"}}]
    });
    std::fs::write(&file, log.to_string()).unwrap();
    workspace
        .import_trace(request(&file), Arc::new(|_| {}))
        .await
        .unwrap();
    let check = |workspace: &crate::Application, included: bool| {
        let page = workspace
            .query_sessions(crate::SessionQueryInput {
                filters: vec![crate::SessionColumnFilter {
                    column: crate::workspace::TrafficColumn::Process,
                    operator: crate::FilterOperator::Equals,
                    value: "example".into(),
                }],
                search: Some("example".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.sessions.len(), usize::from(included));
        let all = workspace
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap();
        let row = &all.sessions[0];
        assert_eq!(
            row.caller.process_name.as_deref(),
            included.then_some("example")
        );
        assert_eq!(row.caller.process_id, None);
        assert_eq!(
            row.caller,
            workspace.session_detail(&row.id).unwrap().caller
        );
    };
    check(&workspace, true);
    for include in [true, false] {
        let file = root.path().join(format!("browser-{include}.tmcap"));
        workspace
            .save_traffic_trace(
                file.clone(),
                crate::TraceSaveOptions {
                    include_original_context: include,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let restored = app(&root.path().join(format!("restored-{include}")));
        restored
            .import_trace(request(&file), Arc::new(|_| {}))
            .await
            .unwrap();
        check(&restored, include);
    }
}

#[tokio::test]
async fn netlog_request_links_remain_scoped_after_native_save_and_reopen() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let document = serde_json::json!({
        "constants": {},
        "events": [{"source":{"type":"URL_REQUEST","id":7}, "type":"URL_REQUEST_START_JOB",
            "phase":"PHASE_BEGIN","time":"1","params":{"method":"GET","url":"https://example.invalid/"}}]
    });
    let mut ids = HashSet::new();
    for directory in ["first", "second"] {
        let directory = root.path().join(directory);
        std::fs::create_dir(&directory).unwrap();
        let file = directory.join("capture.json");
        std::fs::write(&file, document.to_string()).unwrap();
        let trace = workspace
            .import_trace(request(&file), Arc::new(|_| {}))
            .await
            .unwrap()
            .trace;
        let id = workspace.netlog_request_link(&trace.id, "7:1").unwrap();
        assert!(ids.insert(id.clone()));
        assert_eq!(
            workspace
                .netlog_events(
                    &trace.id,
                    &crate::netlog_evidence::NetlogEventQuery::default()
                )
                .unwrap()
                .events[0]
                .requests[0]
                .id,
            id
        );
    }
    let file = root.path().join("merged.tmcap");
    workspace
        .save_traffic_trace(file.clone(), crate::TraceSaveOptions::default())
        .await
        .unwrap();
    let restored = app(&root.path().join("restored"));
    restored
        .import_trace(request(&file), Arc::new(|_| {}))
        .await
        .unwrap();
    let links: HashSet<_> = restored
        .trace_metadata_list()
        .iter()
        .filter(|trace| trace.context["netlog"].is_object())
        .map(|trace| restored.netlog_request_link(&trace.id, "7:1").unwrap())
        .collect();
    assert_eq!(links.len(), 2);
    assert!(links.is_disjoint(&ids));

    let removed = links.into_iter().next().unwrap();
    let affected = restored.affected_capture_ids(std::slice::from_ref(&removed));
    restored
        .remove_traffic_entries(&[removed], false)
        .await
        .unwrap();
    assert_eq!(affected.len(), 1);
    for trace in restored.trace_metadata_list() {
        if trace.context["netlog"].is_object() {
            let available = restored.available_netlog_requests(&trace.id, &["7:1".into()]);
            assert_eq!(available.len(), usize::from(!affected.contains(&trace.id)));
        }
    }
}

#[tokio::test]
async fn netlog_request_links_follow_traffic_removal_and_undo() {
    use crate::netlog_evidence::NetlogEventQuery;

    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("requests.netlog");
    std::fs::write(&path, r#"{"constants":{},"events":[
        {"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","time":1,"params":{"url":"https://example.invalid/removed"}},
        {"source":{"type":"URL_REQUEST","id":8},"type":"URL_REQUEST_START_JOB","time":2,"params":{"url":"https://example.invalid/visible"}}
    ]}"#).unwrap();
    let trace = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    let removed = workspace.netlog_request_link(&trace.id, "7:1").unwrap();
    let visible = workspace.netlog_request_link(&trace.id, "8:1").unwrap();
    let available = || {
        let ids = ["7:1", "8:1", "8:1", "unknown"].map(str::to_owned);
        let mut links = workspace.available_netlog_requests(&trace.id, &ids);
        links.sort();
        links
    };
    assert_eq!(available(), ["7:1", "8:1"]);
    let search = |value: &str| {
        workspace
            .netlog_events(
                &trace.id,
                &NetlogEventQuery {
                    search: Some(value.into()),
                    ..Default::default()
                },
            )
            .unwrap()
    };
    let window = || {
        workspace
            .netlog_events(
                &trace.id,
                &NetlogEventQuery {
                    window: Some(crate::netlog_evidence::WindowRequest::default()),
                    search: Some(removed.clone()),
                    ..Default::default()
                },
            )
            .unwrap()
            .matched
    };
    assert_eq!(window(), Some(1));
    assert_eq!(search(&removed).events[0].requests[0].id, removed);

    workspace
        .remove_traffic_entries(std::slice::from_ref(&removed), false)
        .await
        .unwrap();
    assert!(workspace.session_detail(&removed).is_err());
    assert_eq!(workspace.netlog_request_link(&trace.id, "7:1"), None);
    assert_eq!(available(), ["8:1"]);
    assert_eq!(search(&removed).total, 0);
    assert_eq!(window(), Some(0));
    let original = search("7:1");
    assert_eq!(original.total, 1);
    assert!(original.events[0].requests.is_empty());
    assert!(
        workspace
            .netlog_raw_event(&trace.id, original.events[0].index)
            .is_ok()
    );
    assert_eq!(search(&visible).events[0].requests[0].id, visible);

    workspace
        .remove_traffic_entries(std::slice::from_ref(&removed), true)
        .await
        .unwrap();
    assert_eq!(
        workspace.netlog_request_link(&trace.id, "7:1").as_ref(),
        Some(&removed)
    );
    assert_eq!(search(&removed).events[0].requests[0].id, removed);
    assert_eq!(available(), ["7:1", "8:1"]);

    let cleared = workspace.clear_traffic().await.unwrap();
    assert_eq!(available(), Vec::<String>::new());
    assert!(cleared.undoable);
    assert!(
        workspace
            .netlog_events(&trace.id, &NetlogEventQuery::default())
            .is_err()
    );
    assert!(workspace.netlog_raw_event(&trace.id, 0).is_err());
    workspace
        .remove_traffic_entries(&cleared.ids, true)
        .await
        .unwrap();
    assert_eq!(search(&removed).events[0].requests[0].id, removed);
    assert_eq!(window(), Some(1));
}

#[tokio::test]
async fn netlog_clear_undo_and_redo_accept_batches_above_the_selection_limit() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("large-clear.netlog");
    std::fs::write(
        &path,
        r#"{"constants":{},"events":[{"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","params":{"url":"https://example.invalid/"}}]}"#,
    )
    .unwrap();
    let trace = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    let cleared = workspace.clear_traffic().await.unwrap();
    assert!(cleared.undoable);
    assert_eq!(cleared.ids.len(), 1);

    // Model a large Clear whose other entries have already been evicted.
    let mut ids: Vec<_> = (1_u64..=200_000).map(|id| format!("{id:032x}")).collect();
    ids.extend(cleared.ids.iter().cloned());
    assert_eq!(
        workspace.remove_traffic_entries(&ids, true).await.unwrap(),
        cleared.ids
    );
    assert!(workspace.netlog_raw_event(&trace.id, 0).is_ok());

    assert_eq!(
        workspace.remove_traffic_entries(&ids, false).await.unwrap(),
        cleared.ids
    );
    assert_eq!(
        workspace.remove_traffic_entries(&ids, true).await.unwrap(),
        cleared.ids
    );
    assert_eq!(
        workspace
            .redo_traffic_clear(&ids, cleared.undo_seconds.is_some())
            .await
            .unwrap(),
        cleared.ids
    );
    assert!(workspace.netlog_raw_event(&trace.id, 0).is_err());
}

#[tokio::test]
async fn netlog_clear_releases_a_superseded_undo_lease() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("undo.netlog");
    std::fs::write(&path, r#"{"constants":{},"events":[
        {"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","time":1,"params":{"url":"https://example.invalid/"}}
    ]}"#).unwrap();
    let source = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    let lease = {
        let state = workspace.traces.lock();
        Arc::downgrade(
            state.artifacts[&source.id]
                .netlog_evidence
                .as_ref()
                .unwrap(),
        )
    };
    let first = workspace.clear_traffic().await.unwrap();
    assert!(first.undoable && lease.upgrade().is_some());
    assert!(first.undo_expires_at.is_none());
    workspace
        .remove_traffic_entries(&first.ids, true)
        .await
        .unwrap();
    assert!(workspace.netlog_raw_event(&source.id, 0).is_ok());
    let other = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    let earliest = millis(SystemTime::now() + crate::traffic_clear::UNDO_DURATION);
    let redone = workspace
        .redo_traffic_clear_with_sources(&first.ids, true)
        .await
        .unwrap();
    assert_eq!(redone.ids, first.ids);
    assert_eq!(redone.suspended_netlogs, std::slice::from_ref(&source.id));
    let latest = millis(SystemTime::now() + crate::traffic_clear::UNDO_DURATION);
    assert!((earliest..=latest).contains(&redone.undo_expires_at.unwrap()));
    assert!(workspace.netlog_raw_event(&source.id, 0).is_err());
    assert!(workspace.netlog_raw_event(&other.id, 0).is_ok());
    assert_eq!(workspace.traffic_clear_expirations.lock().unwrap().len(), 1);
    for _ in 0..3 {
        assert_eq!(
            workspace
                .remove_traffic_entries(&first.ids, true)
                .await
                .unwrap(),
            first.ids
        );
        assert_eq!(workspace.traffic_clear_expirations.lock().unwrap().len(), 0);
        assert_eq!(
            workspace
                .redo_traffic_clear(&first.ids, true)
                .await
                .unwrap(),
            first.ids
        );
        assert_eq!(workspace.traffic_clear_expirations.lock().unwrap().len(), 1);
    }
    let replaced = workspace
        .clear_traffic_replacing_undo(&first.ids)
        .await
        .unwrap();
    assert_eq!(replaced.removed_netlogs, std::slice::from_ref(&source.id));
    assert_eq!(replaced.suspended_netlogs, std::slice::from_ref(&other.id));
    assert_eq!(workspace.traffic_clear_expirations.lock().unwrap().len(), 0);
    assert!(lease.upgrade().is_none());
    assert_eq!(
        workspace
            .remove_traffic_entries(&first.ids, true)
            .await
            .unwrap(),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn netlog_clear_reports_removed_metadata_and_keeps_requestless_annotations() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let requests = root.path().join("requests.netlog");
    let diagnostics = root.path().join("annotated.netlog");
    std::fs::write(&requests, r#"{"constants":{},"events":[{"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","params":{"url":"https://example.invalid/"}}]}"#).unwrap();
    std::fs::write(&diagnostics, r#"{"constants":{},"events":[{"source":{"type":"HOST_RESOLVER_MANAGER_REQUEST","id":9},"type":"HOST_RESOLVER_MANAGER_REQUEST","phase":"PHASE_END","params":{"net_error":-105}}]}"#).unwrap();
    let import = |path| workspace.import_trace(request(path), Arc::new(|_| {}));
    let requests = import(&requests).await.unwrap().trace;
    let diagnostics = import(&diagnostics).await.unwrap().trace;
    {
        let mut state = workspace.traces.lock();
        let metadata = state.metadata.get_mut(&diagnostics.id).unwrap();
        metadata.context["incidentMarkers"] = serde_json::json!([]);
        metadata.context["reproduction"] = "Test context".into();
        metadata.context["polledData"] = serde_json::json!({});
        metadata.context["userComments"] = "Browser comment".into();
        metadata.context["netlogRequestIssues"] =
            serde_json::json!(["Source 2: unsupported request URL"]);
        // Charge Clear at the non-undoable threshold without a large fixture.
        state.index_bytes = 1_000_000_000;
    }

    let cleared = workspace.clear_traffic().await.unwrap();
    assert_eq!(cleared.ids.len(), 1);
    assert!(!cleared.undoable);
    assert_eq!(cleared.cleared_browser_logs, 1);
    assert_eq!(
        cleared.cleared_netlogs,
        std::slice::from_ref(&diagnostics.id)
    );
    assert_eq!(cleared.removed_netlogs, std::slice::from_ref(&requests.id));
    assert!(workspace.traces.metadata(&requests.id).is_none());
    let remaining = workspace.traces.metadata(&diagnostics.id).unwrap();
    assert_eq!(remaining.context["incidentMarkers"], serde_json::json!([]));
    assert_eq!(remaining.context["reproduction"], "Test context");
    for key in [
        "netlog",
        "netlogRequestIssues",
        "constants",
        "polledData",
        "userComments",
    ] {
        assert!(remaining.context.get(key).is_none());
    }
}

#[tokio::test]
async fn netlog_evidence_rejects_in_place_edits_with_unchanged_file_metadata() {
    use std::io::{Seek as _, Write as _};
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("edited.netlog");
    let original = r#"{"constants":{},"events":[
        {"source":{"type":"SOCKET","id":7},"type":"TCP_CONNECT_ATTEMPT","params":{"net_error":-118}},
        PAD{"source":{"type":"SOCKET","id":8},"type":"SOCKET_ALIVE"}
    ]}"#
        .replace("PAD", &" ".repeat(64 * 1024));
    std::fs::write(&path, &original).unwrap();
    let source = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    assert!(
        workspace
            .netlog_raw_event(&source.id, 0)
            .unwrap()
            .json
            .contains("-118")
    );
    assert!(
        workspace
            .netlog_raw_event(&source.id, 1)
            .unwrap()
            .json
            .contains("SOCKET_ALIVE")
    );
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(std::io::SeekFrom::Start(
        original.find("-118").unwrap() as u64
    ))
    .unwrap();
    file.write_all(b"-117").unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    drop(file);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        modified
    );
    assert!(
        workspace
            .netlog_raw_event(&source.id, 0)
            .unwrap_err()
            .message
            .contains("changed")
    );
    assert!(
        workspace
            .netlog_raw_event(&source.id, 1)
            .unwrap_err()
            .message
            .contains("changed")
    );
    let query = crate::netlog_evidence::NetlogEventQuery {
        search: Some("-118".into()),
        ..Default::default()
    };
    assert!(
        workspace
            .netlog_events(&source.id, &query)
            .unwrap_err()
            .message
            .contains("changed")
    );
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    assert!(
        workspace
            .netlog_events(&source.id, &query)
            .unwrap_err()
            .message
            .contains("changed")
    );
}

#[tokio::test]
async fn netlog_close_releases_workspace_during_timed_clear_undo() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("close.netlog");
    std::fs::write(&path, r#"{"constants":{},"events":[
        {"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","time":1,"params":{"url":"https://example.invalid/"}}
    ]}"#).unwrap();
    workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap();
    workspace.traces.lock().index_bytes = 100_000_000;
    let earliest = millis(SystemTime::now() + crate::traffic_clear::UNDO_DURATION);
    let cleared = workspace.clear_traffic().await.unwrap();
    assert_eq!(cleared.undo_seconds, Some(300));
    let latest = millis(SystemTime::now() + crate::traffic_clear::UNDO_DURATION);
    assert!((earliest..=latest).contains(&cleared.undo_expires_at.unwrap()));
    let registry = Arc::downgrade(&workspace.traces.state);
    drop(workspace);
    assert!(registry.upgrade().is_none());
}

#[tokio::test]
async fn discard_traffic_cancels_netlog_import_without_closing_workspace() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("discard.netlog");
    std::fs::write(
        &path,
        r#"{"constants":{},"events":[{"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","params":{"url":"https://example.invalid/"}}]}"#,
    )
    .unwrap();
    let (started, ready) = tokio::sync::oneshot::channel();
    let started = Mutex::new(Some(started));
    let (release, blocked) = std::sync::mpsc::channel();
    let blocked = Mutex::new(blocked);
    let progress = Arc::new(move |progress: TraceImportProgress| {
        if progress.completed == progress.total
            && let Some(started) = started.lock().unwrap().take()
        {
            started.send(()).unwrap();
            blocked
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    });
    let other = workspace.clone();
    let input = request(&path);
    let import = tokio::spawn(async move { other.import_trace(input, progress).await });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    workspace.discard_traffic().unwrap();
    release.send(()).unwrap();
    let error = import.await.unwrap().unwrap_err();
    assert!(error.message.contains("canceled"));
    assert_eq!(workspace.loaded_capture_ids(), [] as [String; 0]);
    assert_eq!(
        workspace.service.catalog().retained_ids(),
        [] as [ExchangeId; 0]
    );
    assert!(workspace.trace_metadata_list().is_empty());
    assert_eq!(workspace.imported_index_bytes(), 0);

    let retry = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap();
    assert_eq!(retry.trace.sessions, 1);
    let source = retry.trace.id;
    let requests = workspace.service.catalog().ordered_visible_ids();
    assert_eq!(workspace.traces.group_entries(&source).unwrap(), requests);
    let clear = workspace.clear_traffic().await.unwrap();
    assert!(clear.undoable);
    assert_eq!(workspace.traces.group_entries(&source).unwrap(), requests);
    assert!(workspace.netlog_raw_event(&source, 0).is_err());
    let undo = workspace.undo_traffic_removal(&clear.ids).await.unwrap();
    assert_eq!(undo.ids, clear.ids);
    assert!(workspace.netlog_raw_event(&source, 0).is_ok());

    workspace.discard_traffic().unwrap();
    assert_eq!(workspace.loaded_capture_ids(), [] as [String; 0]);
    assert!(workspace.traces.group_entries(&source).is_err());
}

#[tokio::test]
async fn netlog_timed_clear_notifies_after_capture_is_released() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("expires.netlog");
    std::fs::write(
        &path,
        r#"{"constants":{},"events":[{"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","params":{"url":"https://example.invalid/"}}]}"#,
    )
    .unwrap();
    let trace = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    let mut completion = workspace.subscribe_traffic_undo_expirations();
    let (ids, version) = workspace.service.catalog().dismiss_all_with_version(&[]);
    assert_eq!(ids.len(), 1);
    assert_eq!(
        workspace.traces.suspend_netlog_access().as_slice(),
        std::slice::from_ref(&trace.id)
    );
    assert!(workspace.trace_metadata(&trace.id).is_ok());
    assert!(!completion.has_changed().unwrap());

    let earliest = millis(SystemTime::now());
    let deadline = crate::traffic_clear::update_undo_expirations(
        &workspace,
        Some((version.unwrap(), std::time::Duration::ZERO)),
    );
    assert!((earliest..=millis(SystemTime::now())).contains(&deadline.unwrap()));
    tokio::time::timeout(std::time::Duration::from_secs(5), completion.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(workspace.trace_metadata_list().is_empty());
}

#[tokio::test]
async fn netlog_timed_clear_serializes_catalog_and_index_release() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("expiring.netlog");
    std::fs::write(
        &path,
        r#"{"constants":{},"events":[{"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","params":{"url":"https://example.invalid/"}}]}"#,
    )
    .unwrap();
    let trace = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    let catalog = workspace.service.catalog().clone();
    let (_, version) = catalog.dismiss_all_with_version(&[]);
    let version = version.unwrap();
    workspace.traces.suspend_netlog_access();

    // Pause at the point where the old request is absent but its index is still charged.
    let (catalog_released, reached) = tokio::sync::oneshot::channel();
    let (resume, paused) = std::sync::mpsc::channel();
    let expiry = workspace.traces.deferred_release_entries(move || {
        let removed = catalog.forget_dismissal_version(version);
        catalog_released.send(()).unwrap();
        paused.recv_timeout(Duration::from_secs(5)).unwrap();
        removed
    });
    let releasing = tokio::task::spawn_blocking(expiry);
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .unwrap()
        .unwrap();
    let catalog_empty = workspace.service.catalog().retained_ids().is_empty();
    let index_retained = workspace.imported_index_bytes() > 0;
    let clear_blocked = workspace.traces.publication.try_lock().is_err();
    resume.send(()).unwrap();
    releasing.await.unwrap();

    assert!(catalog_empty);
    assert!(index_retained);
    assert!(clear_blocked);
    assert_eq!(workspace.imported_index_bytes(), 0);
    assert!(workspace.trace_metadata(&trace.id).is_err());
}

#[tokio::test]
async fn netlog_timed_clear_releases_index_charge_with_retained_group_metadata() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    workspace.traces.retain_group_sources();
    let path = root.path().join("retained-group.netlog");
    std::fs::write(
        &path,
        r#"{"constants":{},"events":[{"source":{"type":"URL_REQUEST","id":7},"type":"URL_REQUEST_START_JOB","params":{"url":"https://example.invalid/"}}]}"#,
    )
    .unwrap();
    let trace = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    let retained = workspace.imported_index_bytes();
    let mut completion = workspace.subscribe_traffic_undo_expirations();
    let (ids, version) = workspace.service.catalog().dismiss_all_with_version(&[]);
    assert_eq!(ids.len(), 1);
    workspace.traces.suspend_netlog_access();

    let _ = crate::traffic_clear::update_undo_expirations(
        &workspace,
        Some((version.unwrap(), std::time::Duration::ZERO)),
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), completion.changed())
        .await
        .unwrap()
        .unwrap();

    assert!(workspace.loaded_capture_ids().contains(&trace.id));
    assert!(workspace.trace_metadata(&trace.id).is_ok());
    assert!(workspace.traces.netlog_source_evidence(&trace.id).is_none());
    let metadata_bytes = workspace.traces.lock().metadata_bytes as u64;
    assert!(retained > metadata_bytes);
    assert_eq!(workspace.imported_index_bytes(), metadata_bytes);
    assert_eq!(workspace.traces.lock().bounded_metadata_bytes(), 0);
}

#[tokio::test]
async fn netlog_selected_copy_contains_only_included_request_evidence() {
    let root = tempfile::tempdir().unwrap();
    let workspace = app(root.path());
    let path = root.path().join("cookies.netlog");
    let events: Vec<_> = [7, 8].into_iter().flat_map(|id| {
        let source = serde_json::json!({"type":"URL_REQUEST","id":id});
        [
            serde_json::json!({"source":source,"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN",
                "time":1,"params":{"url":"https://example.invalid/","method":"GET"}}),
            serde_json::json!({"source":source,"type":"COOKIE_INCLUSION_STATUS","time":2,
                "params":{"operation":"send","status":"EXCLUDE_SECURE_ONLY","cookie":"only-in-the-original-event"}}),
            serde_json::json!({"source":source,"type":"COOKIE_INCLUSION_STATUS","time":3,
                "params":{"operation":"store","status":"INCLUDE, DO_NOT_WARN, NO_EXEMPTION","cookie":"only-in-the-original-event"}}),
        ]
    }).collect();
    std::fs::write(
        &path,
        serde_json::json!({"constants":{},"events":events}).to_string(),
    )
    .unwrap();
    let source = workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap()
        .trace;
    let id = workspace.netlog_request_link(&source.id, "7:1").unwrap();
    {
        let mut traces = workspace.traces.lock();
        let metadata = traces.metadata.get_mut(&source.id).unwrap();
        // The saved selection must remain reopenable even when its original source was large.
        metadata.sessions = MAX_SESSIONS + 1;
        let summary = &mut metadata.context["netlog"];
        // The capture-wide projection can omit a request that fits by itself.
        summary["requests"].as_object_mut().unwrap().remove("7:1");
        summary["requestEvidenceLimited"] = true.into();
    }
    let review = workspace
        .review_traffic_export(Some(crate::comparison::ComparisonScope::Selected {
            ids: vec![id],
        }))
        .unwrap();
    for include in [false, true] {
        let destination = root.path().join(format!("selected-{include}.tmcap"));
        workspace
            .save_traffic_trace(
                destination.clone(),
                crate::TraceSaveOptions {
                    review_id: Some(review.id.clone()),
                    include_original_context: include,
                    redact_sensitive_headers: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let data = read(&destination).unwrap();
        assert_eq!(data.sessions.len(), 1);
        let saved_source = data.sources.values().next().unwrap();
        assert_eq!(saved_source.sessions, MAX_SESSIONS + 1);
        let context = &saved_source.context;
        if include {
            let requests = context["netlog"]["requests"].as_object().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(
                requests["7:1"]["cookies"][0]["reasons"][0],
                "EXCLUDE_SECURE_ONLY"
            );
            assert_eq!(
                requests["7:1"]["cookies"][1],
                serde_json::json!({"eventIndex": 2, "operation": "store", "included": true, "reasons": []})
            );
            assert_eq!(context["netlog"]["requestEvidenceLimited"], false);
        } else {
            assert!(context.get("netlog").is_none());
        }
        assert!(!context.to_string().contains("only-in-the-original-event"));
    }
}

fn assert_empty(app: &crate::Application, id: ExchangeId) {
    assert!(app.trace_metadata_list().is_empty());
    assert_eq!(
        app.query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions,
        [] as [crate::SessionSummary; 0]
    );
    assert_eq!(
        app.body_store().unwrap().metadata(id),
        [] as [crate::StoredBodyMetadata; 0]
    );
    assert_eq!(app.traces.retained_index_bytes(), 0);
}

#[test]
fn cancellation_while_waiting_for_publication_has_no_side_effects() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("cancel.tmcap");
    write_records(
        &path,
        vec![
            body(3, Some(b"abc".to_vec())),
            record(CaptureRecordKind::Completed),
        ],
    );
    let workspace = app(root.path());
    let canceled = Arc::new(AtomicBool::new(false));
    let (data, trace, _) = TraceRegistry::read(&request(&path), &canceled, &|_| {}).unwrap();
    let id = data.sessions[0].exchange_id;
    let publication = workspace.traces.publication.lock().unwrap();
    let other = workspace.clone();
    let worker_canceled = canceled.clone();
    let (ready, started) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        ready.send(()).unwrap();
        other.traces.publish_import(
            data,
            &other.service,
            other.body_store().unwrap(),
            trace,
            &worker_canceled,
        )
    });
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    canceled.store(true, Ordering::Release);
    drop(publication);
    let error = worker.join().unwrap().unwrap_err();
    assert!(error.message.contains("canceled"));
    assert_empty(&workspace, id);
}

#[tokio::test]
async fn dropping_import_future_cancels_worker_and_releases_slot_when_it_exits() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("aborted.tmcap");
    write_records(
        &path,
        vec![
            body(3, Some(b"abc".to_vec())),
            record(CaptureRecordKind::Completed),
        ],
    );
    let workspace = app(root.path());
    let (started, ready) = tokio::sync::oneshot::channel();
    let started = Mutex::new(Some(started));
    let (release, blocked) = std::sync::mpsc::channel();
    let blocked = Mutex::new(blocked);
    let progress = Arc::new(move |_: TraceImportProgress| {
        if let Some(started) = started.lock().unwrap().take() {
            started.send(()).unwrap();
            blocked
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    });
    let other = workspace.clone();
    let input = request(&path);
    let import = tokio::spawn(async move { other.import_trace(input, progress).await });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    import.abort();
    assert!(import.await.unwrap_err().is_cancelled());
    {
        let state = workspace.traces.lock();
        assert_eq!(
            state.operations.len(),
            1,
            "worker still holds its bounded slot"
        );
        assert!(state.operations["native-review"].load(Ordering::Acquire));
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !workspace.traces.lock().operations.is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert_empty(&workspace, ExchangeId(1));
    // The same caller key is reusable after the old worker finishes.
    workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap();
    assert!(workspace.traces.lock().operations.is_empty());
    assert_eq!(
        workspace
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions
            .len(),
        1
    );
}

fn header(name: &str, value: &str) -> CapturedHeader {
    CapturedHeader {
        name: name.as_bytes().to_vec(),
        value: Some(value.as_bytes().to_vec()),
        original_value_bytes: None,
    }
}

fn failed() -> CaptureRecord {
    record(CaptureRecordKind::Failed {
        category: "Upstream".into(),
        message: "interrupted".into(),
    })
}

#[test]
fn native_samples_after_a_gap_do_not_become_a_false_contiguous_prefix() {
    use std::io::Read;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("sample-gaps.tmcap");
    for first in [None, Some(b"ab".to_vec())] {
        let expected = first.clone().unwrap_or_default();
        write_records(
            &path,
            vec![
                body(3, first),
                body(2, Some(b"de".to_vec())),
                record(CaptureRecordKind::Completed),
            ],
        );
        let imported = read(&path).unwrap();
        let saved = &imported.bodies[0];
        assert_eq!(saved.observed, 5);
        assert!(!saved.complete);
        assert_eq!(saved.source.length(), Some(expected.len() as u64));
        let mut bytes = Vec::new();
        saved
            .source
            .open()
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(
            bytes, expected,
            "samples on either side of a gap were joined"
        );
    }
}

#[tokio::test]
async fn native_incomplete_request_with_trailers_keeps_its_prefix_in_both_saz_profiles() {
    use crate::TraceSaveFormat::{SazExtended, SazStrict};
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("partial.tmcap");
    let boundary = ExchangeBoundary::ClientRequest;
    write_records(
        &source,
        vec![
            head("https://example.invalid/".into()),
            body(12, Some(b"prefix".to_vec())),
            record(CaptureRecordKind::Trailers {
                boundary,
                headers: vec![header("X-End", "recorded")],
            }),
            record(CaptureRecordKind::ResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                status: 204,
                headers: vec![],
            }),
            record(CaptureRecordKind::Completed),
        ],
    );
    let workspace = app(root.path());
    workspace
        .import_trace(request(&source), Arc::new(|_| {}))
        .await
        .unwrap();
    for format in [SazStrict, SazExtended] {
        let copy = root.path().join(format!("{format:?}.saz"));
        workspace
            .save_traffic_trace(
                copy.clone(),
                crate::TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let imported = read(&copy).unwrap();
        let saved = imported
            .bodies
            .iter()
            .find(|body| body.boundary == boundary)
            .unwrap();
        assert!(!saved.complete);
        assert_eq!(saved.source.length(), Some(6), "{format:?}");
        assert_eq!(saved.observed, 6);
        let mut bytes = Vec::new();
        saved
            .source
            .open()
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"prefix");
        let body = imported.sessions[0]
            .bodies
            .iter()
            .find(|body| body.boundary == boundary)
            .unwrap();
        assert!(body.truncated);
        assert_eq!(
            body.trailers.as_ref().unwrap().values("X-End").next(),
            Some(b"recorded".as_slice())
        );
    }
}

#[test]
fn native_admitted_size_detects_missing_request_bytes_but_allows_decoded_copies() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("admitted.tmcap");
    for (expected, decoded, complete) in [(3, false, true), (8, false, false), (1, true, true)] {
        let mut records = vec![
            record(transmog_capture::message_admission_record_kind(Some(expected), false).unwrap()),
            head("https://example.invalid/".into()),
        ];
        if decoded {
            records.push(record(CaptureRecordKind::Unknown {
                kind: "body-representation".into(),
                payload: serde_json::json!({"boundary":"client-request","contentCodings":[],
                    "observedBytes":expected,"retainedBytes":3,"complete":true}),
            }));
        }
        records.push(body(3, Some(b"abc".to_vec())));
        records.push(record(CaptureRecordKind::Completed));
        write_records(&path, records);
        let imported = read(&path).unwrap();
        let saved = &imported.bodies[0];
        assert_eq!(saved.complete, complete, "admitted {expected} bytes");
        assert_eq!(saved.observed, if decoded { expected } else { 3 });
        assert_eq!(saved.source.length(), Some(3));
    }
}

#[test]
fn native_only_uses_unambiguous_decimal_lengths_for_body_completion() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("length.tmcap");
    for (length, expected) in [
        ("3", true),
        ("\t003 ", true),
        ("+3", false),
        ("\u{a0}3", false),
        ("", false),
    ] {
        let mut request = head("https://example.invalid/".into());
        if let CaptureRecordKind::RequestHead { headers, .. } = &mut request.kind {
            headers.push(header("Content-Length", length));
        }
        write_records(
            &path,
            vec![request, body(3, Some(b"abc".to_vec())), failed()],
        );
        assert_eq!(
            read(&path).unwrap().bodies[0].complete,
            expected,
            "{length:?}"
        );
    }
}

#[test]
fn native_bodyless_responses_use_the_method_and_status_on_the_same_leg() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("connect.tmcap");
    for (method, status, bytes, expected) in [
        ("CONNECT", 200, vec![], true),
        ("CONNECT", 299, vec![], true),
        ("CONNECT", 407, vec![], false),
        ("GET", 205, vec![], true),
        ("GET", 200, vec![], false),
        ("CONNECT", 200, vec![1], false),
        ("HEAD", 200, vec![1], false),
    ] {
        let mut records = vec![
            record(CaptureRecordKind::RequestHead {
                boundary: ExchangeBoundary::ClientRequest,
                method: method.into(),
                target: "https://example.invalid:443/".into(),
                headers: vec![],
            }),
            record(CaptureRecordKind::ResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                status,
                headers: vec![header("Content-Length", "42")],
            }),
        ];
        if !bytes.is_empty() {
            records.push(record(CaptureRecordKind::BodySegment {
                boundary: ExchangeBoundary::ClientResponse,
                byte_count: bytes.len(),
                bytes: Some(bytes),
                truncated: false,
            }));
        }
        records.push(failed());
        write_records(&path, records);
        let result = read(&path).unwrap();
        let response = result
            .bodies
            .iter()
            .find(|b| b.boundary == ExchangeBoundary::ClientResponse)
            .unwrap();
        assert_eq!(response.complete, expected, "{method} {status}");
    }
}

#[test]
fn native_transfer_encoding_prevents_content_length_completeness_inference() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("framing.tmcap");
    for (length, bytes, finished, expected) in [
        ("0", vec![], false, false),
        ("3", b"abc".to_vec(), false, false),
        ("1", b"abc".to_vec(), true, true),
    ] {
        let mut request = head("https://example.invalid/".into());
        if let CaptureRecordKind::RequestHead { headers, .. } = &mut request.kind {
            *headers = vec![
                header("Content-Length", length),
                header("Transfer-Encoding", "chunked"),
            ];
        }
        let mut records = vec![request, body(bytes.len(), Some(bytes))];
        if finished {
            records.push(record(CaptureRecordKind::Unknown {
                kind: "body-completed".into(),
                payload: serde_json::json!({"boundary":"client-request"}),
            }));
        }
        records.push(failed());
        write_records(&path, records);
        let imported = read(&path).unwrap();
        assert_eq!(
            imported.bodies[0].complete, expected,
            "length={length}, finished={finished}"
        );
    }
}

#[test]
fn native_response_framing_uses_the_request_method_on_its_own_leg() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("head-method.tmcap");
    for client_is_head in [false, true] {
        let mut records = vec![];
        for (boundary, is_head) in [
            (ExchangeBoundary::ClientRequest, client_is_head),
            (ExchangeBoundary::UpstreamRequest, !client_is_head),
        ] {
            records.push(record(CaptureRecordKind::RequestHead {
                boundary,
                method: if is_head { "HEAD" } else { "GET" }.into(),
                target: "https://example.invalid/".into(),
                headers: vec![],
            }));
        }
        for boundary in [
            ExchangeBoundary::ClientResponse,
            ExchangeBoundary::UpstreamResponse,
        ] {
            records.push(record(CaptureRecordKind::ResponseHead {
                boundary,
                status: 200,
                headers: vec![header("Content-Length", "123")],
            }));
        }
        records.push(failed());
        write_records(&path, records);
        let imported = read(&path).unwrap();
        for (boundary, expected) in [
            (ExchangeBoundary::ClientResponse, client_is_head),
            (ExchangeBoundary::UpstreamResponse, !client_is_head),
        ] {
            assert_eq!(
                imported
                    .bodies
                    .iter()
                    .find(|body| body.boundary == boundary)
                    .unwrap()
                    .complete,
                expected,
                "{boundary:?}"
            );
        }
    }
}

#[test]
fn native_terminal_heads_keep_restored_protocols() {
    use transmog_core::performance::{PerformanceEvidence, ProtocolObservation};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("terminal-protocol.tmcap");
    write_records(
        &path,
        vec![
            head("https://example.invalid/".into()),
            record(CaptureRecordKind::ResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                status: 204,
                headers: vec![],
            }),
            record(CaptureRecordKind::Performance(PerformanceEvidence {
                protocols: ["client-request", "client-response"]
                    .map(|boundary| ProtocolObservation {
                        boundary: boundary.into(),
                        version: "HTTP/2".into(),
                        reason: None,
                    })
                    .to_vec(),
                ..Default::default()
            })),
            record(CaptureRecordKind::Completed),
        ],
    );
    let imported = read(&path).unwrap();
    let snapshot = &imported.sessions[0];
    assert_eq!(
        snapshot.request_heads[0].head.source_version,
        HttpLegVersion::Http2
    );
    let Some(SessionTerminal::Completed(terminal)) = &snapshot.terminal else {
        panic!("missing completed exchange")
    };
    assert_eq!(terminal.request_head.source_version, HttpLegVersion::Http2);
    assert_eq!(terminal.response_head.source_version, HttpLegVersion::Http2);
}

#[tokio::test]
async fn native_late_metadata_error_does_not_publish_prior_valid_rows_or_bodies() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("late-error.tmcap");
    let mut bad = record(CaptureRecordKind::Unknown {
        kind: "body-representation".into(),
        payload: serde_json::json!({"boundary":"client-response", "contentCodings":[false], "observedBytes":0, "retainedBytes":0, "complete":true}),
    });
    bad.exchange_id = 2;
    write_records(
        &path,
        vec![
            body(3, Some(b"abc".to_vec())),
            record(CaptureRecordKind::Completed),
            bad,
        ],
    );
    let workspace = app(root.path());
    assert!(
        workspace
            .import_trace(request(&path), Arc::new(|_| {}))
            .await
            .is_err()
    );
    assert_empty(&workspace, ExchangeId(1));
    assert_eq!(workspace.body_store().unwrap().purge_terminal().unwrap(), 0);
}

#[test]
fn native_observer_loss_stops_retaining_a_contiguous_body_prefix() {
    use std::io::Read;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("observer-gap.tmcap");
    write_records(
        &path,
        vec![
            body(2, Some(b"ab".to_vec())),
            record(CaptureRecordKind::Loss {
                first_missing_sequence: 2,
                count: 1,
                reason: "dropped event".into(),
            }),
            body(2, Some(b"de".to_vec())),
            record(CaptureRecordKind::Completed),
        ],
    );
    let imported = read(&path).unwrap();
    assert_eq!(imported.sessions[0].sequence_loss, 1);
    let saved = &imported.bodies[0];
    assert!(!saved.complete);
    let mut bytes = Vec::new();
    saved
        .source
        .open()
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes, b"ab");
}

#[test]
fn native_misplaced_known_records_are_rejected_instead_of_ignored() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("record-scope.tmcap");
    let mut global_body = body(3, Some(b"abc".to_vec()));
    global_body.exchange_id = 0;
    let mut global_completed = record(CaptureRecordKind::Completed);
    global_completed.exchange_id = 0;
    let global_body_marker = CaptureRecord {
        exchange_id: 0,
        ..record(CaptureRecordKind::Unknown {
            kind: "body-completed".into(),
            payload: serde_json::json!({"boundary":"client-request"}),
        })
    };
    let local_trace_metadata = record(CaptureRecordKind::Unknown {
        kind: "trace-metadata".into(),
        payload: serde_json::json!({}),
    });
    for record in [
        global_body,
        global_completed,
        global_body_marker,
        local_trace_metadata,
    ] {
        write_records(&path, vec![record]);
        assert!(read(&path).is_err(), "accepted misplaced known record");
    }
    // Future extension records remain ignorable in either scope.
    write_records(
        &path,
        [0, 1]
            .map(|exchange_id| CaptureRecord {
                exchange_id,
                ..record(CaptureRecordKind::Unknown {
                    kind: "future-extension".into(),
                    payload: serde_json::json!({}),
                })
            })
            .to_vec(),
    );
    assert!(read(&path).is_ok());
}

#[test]
#[allow(clippy::too_many_lines)]
fn native_import_shared_and_dictionary_bodies_remain_lazy_and_seekable() {
    use std::io::{Read, Seek, SeekFrom, Write};
    use transmog_capture::{CaptureEncoding, CapturePassword};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("paired-bodies.tmcap");
    let mut seed = 0x1234_5678_u32;
    let original: Vec<u8> = (0..128 * 1024)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed.to_le_bytes()[0]
        })
        .collect();
    let mut changed = original.clone();
    changed[70_000..70_100].fill(42);
    for encrypted in [false, true] {
        let password = encrypted.then(|| CapturePassword::new("import test password".into()));
        let options = CaptureEncoding {
            password: password.clone(),
        };
        let mut writer =
            CaptureWriter::with_encoding(Vec::new(), CaptureLimits::default(), &options).unwrap();
        for (boundary, bytes) in [
            (ExchangeBoundary::UpstreamResponse, &original),
            (ExchangeBoundary::ClientResponse, &changed),
        ] {
            for chunk in bytes.chunks(64 * 1024) {
                writer
                    .append(&record(CaptureRecordKind::BodySegment {
                        boundary,
                        byte_count: chunk.len(),
                        bytes: Some(chunk.to_vec()),
                        truncated: false,
                    }))
                    .unwrap();
            }
        }
        writer
            .append(&record(CaptureRecordKind::Completed))
            .unwrap();
        writer.seal().unwrap();
        let bytes = writer.into_inner().unwrap();
        let mut index = CaptureReader::with_password(
            std::io::Cursor::new(&bytes),
            CaptureLimits::default(),
            password.as_ref(),
        )
        .unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = index.read_next_indexed().unwrap() {
            frames.push(frame);
        }
        assert_eq!(
            frames[0].offset, frames[2].offset,
            "first pair must share the object"
        );
        assert!(
            frames[3].frame_bytes < 1024,
            "second pair must use a dictionary"
        );
        std::fs::write(&path, &bytes).unwrap();
        let mut input = request(&path);
        input.password = password;
        let (imported, _, _) =
            TraceRegistry::read(&input, &AtomicBool::new(false), &|_| {}).unwrap();
        for (boundary, expected) in [
            (ExchangeBoundary::UpstreamResponse, &original),
            (ExchangeBoundary::ClientResponse, &changed),
        ] {
            let source = &imported
                .bodies
                .iter()
                .find(|body| body.boundary == boundary)
                .unwrap()
                .source;
            for offset in [0, 65_530, 65_536, 70_010, original.len()] {
                let mut actual = Vec::new();
                source
                    .open_at(offset as u64)
                    .unwrap()
                    .take(512)
                    .read_to_end(&mut actual)
                    .unwrap();
                assert_eq!(&actual, &expected[offset..expected.len().min(offset + 512)]);
            }
            assert!(source.open_at(original.len() as u64 + 1).is_err());
        }
        // Corrupt only the dictionary base, away from the metadata's blocks.
        let corrupt_at = frames[1].offset + 20_000;
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(corrupt_at)).unwrap();
        file.write_all(&[bytes[usize::try_from(corrupt_at).unwrap()] ^ 1])
            .unwrap();
        drop(file);
        // Import must stay lazy even when an unread body is corrupt.
        let (again, _, _) = TraceRegistry::read(&input, &AtomicBool::new(false), &|_| {}).unwrap();
        for data in [&imported, &again] {
            let source = &data
                .bodies
                .iter()
                .find(|body| body.boundary == ExchangeBoundary::ClientResponse)
                .unwrap()
                .source;
            let mut first = Vec::new();
            source
                .open_at(0)
                .unwrap()
                .take(16)
                .read_to_end(&mut first)
                .unwrap();
            assert_eq!(first, changed[..16]);
            assert!(
                source
                    .open_at(70_000)
                    .unwrap()
                    .read_to_end(&mut Vec::new())
                    .is_err()
            );
        }
        drop(imported);
        drop(again);
    }
}

#[test]
fn native_charges_dense_context_allocations() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("dense-context.tmcap");
    let payload = serde_json::json!({"items": vec![Value::Null; 10_000]});
    let minimum = 10_000 * std::mem::size_of::<Value>();
    write_records(
        &path,
        vec![
            CaptureRecord {
                exchange_id: 0,
                sequence: 0,
                kind: CaptureRecordKind::Unknown {
                    kind: "trace-metadata".into(),
                    payload,
                },
            },
            head("https://example.invalid/".into()),
        ],
    );
    assert!(read(&path).unwrap().index_bytes >= minimum);
    let workspace = app(root.path());
    let (mut data, trace, _) =
        TraceRegistry::read(&request(&path), &AtomicBool::new(false), &|_| {}).unwrap();
    // Exercise restricted publication. Desktop files accept the full index.
    data.unbounded = false;
    // A serialized-only charge fits; the retained tree does not.
    workspace.traces.lock().metadata_bytes = MAX_HEAD_BYTES - minimum / 2;
    let result = workspace.traces.publish_import(
        data,
        &workspace.service,
        workspace.body_store().unwrap(),
        trace,
        &AtomicBool::new(false),
    );
    assert!(result.is_err());
    assert_eq!(
        workspace.traces.lock().metadata_bytes,
        MAX_HEAD_BYTES - minimum / 2
    );
    workspace.traces.lock().metadata_bytes = 0;
    assert_empty(&workspace, ExchangeId(1));
    let (data, trace, _) =
        TraceRegistry::read(&request(&path), &AtomicBool::new(false), &|_| {}).unwrap();
    let id = data.sessions[0].exchange_id;
    workspace
        .traces
        .publish_import(
            data,
            &workspace.service,
            workspace.body_store().unwrap(),
            trace,
            &AtomicBool::new(false),
        )
        .unwrap();
    let charged = workspace.traces.lock().metadata_bytes;
    assert!(charged >= minimum);
    workspace.traces.forget_entries(&[]);
    // Publishing clones the returned trace; Vec clones may shrink spare
    // capacity. Recalculation may lower the conservative charge, but must
    // continue covering the retained tree rather than only its JSON bytes.
    let recalculated = workspace.traces.lock().metadata_bytes;
    assert!(recalculated >= minimum && recalculated <= charged);
    workspace.traces.forget_entries(&[]);
    assert_eq!(workspace.traces.lock().metadata_bytes, recalculated);
    workspace.traces.forget_entries(&[id]);
    assert_eq!(workspace.traces.lock().metadata_bytes, 0);
}

#[test]
fn native_representation_allocations_are_charged_before_retention() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("representation-budget.tmcap");
    let payload = serde_json::json!({"boundary":"client-request", "contentCodings":[],
        "observedBytes":0, "retainedBytes":0, "complete":true, "extra":vec![Value::Null; 1000]});
    write_records(
        &path,
        vec![record(CaptureRecordKind::Unknown {
            kind: "body-representation".into(),
            payload,
        })],
    );
    let mut capture =
        CaptureReader::new(File::open(&path).unwrap(), CaptureLimits::default()).unwrap();
    let frame = capture.read_next_indexed().unwrap().unwrap();
    let mut row = NativeSession::default();
    let mut budget = NativeIndex {
        used: MAX_HEAD_BYTES - 10_000,
        limit: MAX_HEAD_BYTES,
    };
    assert!(
        apply_native_frame(
            &mut row,
            frame,
            &SourceReader::new(File::open(&path).unwrap()).unwrap(),
            &mut budget,
            &mut NativeSazEvidenceBudget::new(MAX_HEAD_BYTES),
            &mut HashSet::new()
        )
        .is_err()
    );
    assert!(row.bodies.is_empty());
}

#[test]
fn metadata_budget_includes_sparse_object_node_allocations() {
    // Tiny serialized objects each allocate a full map node, not only a key
    // and value. This shape must not bypass the retained context budget.
    let value = serde_json::json!(
        (0..1000)
            .map(|_| serde_json::json!({"a":null}))
            .collect::<Vec<_>>()
    );
    assert!(json_heap_bytes(&value) >= 1000 * 1024);
}

#[tokio::test]
async fn imported_stream_is_open_at_capture_and_reads_message_payload_lazily() {
    use transmog_core::stream::{StreamMessage, StreamProtocol, StreamState, StreamStatus};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stream.tmcap");
    let message = StreamMessage::new("server", "text", b"live payload".to_vec().into());
    let mut records = vec![
        head("https://example.invalid/socket".into()),
        record(CaptureRecordKind::Completed),
        record(CaptureRecordKind::StreamState(StreamState::now(
            StreamProtocol::WebSocket,
            StreamStatus::Open,
            None,
        ))),
        record(CaptureRecordKind::StreamMessage(message.clone())),
    ];
    // File recording and reopening must preserve history beyond the former 1024-item cap.
    records.extend((0..1199).map(|_| record(CaptureRecordKind::StreamMessage(message.clone()))));
    for (index, record) in records.iter_mut().enumerate() {
        record.sequence = index as u64 + 1;
    }
    write_records(&path, records);
    let data = read(&path).unwrap();
    let mut snapshot = data.sessions[0].clone();
    snapshot.imported = true;
    assert_eq!(snapshot.state(), "open-at-capture");
    assert_eq!(snapshot.stream_history.items.len(), 1200);
    let item = &snapshot.stream_history.items[0];
    assert!(item.message.payload.is_empty());
    assert!(item.source.is_some());
    assert_eq!(item.read().unwrap(), message);

    let workspace = app(root.path());
    workspace
        .import_trace(request(&path), Arc::new(|_| {}))
        .await
        .unwrap();
    let result = workspace
        .search_traffic(
            crate::TrafficSearchRequest {
                operation_id: "stream-search".into(),
                pattern: "live payload".into(),
                mode: crate::TrafficSearchMode::Text,
                case_sensitive: true,
                ignore_diacritics: false,
                metadata: false,
                request_headers: false,
                response_headers: false,
                request_bodies: false,
                response_bodies: true,
                body_limit_bytes: None,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    let page = || workspace.traffic_search_entry_page(&result.id, &result.ids[0], 1000);
    assert_eq!(page().await.unwrap().matches.len(), 200);
    std::fs::File::create(&path).unwrap();
    assert!(page().await.is_err());
}

#[test]
fn imported_stream_diagnostics_do_not_inflate_transfer_counts() {
    use transmog_core::stream::{StreamHistory, StreamMessage};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stream-diagnostics.tmcap");
    let messages = [
        StreamMessage::new("server", "text", b"hello".to_vec().into()),
        StreamMessage::new("server", "unavailable", b"decoder failed".to_vec().into()),
        StreamMessage::new("client", "incomplete", b"partial frame".to_vec().into()),
    ];
    let mut records = vec![head("https://example.invalid/socket".into())];
    let mut live = StreamHistory::default();
    for (index, message) in messages.into_iter().enumerate() {
        live.push(index as u64 + 2, message.clone());
        let mut entry = record(CaptureRecordKind::StreamMessage(message));
        entry.sequence = index as u64 + 2;
        records.push(entry);
    }
    write_records(&path, records);
    let data = read(&path).unwrap();
    let imported = &data.sessions[0].stream_history;
    assert_eq!(imported.observed, live.observed);
    assert_eq!(imported.client_bytes, live.client_bytes);
    assert_eq!(imported.server_bytes, live.server_bytes);
}

#[test]
fn imported_persistent_sse_ids_share_storage_and_index_charge() {
    use transmog_core::stream::StreamMessage;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("shared-sse-id.tmcap");
    let mut message = StreamMessage::new("server", "heartbeat", b":".to_vec().into());
    message.event_id = Some("x".repeat(64 * 1024).into());
    let mut records = vec![head("https://example.invalid/events".into())];
    records.extend((2..=1201).map(|sequence| CaptureRecord {
        exchange_id: 1,
        sequence,
        kind: CaptureRecordKind::StreamMessage(message.clone()),
    }));
    write_records(&path, records);
    let data = read(&path).unwrap();
    let history = &data.sessions[0].stream_history;
    assert_eq!(history.items.len(), 1200);
    let first = history.items[0].message.event_id.as_ref().unwrap();
    for item in &history.items {
        assert!(Arc::ptr_eq(first, item.message.event_id.as_ref().unwrap()));
    }
    assert!(data.stream_index_bytes < 1200 * 1024 + first.len());
    let loaded = history.items[1199].read().unwrap();
    assert_eq!(loaded, message);
    assert!(Arc::ptr_eq(first, loaded.event_id.as_ref().unwrap()));
}

#[tokio::test]
async fn stream_lifetime_boundaries_survive_native_save_and_reimport() {
    use transmog_core::stream::{StreamProtocol, StreamState, StreamStatus};
    let root = tempfile::tempdir().unwrap();
    for (index, (protocol, status)) in [StreamProtocol::WebSocket, StreamProtocol::Sse]
        .into_iter()
        .flat_map(|protocol| {
            [
                StreamStatus::Open,
                StreamStatus::Closed,
                StreamStatus::Failed,
                StreamStatus::Interrupted,
            ]
            .map(|status| (protocol, status))
        })
        .enumerate()
    {
        let input = root.path().join(format!("lifetime-{index}.tmcap"));
        let mut records = vec![head("https://example.invalid/socket".into())];
        for (status, at_millis) in [
            (StreamStatus::Connecting, 1000),
            (StreamStatus::Open, 2000),
            (status, 8000),
        ] {
            records.push(record(CaptureRecordKind::StreamState(StreamState {
                protocol,
                status,
                at_millis,
                reason: None,
            })));
        }
        records.push(record(CaptureRecordKind::Unknown {kind:"stream-summary".into(),payload:serde_json::json!({"openedAt":1000,"establishedAt":2000,"endedAt":if status.is_active() {None} else {Some(8000)},"observedUntil":8000,"elapsedMillis":6000})}));
        for (index, record) in records.iter_mut().enumerate() {
            record.sequence = index as u64 + 1;
        }
        write_records(&input, records);
        let workspace = app(root.path());
        workspace
            .import_trace(request(&input), Arc::new(|_| {}))
            .await
            .unwrap();
        let row = workspace
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions
            .remove(0);
        assert_eq!(row.duration_ms, Some(6000));
        let detail = workspace.session_detail(&row.id).unwrap();
        let stream = detail.stream.unwrap();
        assert_eq!(stream.lifetime.established_at, Some(2000));
        assert_eq!(stream.opened_at, Some(1000));
        assert_eq!(stream.lifetime.observed_until, Some(8000));
        assert!(!stream.lifetime.live);
        let saved = root.path().join(format!("saved-lifetime-{index}.tmcap"));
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
        let saved_data = read(&saved).unwrap();
        let snapshot = &saved_data.sessions[0];
        assert_eq!(snapshot.stream_history.established_at, Some(2000));
        assert_eq!(snapshot.stream_history.opened_at, Some(1000));
        assert_eq!(snapshot.stream_history.elapsed_millis, Some(6000));
        assert_eq!(snapshot.stream_history.observed_until, Some(8000));
        assert_eq!(
            snapshot.stream_history.ended_at,
            if status.is_active() { None } else { Some(8000) }
        );
    }
}

#[test]
fn old_stream_summary_first_observation_is_not_relabelled_as_establishment() {
    use transmog_core::stream::{StreamProtocol, StreamState, StreamStatus};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("old-summary.tmcap");
    let mut records = vec![
        head("https://example.invalid/socket".into()),
        record(CaptureRecordKind::StreamState(StreamState {
            protocol: StreamProtocol::WebSocket,
            status: StreamStatus::Closed,
            at_millis: 8000,
            reason: None,
        })),
        record(CaptureRecordKind::Unknown {
            kind: "stream-summary".into(),
            payload: serde_json::json!({"openedAt":1000,"lastActivity":7000}),
        }),
    ];
    for (index, record) in records.iter_mut().enumerate() {
        record.sequence = index as u64 + 1;
    }
    write_records(&path, records);
    let data = read(&path).unwrap();
    let snapshot = &data.sessions[0];
    assert_eq!(snapshot.stream_history.opened_at, Some(1000));
    assert_eq!(snapshot.stream_history.established_at, None);
    assert_eq!(snapshot.stream_history.lifetime_millis(), None);
}

#[tokio::test]
async fn sse_http_terminals_use_recorded_end_time_and_survive_save_reimport() {
    use transmog_core::performance::{Milestone, PerformanceEvidence, TimingPoint};
    use transmog_core::stream::{StreamMessage, StreamProtocol, StreamState, StreamStatus};
    let root = tempfile::tempdir().unwrap();
    for (index, (category, expected)) in [
        (None, StreamStatus::Closed),
        (Some("Upstream"), StreamStatus::Failed),
        (Some("Cancelled"), StreamStatus::Interrupted),
        (Some("Shutdown"), StreamStatus::Interrupted),
    ]
    .into_iter()
    .enumerate()
    {
        let path = root.path().join(format!("sse-terminal-{index}.tmcap"));
        let mut message = StreamMessage::new("server", "event", b"quiet".to_vec().into());
        message.at_millis = 4000;
        let mut records = vec![
            head("https://example.invalid/events".into()),
            record(CaptureRecordKind::ResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                status: 200,
                headers: vec![header("Content-Type", "text/event-stream")],
            }),
            record(CaptureRecordKind::StreamState(StreamState {
                protocol: StreamProtocol::Sse,
                status: StreamStatus::Open,
                at_millis: 2000,
                reason: None,
            })),
            record(CaptureRecordKind::StreamMessage(message)),
            record(CaptureRecordKind::Performance(PerformanceEvidence {
                points: vec![
                    TimingPoint {
                        milestone: Milestone::RequestHeaders,
                        unix_millis: 1000,
                        offset_micros: 0,
                    },
                    TimingPoint {
                        milestone: Milestone::ExchangeDone,
                        unix_millis: 8000,
                        offset_micros: 7_000_000,
                    },
                ],
                ..Default::default()
            })),
            record(category.map_or(CaptureRecordKind::Completed, |category| {
                CaptureRecordKind::Failed {
                    category: category.into(),
                    message: "source terminal".into(),
                }
            })),
        ];
        for (index, record) in records.iter_mut().enumerate() {
            record.sequence = index as u64 + 1;
        }
        write_records(&path, records);
        let workspace = app(root.path());
        workspace
            .import_trace(request(&path), Arc::new(|_| {}))
            .await
            .unwrap();
        let row = workspace
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions
            .remove(0);
        let stream = workspace.session_detail(&row.id).unwrap().stream.unwrap();
        assert_eq!(stream.state.status, expected);
        assert_eq!(stream.state.at_millis, 8000);
        assert_eq!(stream.lifetime.ended_at, Some(8000));
        assert_eq!(stream.lifetime.duration_ms, Some(6000));
        assert_eq!(stream.last_activity, Some(4000));
        assert_eq!(stream.lifetime.boundary, "final");
        let saved = root.path().join(format!("sse-resaved-{index}.tmcap"));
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
        let data = read(&saved).unwrap();
        let snapshot = &data.sessions[0];
        assert_eq!(snapshot.stream.as_ref().unwrap().status, expected);
        assert_eq!(snapshot.stream_history.ended_at, Some(8000));
        assert_eq!(snapshot.stream_history.elapsed_millis, Some(6000));
    }
}

#[test]
fn native_sse_incomplete_capture_is_open_and_missing_terminal_time_is_not_invented() {
    use transmog_core::stream::{StreamProtocol, StreamState, StreamStatus};
    let root = tempfile::tempdir().unwrap();
    for (name, terminal) in [
        ("missing-end", CaptureRecordKind::Completed),
        (
            "open-at-capture",
            CaptureRecordKind::Failed {
                category: "incomplete".into(),
                message: "saved while open".into(),
            },
        ),
    ] {
        let path = root.path().join(format!("{name}.tmcap"));
        let mut records = vec![
            head("https://example.invalid/events".into()),
            record(CaptureRecordKind::StreamState(StreamState {
                protocol: StreamProtocol::Sse,
                status: StreamStatus::Open,
                at_millis: 2000,
                reason: None,
            })),
            record(terminal),
        ];
        for (index, record) in records.iter_mut().enumerate() {
            record.sequence = index as u64 + 1;
        }
        write_records(&path, records);
        let data = read(&path).unwrap();
        let snapshot = &data.sessions[0];
        assert_eq!(snapshot.stream_history.ended_at, None);
        assert_eq!(snapshot.stream_history.elapsed_millis, None);
        if name == "missing-end" {
            assert_eq!(
                snapshot.stream.as_ref().unwrap().status,
                StreamStatus::Closed
            );
            assert_eq!(snapshot.stream.as_ref().unwrap().at_millis, 0);
        } else {
            assert_eq!(snapshot.state(), "open-at-capture");
            assert_eq!(snapshot.stream.as_ref().unwrap().at_millis, 2000);
        }
    }
}

#[tokio::test]
async fn stream_counter_availability_survives_save_and_reimport() {
    use transmog_core::stream::{StreamMessage, StreamProtocol, StreamState, StreamStatus};
    let root = tempfile::tempdir().unwrap();
    for (index, (summary, message, expected)) in [
        (None, None, (None, None)),
        (Some(serde_json::json!({"observed": 1})), None, (None, None)),
        (
            Some(serde_json::json!({"clientBytes": 0, "serverBytes": null})),
            None,
            (Some(0), None),
        ),
        (
            Some(serde_json::json!({"serverBytes": 7})),
            None,
            (None, Some(7)),
        ),
        (
            None,
            Some(StreamMessage::new("client", "text", bytes::Bytes::new())),
            (Some(0), None),
        ),
        (
            None,
            Some(StreamMessage::new("server", "text", b"hi".to_vec().into())),
            (None, Some(2)),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let input = root.path().join(format!("counter-{index}.tmcap"));
        let mut records = vec![
            head("https://example.invalid/socket".into()),
            record(CaptureRecordKind::StreamState(StreamState {
                protocol: StreamProtocol::WebSocket,
                status: StreamStatus::Closed,
                at_millis: 8000,
                reason: None,
            })),
        ];
        if let Some(payload) = summary {
            records.push(record(CaptureRecordKind::Unknown {
                kind: "stream-summary".into(),
                payload,
            }));
        }
        if let Some(message) = message {
            records.push(record(CaptureRecordKind::StreamMessage(message)));
        }
        for (sequence, record) in records.iter_mut().enumerate() {
            record.sequence = sequence as u64 + 1;
        }
        write_records(&input, records);
        let case = root.path().join(format!("case-{index}"));
        std::fs::create_dir(&case).unwrap();
        let workspace = app(&case);
        workspace
            .import_trace(request(&input), Arc::new(|_| {}))
            .await
            .unwrap();
        let row = workspace
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions
            .remove(0);
        assert_eq!((row.stream_sent, row.stream_received), expected);
        let detail = workspace.session_detail(&row.id).unwrap().stream.unwrap();
        assert_eq!((detail.client_bytes, detail.server_bytes), expected);
        let saved = root.path().join(format!("saved-counter-{index}.tmcap"));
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
        let data = read(&saved).unwrap();
        let history = &data.sessions[0].stream_history;
        assert_eq!(
            (
                history.client_bytes_known.then_some(history.client_bytes),
                history.server_bytes_known.then_some(history.server_bytes)
            ),
            expected
        );
    }
}
