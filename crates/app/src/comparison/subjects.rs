use super::{
    AppError, Application, Body, BodyBuffer, ComparisonSide, ComparisonSubject, Evidence,
    HeaderBlock, Message, Operation, PreviewComparisonEvidence, error, now,
};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Arc,
};
use transmog_core::{intercept::ExchangeId, observe::ExchangeBoundary};
use transmog_session::SessionTerminal;

#[allow(clippy::too_many_lines)] // Explicit subject variants keep acquisition and lifetime rules visible.
pub(super) async fn acquire(
    app: &Application,
    subject: &ComparisonSubject,
    preview: Option<PreviewComparisonEvidence>,
    op: &Operation,
    response_only: bool,
) -> Result<Evidence, AppError> {
    op.check()?;
    let side = ComparisonSide {
        label: String::new(),
        source: String::new(),
        entry_id: None,
        acquired_at: now(),
        boundary: String::new(),
        notes: vec![],
    };
    let mut evidence = Evidence {
        side,
        request: None,
        response: None,
        outcome: None,
        timings: vec![],
        versions: vec![],
        omissions: vec![],
        stream: None,
        stream_indicated: false,
        exchange: false,
    };
    match subject {
        ComparisonSubject::Exchange {
            id,
            request_boundary,
            response_boundary,
        } => {
            evidence.exchange = true;
            let numeric = ExchangeId(crate::inspector::parse_session_id(id)?);
            let request_stage = crate::inspector::parse_boundary(request_boundary)?;
            let response_stage = crate::inspector::parse_boundary(response_boundary)?;
            if !matches!(
                request_stage,
                ExchangeBoundary::ClientRequest | ExchangeBoundary::UpstreamRequest
            ) || !matches!(
                response_stage,
                ExchangeBoundary::ClientResponse | ExchangeBoundary::UpstreamResponse
            ) {
                return Err(error("Select a request boundary and a response boundary"));
            }
            if let Some(store) = &app.body_store {
                store
                    .flush()
                    .map_err(|_| error("Body evidence is temporarily unavailable"))?;
            }
            let replay = app.composer.response(id);
            let Some(snapshot) = replay
                .as_ref()
                .map(|retained| retained.snapshot.clone())
                .or_else(|| app.service.catalog().get(numeric))
            else {
                evidence.side.label = format!("Request {id}");
                evidence
                    .side
                    .notes
                    .push("Source no longer retained; choose another subject".into());
                return Ok(evidence);
            };
            evidence.side.label = format!("Request #{}", snapshot.request_number);
            if let Some(matched) = crate::inspector::auto_response_match(&snapshot)
                && let Some(selected) = matched.snapshot
            {
                evidence.side.notes.push(format!("{} revision {} selected response {}: {} bytes, SHA-256 {}. Compared bytes come from the retained response boundary; the external file is never reopened for this result.", matched.rule_name, matched.rule_revision, matched.asset_reference, selected.body_bytes, selected.sha256));
            }
            evidence.side.entry_id = Some(id.clone());
            evidence.side.notes.push(format!(
                "Recorded capture start (UTC, source clock): {}",
                capture_time(snapshot.metadata.started_at)
            ));
            evidence.side.boundary = if response_only {
                response_boundary.clone()
            } else {
                format!("{request_boundary} / {response_boundary}")
            };
            evidence.side.source = "Live traffic".into();
            let trace = app.traces.entry(id);
            let prepared_request = crate::composer_response::PREPARED_REQUEST_NOTE;
            if let Some(replay) = &replay {
                evidence.side.label = "Composer replay".into();
                evidence.side.source = "Composer".into();
                evidence.side.notes.push(replay.sent_request().note.into());
            } else if crate::composer_response::is_prepared_request(&snapshot)
                && !trace.as_ref().is_some_and(|entry| {
                    entry
                        .diagnostics
                        .iter()
                        .any(|note| note == prepared_request)
                })
            {
                evidence.side.notes.push(prepared_request.into());
            }
            if let Some(entry) = &trace {
                evidence.side.source = app
                    .traces
                    .metadata(&entry.trace_id)
                    .map_or_else(|| entry.trace_id.clone(), |m| m.name);
                evidence.side.notes.push(format!(
                    "Original ID: {} · source {}",
                    entry.original_id, entry.trace_id
                ));
                evidence
                    .side
                    .notes
                    .extend(entry.diagnostics.iter().cloned());
                if !entry.target_known {
                    evidence
                        .side
                        .notes
                        .push("Request target unavailable in source".into());
                }
            }
            evidence.versions.push((id.clone(), snapshot.last_sequence));
            let family = trace.as_ref().map(|entry| {
                if entry.timings.keys().any(|key| key.starts_with("HAR ")) {
                    "har"
                } else if entry.timings.keys().any(|key| key.starts_with("NetLog ")) {
                    "netlog"
                } else {
                    app.traces
                        .metadata(&entry.trace_id)
                        .map_or("native", |m| m.format)
                }
            });
            for (request, boundary) in [(true, request_stage), (false, response_stage)] {
                if request && response_only {
                    continue;
                }
                let message = if request {
                    snapshot
                        .request_heads
                        .iter()
                        .find(|h| h.boundary == boundary)
                        .map(|h| Message {
                            boundary: request_boundary.clone(),
                            first: {
                                let target_marker = if h.head.target.path == "*" {
                                    "* · "
                                } else {
                                    ""
                                };
                                format!(
                                    "{} {target_marker}{}",
                                    h.head.method,
                                    crate::request_actions::url(&h.head)
                                )
                            },
                            protocol: Some(format!("{:?}", h.head.source_version)),
                            headers: h.head.headers.clone(),
                            body: Body::missing("Body observation unavailable"),
                            available: true,
                            trailers: None,
                        })
                } else {
                    snapshot
                        .response_heads
                        .iter()
                        .find(|h| h.boundary == boundary)
                        .map(|h| Message {
                            boundary: response_boundary.clone(),
                            first: h.head.status.to_string(),
                            protocol: Some(format!("{:?}", h.head.source_version)),
                            headers: h.head.headers.clone(),
                            body: Body::missing("Body observation unavailable"),
                            available: true,
                            trailers: None,
                        })
                };
                if let Some(mut message) = message {
                    message.protocol = snapshot
                        .performance
                        .protocols
                        .iter()
                        .find(|p| p.boundary == message.boundary)
                        .map(|p| p.version.clone());
                    if request && trace.as_ref().is_some_and(|entry| !entry.target_known) {
                        message.first = "Request target unavailable in source".into();
                        message.available = false;
                    }
                    message.trailers = snapshot
                        .bodies
                        .iter()
                        .find(|body| body.boundary == boundary)
                        .map(|body| body.trailers.clone().unwrap_or_default());
                    message.body = body(
                        replay
                            .as_ref()
                            .map(|retained| &retained.store)
                            .or(app.body_store.as_ref()),
                        numeric,
                        boundary,
                        op,
                    )?;
                    if let Some(meta) = replay
                        .as_ref()
                        .map(|retained| &retained.store)
                        .or(app.body_store.as_ref())
                        .and_then(|store| {
                            store.metadata(numeric).into_iter().find(|meta| {
                                crate::inspector::parse_boundary(meta.boundary).ok()
                                    == Some(boundary)
                            })
                        })
                    {
                        let source_decoded = !request && matches!(family, Some("har" | "netlog"));
                        let adjusted = family.is_some()
                            && (header_codings(&message.headers) != meta.content_codings
                                || meta
                                    .wire_body_bytes
                                    .is_some_and(|wire| wire != meta.retained_bytes));
                        if source_decoded || adjusted || (request && family == Some("har")) {
                            message.body.representation = if source_decoded {
                                "decoded bytes"
                            } else {
                                "retained source representation"
                            }
                            .into();
                            evidence.omissions.push(format!("{}: original encoded entity bytes are unavailable or source-adjusted; retained/decoded bytes are compared in their labeled representation",message.boundary));
                        }
                    }
                    if !request && message.first == "304" {
                        message.body = Body::missing(
                            "HTTP 304 has no representation body; the original browser cache was not captured",
                        );
                    }
                    if request {
                        evidence.request = Some(message);
                    } else {
                        evidence.response = Some(message);
                    }
                }
            }
            evidence.outcome = snapshot.terminal.as_ref().map(|t| match t {
                SessionTerminal::Completed(_) => "Completed (local observation)".into(),
                SessionTerminal::BrowserResponse { cached } => {
                    if *cached {
                        "Served from browser cache. HTTP status wasn’t recorded.".to_owned()
                    } else {
                        "Request ended. Response details unavailable.".to_owned()
                    }
                }
                SessionTerminal::BrowserLocalRedirect => {
                    "The browser followed a local redirect.".into()
                }
                SessionTerminal::Failed(f) => format!(
                    "Transport failure {:?} at {:?}; request committed={}, response committed={}",
                    f.kind, f.stage, f.request_committed, f.response_committed
                ),
            });
            if snapshot.sequence_loss > 0 {
                evidence.omissions.push(format!(
                    "{} observer events missing",
                    snapshot.sequence_loss
                ));
            }
            evidence.stream = crate::StreamSummary::from_snapshot(&snapshot);
            evidence.stream_indicated = snapshot
                .request_heads
                .iter()
                .any(|head| head.head.method == "CONNECT")
                || snapshot.stream.is_some()
                || snapshot.websocket.is_some()
                || !snapshot.stream_history.items.is_empty()
                || snapshot.response_heads.iter().any(|head| {
                    head.head.status == 101
                        || head.head.headers.iter().any(|field| {
                            field.name().eq_ignore_ascii_case(b"content-type")
                                && String::from_utf8_lossy(field.value())
                                    .to_ascii_lowercase()
                                    .starts_with("text/event-stream")
                        })
                });
            if family.is_none_or(|format| format == "native") {
                // Compare intervals with the same named, locally measured endpoints only.
                use transmog_core::performance::Milestone;
                for (label, start, end) in [
                    (
                        "Request to response headers",
                        Milestone::RequestHeaders,
                        Milestone::ResponseHeaders,
                    ),
                    (
                        "Client response queue duration",
                        Milestone::ClientResponseBegin,
                        Milestone::ClientResponseQueued,
                    ),
                    (
                        "Exchange duration",
                        Milestone::RequestHeaders,
                        Milestone::ExchangeDone,
                    ),
                ] {
                    let a = snapshot
                        .performance
                        .points
                        .iter()
                        .find(|p| p.milestone == start);
                    let b = snapshot
                        .performance
                        .points
                        .iter()
                        .find(|p| p.milestone == end);
                    if let (Some(a), Some(b)) = (a, b)
                        && let Ok(duration) =
                            u64::try_from(b.offset_micros.saturating_sub(a.offset_micros))
                    {
                        evidence.timings.push((label.into(), duration));
                    }
                }
            } else {
                evidence.side.notes.push("Imported timing definitions remain in source details; native timing deltas are unavailable.".into());
            }
        }
        ComparisonSubject::Asset { reference } => {
            let (asset, file) = match app.response_assets.comparison_source(reference) {
                Ok(source) => source,
                Err(e) => {
                    evidence.side.label = format!("Response {reference}");
                    evidence.side.source = "Saved response configuration".into();
                    evidence.side.boundary = "configured response".into();
                    evidence.side.notes.push(e.message);
                    return Ok(evidence);
                }
            };
            let linked = asset.linked_body.is_some();
            let mut body = match file {
                Some(file) => freeze_reader(file, op).unwrap_or_else(|e| Body::missing(e.message)),
                None => Body::missing(
                    "Saved response bytes are unavailable; configuration metadata is retained",
                ),
            };
            if !linked {
                body.representation = "encoded entity bytes".into();
                body.codings = header_codings(&asset.headers);
                if body.complete
                    && (body.digest.as_deref() != Some(asset.sha256.as_str())
                        || body.length != Some(asset.body_bytes))
                {
                    body = Body::missing(
                        "Stored asset bytes no longer match their immutable length/hash",
                    );
                }
            }
            body.charset = charset(&asset.headers);
            evidence.side.label = format!("Response {reference}");
            evidence.side.source = "Saved response configuration".into();
            evidence.side.boundary = if linked {
                "configured response / decoded linked-file input"
            } else {
                "configured response / encoded entity bytes"
            }
            .into();
            evidence.side.notes.push("Configured asset metadata and derived framing/compression are distinct from an observed downstream response.".into());
            if linked {
                evidence.side.notes.push("Current linked-file input acquired now, not a historical run; configured recompression is not materialized by comparison.".into());
            }
            evidence.response = Some(Message {
                boundary: "configured response".into(),
                first: asset.status.to_string(),
                protocol: None,
                headers: asset.headers,
                available: true,
                trailers: None,
                body,
            });
        }
        ComparisonSubject::Draft {
            label,
            status,
            headers,
            decoded_body,
            base,
            body_path,
        } => {
            if let Some(base) = base {
                if !matches!(
                    base.as_ref(),
                    ComparisonSubject::Exchange { .. } | ComparisonSubject::Asset { .. }
                ) {
                    return Err(error("A draft base must be an exchange or asset revision"));
                }
                let previous = Box::pin(acquire(app, base, None, op, true)).await?;
                evidence.response = previous.response;
                evidence.versions = previous.versions;
            }
            evidence.side.label = label.clone();
            evidence.side.source = "Unsaved editor snapshot".into();
            evidence.side.boundary = "proposed response".into();
            evidence.side.notes.push("Draft only; no save, rule activation or preview. Derived framing/compression repairs are not authored edits.".into());
            let mut body = evidence
                .response
                .take()
                .map_or_else(|| Body::missing("Draft body unavailable"), |m| m.body);
            if let Some(file_path) = body_path {
                body = freeze_file(file_path, op).unwrap_or_else(|e| Body::missing(e.message));
                body.representation = "decoded bytes".into();
            } else if let Some(bytes) = decoded_body {
                let (data, digest) = freeze(bytes.as_slice(), op)?;
                body = Body {
                    data: Some(data),
                    length: Some(bytes.len() as u64),
                    digest: Some(digest),
                    complete: true,
                    representation: "decoded bytes".into(),
                    codings: vec![],
                    charset: charset(headers),
                    reason: String::new(),
                };
            }
            body.charset = charset(headers);
            let valid_status = (100..=599).contains(&status.parse::<u16>().unwrap_or(0));
            if !valid_status {
                evidence.side.notes.push("Invalid draft status; displayed as proposed input, not a valid generated response.".into());
            }
            evidence.response = Some(Message {
                boundary: "proposed response".into(),
                first: status.clone(),
                protocol: None,
                headers: headers.clone(),
                body,
                available: valid_status,
                trailers: None,
            });
        }
        ComparisonSubject::Preview { run, observation } => {
            if run.len() > 128 {
                return Err(error("Invalid preview reference"));
            }
            evidence.side.label = format!("Preview {run} · request {observation}");
            evidence.side.source = "Retained preview".into();
            evidence.side.boundary = "supplied browser response".into();
            evidence.omissions.push("Interception evidence only; browser completion, CORS/CSP acceptance and stream contents are not established. Reports retain only the last 256 observations.".into());
            if let Some(preview) = preview {
                evidence.side.label = preview.label.clone();
                evidence.side.source = preview.label;
                evidence.side.entry_id = preview.source_id;
                evidence.side.notes.extend(preview.notes.iter().cloned());
                let headers = parse_preview_headers(&preview.resource.headers)?;
                let (data, digest) = freeze(preview.resource.body.as_ref(), op)?;
                let mut body = Body {
                    length: Some(data.len() as u64),
                    data: Some(data),
                    digest: Some(digest),
                    complete: true,
                    representation: "decoded bytes".into(),
                    codings: vec![],
                    charset: charset(&headers),
                    reason: String::new(),
                };
                if body.complete && body.digest.as_deref() != Some(preview.resource.sha256.as_str())
                {
                    body = Body::missing(
                        "Frozen preview bytes no longer match their supplied-response identity",
                    );
                }
                evidence.response = Some(Message {
                    boundary: "supplied browser response".into(),
                    first: preview.resource.status.to_string(),
                    protocol: None,
                    headers,
                    body,
                    available: true,
                    trailers: None,
                });
            } else {
                evidence.side.notes.push("Observation response unavailable, expired, or a network failure; no HTTP response substituted.".into());
            }
        }
    }
    op.check()?;
    Ok(evidence)
}

fn body(
    store: Option<&crate::BodyStore>,
    id: ExchangeId,
    boundary: ExchangeBoundary,
    op: &Operation,
) -> Result<Body, AppError> {
    let Some(store) = store else {
        return Ok(Body::missing("Body retention is not configured"));
    };
    let Some(meta) = store
        .metadata(id)
        .into_iter()
        .find(|m| crate::inspector::parse_boundary(m.boundary).ok() == Some(boundary))
    else {
        return Ok(Body::missing("Body observation unavailable"));
    };
    let mut body = Body {
        data: None,
        length: Some(meta.retained_bytes),
        digest: None,
        complete: meta.availability == crate::BodyAvailability::Complete,
        representation: "encoded entity bytes".into(),
        codings: meta.content_codings,
        charset: meta.charset,
        reason: format!(
            "{:?}: {} of {} observed bytes retained. {}",
            meta.availability,
            meta.retained_bytes,
            meta.observed_bytes,
            meta.reason.unwrap_or_default()
        ),
    };
    if !body.complete {
        if meta.retained_bytes > 0
            && let Ok(lease) = store.open_context(id, boundary, false)
        {
            let (data, _) = freeze(lease.take(meta.retained_bytes), op)?;
            let length = data.len() as u64;
            body.length = Some(length);
            body.data = Some(data);
            write!(
                &mut body.reason,
                " Frozen retained prefix only: {length} bytes; no whole-body equality inferred."
            )
            .expect("String write");
        }
        return Ok(body);
    }
    let Ok(lease) = store.open_complete(id, boundary) else {
        body.complete = false;
        body.reason = "Complete bytes expired or unreadable at acquisition".into();
        return Ok(body);
    };
    let (data, digest) = freeze(lease, op)?;
    let length = data.len() as u64;
    if meta.length_known && length != meta.retained_bytes {
        return Err(error("Body source length changed during acquisition"));
    }
    body.length = Some(length);
    body.digest = Some(digest);
    body.data = Some(data);
    body.reason.clear();
    Ok(body)
}

fn freeze_file(source: &Path, op: &Operation) -> Result<Body, AppError> {
    let file = File::open(source).map_err(|_| error("Response file unavailable"))?;
    freeze_reader(file, op)
}
fn freeze_reader(mut file: File, op: &Operation) -> Result<Body, AppError> {
    let before = file
        .metadata()
        .map_err(|_| error("Response file metadata unavailable"))?;
    if !before.is_file() {
        return Err(error("Response file must be a regular file"));
    }
    let limit = before.len();
    let (data, digest) = freeze((&mut file).take(limit), op)?;
    let length = data.len() as u64;
    file.seek(SeekFrom::Start(0))
        .map_err(|_| error("Response file could not be verified"))?;
    let mut verified = Sha256::new();
    let mut buffer = vec![0; 65536];
    let mut count = 0;
    loop {
        op.check()?;
        let size = (&mut file)
            .take(limit - count)
            .read(&mut buffer)
            .map_err(|_| error("Response file verification failed"))?;
        if size == 0 {
            break;
        }
        count += size as u64;
        verified.update(&buffer[..size]);
    }
    let after = file
        .metadata()
        .map_err(|_| error("Response metadata unavailable"))?;
    if count != length
        || length != limit
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
        || hex::encode(verified.finalize()) != digest
    {
        return Err(error("Response file changed during acquisition; retry"));
    }
    Ok(Body {
        data: Some(data),
        length: Some(length),
        digest: Some(digest),
        complete: true,
        representation: "decoded bytes".into(),
        codings: vec![],
        charset: None,
        reason: String::new(),
    })
}
fn freeze(mut reader: impl Read, op: &Operation) -> Result<(Arc<BodyBuffer>, String), AppError> {
    let mut target = BodyBuffer::default();
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 65536];
    loop {
        op.check()?;
        let size = reader
            .read(&mut buffer)
            .map_err(|_| error("Source bytes unreadable"))?;
        if size == 0 {
            break;
        }
        target
            .write_all(&buffer[..size])
            .map_err(|_| error("Not enough memory for comparison snapshot"))?;
        hasher.update(&buffer[..size]);
    }
    Ok((Arc::new(target), hex::encode(hasher.finalize())))
}
fn charset(headers: &HeaderBlock) -> Option<String> {
    headers
        .iter()
        .find(|h| h.name().eq_ignore_ascii_case(b"content-type"))
        .and_then(|h| std::str::from_utf8(h.value()).ok())
        .and_then(|s| {
            s.split(';').skip(1).find_map(|p| {
                p.trim()
                    .split_once('=')
                    .filter(|(k, _)| k.eq_ignore_ascii_case("charset"))
                    .map(|(_, v)| v.trim_matches('"').to_string())
            })
        })
}
fn parse_preview_headers(text: &str) -> Result<HeaderBlock, AppError> {
    let mut fields = vec![];
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| error("Invalid frozen preview headers"))?;
        fields.push(
            transmog_core::HeaderField::try_new(name, value.trim_start())
                .map_err(|_| error("Invalid frozen preview field"))?,
        );
    }
    Ok(HeaderBlock::from_fields(fields))
}

fn header_codings(headers: &HeaderBlock) -> Vec<String> {
    headers
        .iter()
        .filter(|field| field.name().eq_ignore_ascii_case(b"content-encoding"))
        .flat_map(|field| {
            String::from_utf8_lossy(field.value())
                .split(',')
                .map(|coding| coding.trim().to_ascii_lowercase())
                .filter(|coding| coding != "identity")
                .collect::<Vec<_>>()
        })
        .collect()
}

fn capture_time(value: std::time::SystemTime) -> String {
    value
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .filter(|d| !d.is_zero())
        .and_then(|d| i128::try_from(d.as_nanos()).ok())
        .and_then(|n| time::OffsetDateTime::from_unix_timestamp_nanos(n).ok())
        .and_then(|d| {
            d.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| "Unavailable".into())
}

#[cfg(test)]
mod replay_tests {
    use super::*;

    #[test]
    fn acquired_replay_body_remains_available_after_registry_eviction() {
        let app = Application::new(crate::AppConfig::default()).unwrap();
        let response = || {
            let request = transmog_core::RequestHead {
                method: "GET".into(),
                target: transmog_core::Target {
                    scheme: "https".into(),
                    authority: "example.test".into(),
                    host: "example.test".into(),
                    port: 443,
                    path: "/".into(),
                    query: None,
                },
                headers: HeaderBlock::new(),
                source_version: transmog_core::HttpLegVersion::Http1,
            };
            crate::composer_response::ComposerResponse::retain(
                crate::composer_response::ComposerResponse::prepare(&app.service).unwrap(),
                request,
                &transmog_session::ReplayResponse {
                    source_version: transmog_core::HttpLegVersion::Http1,
                    status: 200,
                    headers: HeaderBlock::new(),
                    body: bytes::Bytes::from_static(b"immutable body"),
                },
                std::time::SystemTime::now(),
                false,
                None,
                transmog_core::performance::PerformanceRecorder::new(
                    std::time::SystemTime::now(),
                    std::time::Instant::now(),
                )
                .snapshot(),
                std::sync::Arc::new(crate::composer_response::ResponseBytes(bytes::Bytes::new())),
                None,
            )
            .unwrap()
            .0
        };
        let held = response();
        let id = held.snapshot.exchange_id;
        for item in [held.clone(), response()] {
            app.composer.record(
                crate::composer::ReplayScope::Desktop,
                item,
                "GET".into(),
                "http://test/".into(),
                200,
                None,
                0,
                0,
            );
        }
        assert!(app.composer.sample_history(u64::MAX, 1));
        assert!(app.composer.response(&format!("{:032x}", id.0)).is_none());
        let operation = app.comparisons.begin("pinned-replay-body").unwrap();
        let acquired = body(
            Some(&held.store),
            id,
            ExchangeBoundary::ClientResponse,
            &operation,
        )
        .unwrap();
        assert!(acquired.complete);
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut acquired.data.unwrap().reader(0), &mut bytes).unwrap();
        assert_eq!(bytes, b"immutable body");
    }
}
