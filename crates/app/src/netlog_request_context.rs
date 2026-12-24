use super::{NetlogEvent, Reader, Request, Requests, SharedAttribution};
use crate::traces::json::netlog_store::OrderFilter;
use crate::{AppError, ErrorCategory};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Clone, Copy)]
enum Section {
    Timing,
    Connection,
    Certificate,
}

impl Section {
    fn matches(self, event: &NetlogEvent) -> bool {
        let kind = event.event_type.as_str();
        match self {
            Self::Timing => matches!(
                kind,
                "URL_REQUEST_START_JOB"
                    | "REQUEST_ALIVE"
                    | "HTTP_TRANSACTION_SEND_REQUEST"
                    | "HTTP_TRANSACTION_READ_HEADERS"
                    | "HTTP_TRANSACTION_READ_RESPONSE_HEADERS"
                    | "HTTP_STREAM_REQUEST"
                    | "QUIC_SESSION_CRYPTO_HANDSHAKE_COMPLETE"
                    | "HOST_RESOLVER_MANAGER_REQUEST"
                    | "HOST_RESOLVER_IMPL_REQUEST"
                    | "HOST_RESOLVER_SERVICE_ENDPOINT_REQUEST"
                    | "DNS_TRANSACTION"
                    | "TCP_CONNECT"
                    | "SSL_CONNECT"
            ),
            Self::Connection => {
                matches!(
                    kind,
                    "TCP_CONNECT"
                        | "TCP_CONNECT_ATTEMPT"
                        | "SSL_CONNECT"
                        | "SSL_HANDSHAKE_ERROR"
                        | "QUIC_SESSION"
                        | "QUIC_SESSION_CONNECT"
                        | "QUIC_SESSION_VERSION_NEGOTIATED"
                        | "HTTP_TRANSACTION_RESTART_AFTER_ERROR"
                        | "HTTP_TRANSACTION_RESTART_MISDIRECTED_REQUEST"
                        | "CONNECT_JOB_CONNECT"
                        | "SOCKET_POOL_REUSED_AN_EXISTING_SOCKET"
                        | "HTTP2_SESSION_POOL_FOUND_EXISTING_SESSION"
                        | "HTTP2_SESSION_POOL_FOUND_EXISTING_SESSION_FROM_IP_POOL"
                        | "QUIC_SESSION_POOL_USE_EXISTING_SESSION"
                        | "SOCKET_POOL_BOUND_TO_SOCKET"
                        | "HTTP_STREAM_REQUEST_BOUND_TO_JOB"
                        | "HTTP_STREAM_JOB_BOUND_TO_REQUEST"
                ) || kind.starts_with("PROXY_")
                    || kind.starts_with("QUIC_CONNECTION_MIGRATION_")
                    || kind.contains("FALLBACK")
                    || kind.contains("RETRY")
                    || (event.category == "socket"
                        && kind != "QUIC_SESSION_PACKET_RECEIVED"
                        && (event.failed
                            || event.fields.iter().any(|field| {
                                field.label.to_ascii_lowercase().contains("address")
                                    || field.value.to_ascii_lowercase().contains("address")
                            })))
            }
            Self::Certificate => matches!(
                kind,
                "SSL_CERTIFICATES_RECEIVED"
                    | "CERT_VERIFY_PROC"
                    | "CERT_VERIFIER_JOB"
                    | "CERT_VERIFIER_REQUEST"
                    | "QUIC_SESSION_CERTIFICATE_VERIFIED"
                    | "QUIC_SESSION_CERTIFICATE_VERIFY_FAILED"
                    | "SSL_CLIENT_CERT_PROVIDED"
            ),
        }
    }
}

pub(crate) fn has_context_event(event: &NetlogEvent) -> bool {
    event.shared_attribution == SharedAttribution::Source
        && (Section::Timing.matches(event)
            || Section::Connection.matches(event)
            || Section::Certificate.matches(event))
}

/// One explanation tied to original records in this capture.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogFinding {
    /// Short explanation of the browser event or outcome.
    pub title: String,
    /// Recorded values and their scope.
    pub detail: String,
    /// Original record indices supporting the finding.
    pub records: Vec<usize>,
}

/// The browser evidence associated with one retained request hop.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogRequestContext {
    /// Request step start on the original clock, when recorded.
    pub start_ms: Option<f64>,
    /// Final response, recorded request failure or cancellation.
    pub outcome: Option<NetlogFinding>,
    /// Lookup, setup and response milestones.
    pub timings: Vec<NetlogFinding>,
    /// Attempts, proxy choice, endpoints, fallback and reuse.
    pub connections: Vec<NetlogFinding>,
    /// Observations associated with certificate handling.
    pub certificates: Vec<NetlogFinding>,
    /// One-based redirect step within the recorded source.
    pub hop: usize,
    /// Cookie, redirect, Early Hints, and outcome observations for this step.
    pub observations: serde_json::Value,
}

fn label(event: &NetlogEvent) -> &str {
    match event.event_type.as_str() {
        "TCP_CONNECT_ATTEMPT" if event.failed => "TCP connection attempt failed",
        "TCP_CONNECT_ATTEMPT" => "TCP connection attempt",
        "TCP_CONNECT" if event.failed => "TCP connection failed",
        "TCP_CONNECT" => "TCP connection",
        "SSL_CONNECT" if event.failed => "TLS handshake failed",
        "SSL_HANDSHAKE_ERROR" => "TLS handshake failed",
        "SSL_CONNECT" => "TLS handshake",
        "SSL_READ_ERROR" => "TLS response read failed",
        "SSL_CERTIFICATES_RECEIVED" => "Peer certificate chain received",
        "QUIC_SESSION_CERTIFICATE_VERIFIED" => "QUIC certificate verified",
        "QUIC_SESSION_CERTIFICATE_VERIFY_FAILED" => "QUIC certificate verification failed",
        "QUIC_SESSION_VERSION_NEGOTIATED" => "QUIC version negotiated",
        "HTTP_TRANSACTION_RESTART_AFTER_ERROR" => "Request retried after an error",
        "HTTP_TRANSACTION_RESTART_MISDIRECTED_REQUEST" => "Request retried after HTTP 421",
        "CERT_VERIFY_PROC" | "CERT_VERIFIER_JOB" | "CERT_VERIFIER_REQUEST" if event.failed => {
            "Certificate verification failed"
        }
        "CERT_VERIFY_PROC" | "CERT_VERIFIER_JOB" | "CERT_VERIFIER_REQUEST" => {
            "Certificate verification"
        }
        "SOCKET_POOL_REUSED_AN_EXISTING_SOCKET"
        | "HTTP2_SESSION_POOL_FOUND_EXISTING_SESSION"
        | "QUIC_SESSION_POOL_USE_EXISTING_SESSION" => "Connection reused",
        "HTTP2_SESSION_POOL_FOUND_EXISTING_SESSION_FROM_IP_POOL" => {
            "HTTP/2 connection reused through IP pooling"
        }
        "URL_REQUEST_START_JOB" if event.phase == "PHASE_BEGIN" => "Request started",
        "URL_REQUEST_START_JOB" if event.phase == "PHASE_END" => "Request startup finished",
        "URL_REQUEST_START_JOB" => "Request startup",
        "REQUEST_ALIVE" => "Request lifetime",
        "HTTP_TRANSACTION_SEND_REQUEST" => "Sending the request",
        "HTTP_TRANSACTION_READ_HEADERS" if event.failed => "Response header read failed",
        "HTTP_TRANSACTION_READ_HEADERS" if event.phase == "PHASE_END" => {
            "Response header read finished"
        }
        "HTTP_TRANSACTION_READ_HEADERS" => "Waiting for response headers",
        "HTTP_TRANSACTION_READ_RESPONSE_HEADERS" => "Response headers",
        "HTTP_STREAM_REQUEST" => "Waiting for an HTTP stream",
        "HOST_RESOLVER_MANAGER_REQUEST"
        | "HOST_RESOLVER_IMPL_REQUEST"
        | "HOST_RESOLVER_SERVICE_ENDPOINT_REQUEST"
        | "DNS_TRANSACTION" => "Name lookup",
        "PROXY_RESOLUTION_SERVICE_RESOLVED_PROXY_LIST" => "Resolved proxy list",
        kind => kind,
    }
}

fn detail(event: &NetlogEvent, request_start: Option<f64>, shared: bool) -> String {
    let scope = if event.event_type == "REQUEST_ALIVE" {
        "Original browser request"
    } else if event.event_type.contains("ATTEMPT") && shared {
        "Connection attempt on a shared network source"
    } else if event.event_type.contains("ATTEMPT") {
        "Connection attempt"
    } else if shared {
        "Shared network source"
    } else {
        ""
    };
    let mut parts = Vec::new();
    if !scope.is_empty() {
        parts.push(format!(
            "{scope} · {} {}",
            event.source_type,
            event
                .source_original_id
                .clone()
                .or_else(|| event.source_id.map(|id| id.to_string()))
                .unwrap_or_default()
        ));
    }
    match (request_start, event.timestamp_ms) {
        (Some(start), Some(time)) if shared && time < start => {
            parts.push(format!("{:.1} ms before request start", start - time));
        }
        (Some(start), Some(time)) => {
            parts.push(format!("{:+.1} ms from request start", time - start));
        }
        _ => parts.push("Time unavailable".to_owned()),
    }
    parts.extend(
        event
            .fields
            .iter()
            .map(|field| format!("{} {}", field.label, field.value)),
    );
    parts.join(" · ")
}

fn failure_name(event: &NetlogEvent) -> &str {
    if event.fields.iter().any(|field| {
        (field.label == "Network error"
            && (field.value == "-118" || field.value.contains("ERR_CONNECTION_TIMED_OUT")))
            || (field.label == "OS error" && field.value == "10060")
    }) {
        "A related connection attempt timed out."
    } else {
        "A related connection attempt failed."
    }
}

fn attempt_start(
    reader: &mut Reader<'_>,
    end: &NetlogEvent,
) -> Result<Option<NetlogEvent>, AppError> {
    let Some(source) = end.source_id else {
        return Ok(None);
    };
    if end.event_type != "TCP_CONNECT_ATTEMPT" || end.phase != "PHASE_END" {
        return Ok(None);
    }
    let mut rows = reader.ordered(source, false, None, OrderFilter::Context)?;
    let mut depth = 0_usize;
    let mut single = None;
    while let Some(row) = rows.next()? {
        if row.synthetic() {
            continue;
        }
        let record = row.record();
        if record == end.index {
            break;
        }
        let meta = reader.meta(record)?;
        let event = reader.projection(record, meta)?;
        if event.event_type != "TCP_CONNECT_ATTEMPT" {
            continue;
        }
        match event.phase.as_str() {
            "PHASE_BEGIN" => {
                single = (depth == 0).then_some(event);
                depth += 1;
            }
            "PHASE_END" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    single = None;
                }
            }
            _ => {}
        }
    }
    Ok(single.filter(|begin| {
        begin
            .timestamp_ms
            .zip(end.timestamp_ms)
            .is_none_or(|(start, stop)| start <= stop)
    }))
}

fn append_attempt_start(finding: &mut NetlogFinding, start: Option<NetlogEvent>) {
    if let Some(start) = start {
        finding.records.insert(0, start.index);
        if let Some(address) = start.fields.iter().find(|field| field.label == "Address") {
            finding.detail = format!("Address {} · {}", address.value, finding.detail);
        }
    }
}

fn annotate_duration(
    finding: &mut NetlogFinding,
    event: &NetlogEvent,
    begin: f64,
    end: f64,
    start: Option<f64>,
    shared: bool,
) {
    let length = end - begin;
    let timing = if event.event_type == "URL_REQUEST_START_JOB" && event.phase == "PHASE_END" {
        "Request startup".clone_into(&mut finding.title);
        format!("Duration {length:.1} ms")
    } else if shared {
        let wait = start.filter(|start| begin < *start && end >= *start);
        if let Some(start) = wait {
            format!(
                "Setup {length:.1} ms · {:.1} ms after request start",
                end - start
            )
        } else {
            format!("Shared setup {length:.1} ms")
        }
    } else {
        format!("Duration {length:.1} ms")
    };
    finding.detail = format!("{timing} · {}", finding.detail);
}

#[derive(Default)]
struct OpenTiming {
    count: usize,
    begin: Option<(usize, Option<f64>, usize)>,
}

fn span_end(
    reader: &mut Reader<'_>,
    request: &Request,
    event: &NetlogEvent,
    shared: bool,
) -> Result<Option<f64>, AppError> {
    if event.phase != "PHASE_COMPLETE" {
        return Ok(None);
    }
    Ok(reader.end_time(event.index)?.filter(|end| {
        event.timestamp_ms.is_some_and(|begin| *end >= begin)
            && request.includes_span_end(*end, event.index, shared)
    }))
}

fn findings(
    reader: &mut Reader<'_>,
    request: &Request,
    section: Section,
) -> Result<Vec<NetlogFinding>, AppError> {
    let start = request.start_time;
    let pair = matches!(section, Section::Timing);
    let mut result = Vec::new();
    for (source, shared) in std::iter::once((request.source, false))
        .chain(request.linked.iter().map(|&source| (source, true)))
    {
        let mut cursor = reader.ordered(
            source,
            request.ordered_by_time,
            if shared { None } else { request.evidence_start },
            OrderFilter::Context,
        )?;
        let mut begins = HashMap::<String, OpenTiming>::new();
        while let Some(row) = cursor.next()? {
            let record = row.record();
            if !shared
                && request
                    .end
                    .is_some_and(|end| row.position(request.ordered_by_time) >= end)
            {
                break;
            }
            if row.synthetic() {
                continue;
            }
            let meta = reader.meta(record)?;
            if shared && !request.shared(meta, record) {
                continue;
            }
            let mut event = reader.projection(record, meta)?;
            if !section.matches(&event) {
                continue;
            }
            let completion = span_end(reader, request, &event, shared)?;
            if event.phase == "PHASE_COMPLETE" && completion.is_none() {
                // The original span overlaps the request. Its completion
                // result belongs outside this request's setup or hop.
                if !pair {
                    continue;
                }
                event.failed = false;
                event.fields.clear();
            }
            let mut finding = NetlogFinding {
                title: label(&event).to_owned(),
                detail: detail(&event, start, shared),
                records: vec![event.index],
            };
            if pair && event.phase == "PHASE_BEGIN" {
                let timing = begins.entry(event.event_type.clone()).or_default();
                timing.count += 1;
                timing.begin =
                    (timing.count == 1).then_some((event.index, event.timestamp_ms, result.len()));
            }
            if pair
                && event.phase == "PHASE_END"
                && let Some(timing) = begins.get_mut(&event.event_type)
                && {
                    timing.count = timing.count.saturating_sub(1);
                    timing.count == 0
                }
                && let Some((index, time, position)) = timing.begin.take()
                && let Some((begin, end)) = time.zip(event.timestamp_ms)
                && end >= begin
            {
                finding.records.insert(0, index);
                annotate_duration(&mut finding, &event, begin, end, start, shared);
                if let Some(previous) = result.get_mut(position) {
                    *previous = finding;
                }
                continue;
            }
            if matches!(section, Section::Connection) {
                append_attempt_start(&mut finding, attempt_start(reader, &event)?);
            }
            if pair && let Some((begin, end)) = event.timestamp_ms.zip(completion) {
                annotate_duration(&mut finding, &event, begin, end, start, shared);
            }
            result.push(finding);
        }
    }
    Ok(result)
}

fn preceding_failure(
    reader: &mut Reader<'_>,
    request: &Request,
    start: f64,
    end: f64,
    terminal: usize,
) -> Result<Option<NetlogEvent>, AppError> {
    let mut first = None;
    for source in &request.linked {
        let mut rows = reader.ordered(*source, false, None, OrderFilter::Failure)?;
        while let Some(row) = rows.next()? {
            if row.synthetic() {
                continue;
            }
            let record = row.record();
            let meta = reader.meta(record)?;
            let Some(time) = meta.time() else { continue };
            if !meta.failed()
                || !request.shared(meta, record)
                || (time, record) >= (end, terminal)
                || first.is_some_and(|first| (time, record) >= first)
            {
                continue;
            }
            let event = reader.projection(record, meta)?;
            if event.event_type != "TCP_CONNECT_ATTEMPT" {
                continue;
            }
            let time = if event.phase == "PHASE_COMPLETE" {
                let Some(completion) = span_end(reader, request, &event, true)? else {
                    continue;
                };
                completion
            } else {
                time
            };
            if (start, request.start.1) <= (time, record)
                && (time, record) < (end, terminal)
                && first.is_none_or(|first| (time, record) < first)
            {
                first = Some((time, record));
            }
        }
    }
    first
        .map(|(_, record)| {
            let meta = reader.meta(record)?;
            reader.projection(record, meta)
        })
        .transpose()
}

fn connection_findings(
    reader: &mut Reader<'_>,
    requests: &Requests,
    request: &Request,
) -> Result<Vec<NetlogFinding>, AppError> {
    let mut connections = findings(reader, request, Section::Connection)?;
    if let Some(record) = request.response_read_error
        && requests
            .read_error_owner(record)
            .is_some_and(|owner| owner.original == request.original)
    {
        let meta = reader.meta(record)?;
        let mut event = reader.projection(record, meta)?;
        if event.phase == "PHASE_COMPLETE" {
            event.timestamp_ms = reader.end_time(record)?;
        }
        connections.insert(
            0,
            NetlogFinding {
                title: label(&event).to_owned(),
                detail: detail(&event, request.start_time, false),
                records: vec![record],
            },
        );
    }
    Ok(connections)
}

pub(super) fn read(
    reader: &mut Reader<'_>,
    requests: &Requests,
    original: &str,
    exchange: &str,
) -> Result<NetlogRequestContext, AppError> {
    let request = requests
        .get(original)
        .filter(|request| request.exchange == exchange)
        .ok_or_else(|| {
            AppError::new(
                ErrorCategory::Conflict,
                "Browser evidence is unavailable for this request",
                false,
            )
        })?;
    let start = request.start_time;
    let observations: serde_json::Value = serde_json::from_str(&request.observations)
        .map_err(|_| crate::traces::invalid("The recorded request observations are invalid"))?;
    let outcome = request
        .outcome
        .map(|record| {
            let meta = reader.meta(record)?;
            let mut terminal = reader.projection(record, meta)?;
            let cancelled = terminal.event_type == "CANCELLED";
            if terminal.phase == "PHASE_COMPLETE" && (terminal.failed || cancelled) {
                terminal.timestamp_ms = reader.end_time(record)?;
            }
            let redirect_without_status =
                terminal.event_type == "URL_REQUEST_REDIRECTED" && request.status.is_none();
            let mut finding = NetlogFinding {
                title: if cancelled {
                    let title = super::BROWSER_CANCELLED_REQUEST;
                    observations["outcome"]["networkError"]
                        .as_i64()
                        .map_or_else(
                            || title.to_owned(),
                            |error| format!("{title} Chromium network error {error}."),
                        )
                } else if terminal.failed {
                    "The browser recorded a request failure.".to_owned()
                } else if redirect_without_status && request.cached {
                    "The browser followed a cached redirect.".to_owned()
                } else if redirect_without_status {
                    "The browser followed a local redirect.".to_owned()
                } else if request.cached {
                    "Served from browser cache. HTTP status wasn’t recorded.".into()
                } else if let Some(status) = request.status {
                    format!("The browser received HTTP {status}.")
                } else {
                    super::ENDED_WITHOUT_HEAD.into()
                },
                detail: detail(&terminal, start, false),
                records: vec![record],
            };
            if cancelled
                && let Some(error_record) = observations["outcome"]["networkErrorEventIndex"]
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok())
            {
                finding.records.push(error_record);
            }
            if redirect_without_status
                && let Some(record) = observations["redirects"][0]["eventIndex"]
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok())
                && record != terminal.index
            {
                finding.records.insert(0, record);
            }
            if !terminal.failed
                && !cancelled
                && !redirect_without_status
                && let Some(end) = terminal.timestamp_ms
                && let Some(start) = start
                && let Some(failed) = preceding_failure(reader, request, start, end, record)?
            {
                // A shared source can race attempts or serve several requests.
                finding.title = format!("{} {}", failure_name(&failed), finding.title);
                finding.records.insert(0, failed.index);
                append_attempt_start(&mut finding, attempt_start(reader, &failed)?);
            }
            Ok::<_, AppError>(finding)
        })
        .transpose()?;
    Ok(NetlogRequestContext {
        start_ms: start,
        outcome,
        observations,
        timings: findings(reader, request, Section::Timing)?,
        connections: connection_findings(reader, requests, request)?,
        certificates: findings(reader, request, Section::Certificate)?,
        hop: request.hop,
    })
}
