//! Interpret recorded browser events independently of retained HTTP heads and bodies.

use super::{
    DependencyDirection, IndexedEvent, Names, dependency_direction, header_lines, integer, number,
    recorded_status, redirect_status, shared_caller_reference, source_id,
};
use crate::AppError;
use crate::netlog_evidence::{
    Activity, NetlogCookieDecision, NetlogDependency, NetlogEarlyHint, NetlogEvent, NetlogEvidence,
    NetlogField, NetlogRedirect, NetlogRequestEvidence, NetlogSummary, NetlogSummarySource,
    RequestEvidenceBudget, SharedAttribution, requests_for,
};
use crate::traces::json::netlog_store::{self as disk, EventWriter, Index, Range, Requests};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::AtomicBool;

type SourceFields = HashMap<u64, (usize, HashSet<NetlogField>)>;
#[cfg(test)]
const MAX_RAW_EVENT_BYTES: usize = disk::MAX_PREVIEW_BYTES;

#[derive(Default)]
pub(super) struct Builder {
    summary: NetlogSummary,
    scan: CaptureScan,
    activity: Activity,
    sources: crate::netlog_evidence::SourceIndex,
    dns_sources: SourceFields,
    connection_sources: SourceFields,
    bare_sockets: Vec<u64>,
    request_evidence_budget: RequestEvidenceBudget,
}

impl Builder {
    pub(super) fn request(&mut self, id: &str, row: NetlogRequestEvidence, bytes: usize) {
        self.summary.request_count += 1;
        if let Some(priority) = row.priority() {
            self.request_evidence_budget.insert(
                &mut self.summary.requests,
                id,
                row,
                bytes,
                priority,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record(
        &mut self,
        writer: &mut EventWriter,
        names: &Names<'_>,
        record: usize,
        original: Option<usize>,
        range: Range,
        event: &Value,
        synthetic: bool,
        complete_end: Option<f64>,
    ) -> Result<(), AppError> {
        let kind = names.event(event);
        let source_type = names.source(&event["source"]);
        let category = category(kind, source_type);
        let row = project_record(names, record, original, event);
        let failed = row.failed;
        let earlier = row.passive
            || row.already_active
            || row
                .timestamp_ms
                .zip(self.sources.start)
                .is_some_and(|(tick, origin)| tick < origin);
        let sample = Activity::counts(&row, &event["params"]);
        let flags = index_flags(&row, event, earlier, &sample);
        writer.event(record, range, &row, synthetic, flags)?;
        let net_error = integer(&event["params"]["net_error"]);
        self.sources.record(
            &row,
            synthetic,
            complete_end,
            net_error,
            number(&event["source"]["start_time"]),
        );
        if synthetic {
            return Ok(());
        }
        if earlier {
            self.summary.earlier_event_count += 1;
        } else {
            self.activity.sample(row.timestamp_ms, sample);
        }
        if failed {
            self.record_failure(&row, category, kind, net_error);
        }
        self.summary.event_count += 1;
        self.scan.count(kind, names.phase(event), category, failed);
        if let Some(id) = row.source_id {
            if row.shared_attribution == SharedAttribution::Source {
                for dependency in &row.dependencies {
                    let (source, related) = match dependency_direction(kind) {
                        DependencyDirection::Ignore => continue,
                        DependencyDirection::Forward => (id, dependency.source_id),
                        DependencyDirection::Reverse => (dependency.source_id, id),
                    };
                    if source != related {
                        writer.edge(source, related, record)?;
                    }
                }
            }
            self.summarize(id, &row, event, net_error);
        }
        Ok(())
    }

    fn summarize(&mut self, id: u64, row: &NetlogEvent, event: &Value, net_error: Option<i64>) {
        if row.category == "dns" {
            summarize_source(
                &mut self.summary.dns,
                &mut self.dns_sources,
                id,
                row,
                self.sources.outcome(id),
            );
        } else if matches!(row.category.as_str(), "socket" | "tls")
            && net_error.is_none_or(|code| {
                expected_result(&row.event_type, &event["params"], code).is_none()
            })
        {
            // A socket marker can acquire a relationship much later.
            // Defer its otherwise empty summary until all links are known.
            if socket_source(&row.source_type)
                && !row.failed
                && row.fields.is_empty()
                && self.sources.outcome(id).is_none()
                && self
                    .sources
                    .first_observation(id)
                    .is_some_and(|(first, _)| first == row.index)
            {
                self.bare_sockets.push(id);
                return;
            }
            summarize_source(
                &mut self.summary.connections,
                &mut self.connection_sources,
                id,
                row,
                self.sources.outcome(id),
            );
        }
    }

    // Preserve original record IDs and totals. Only the source's paired
    // spans, outcome and supporting records depend on observation order.
    fn replay_reordered(
        &mut self,
        index: &Index,
        constants: &Value,
        canceled: &AtomicBool,
    ) -> Result<(), AppError> {
        let ids = self.sources.prepare_replay();
        if ids.is_empty() {
            return Ok(());
        }
        self.bare_sockets.retain(|id| !ids.contains(id));
        let mut reader = index.read(constants, canceled)?;
        for id in ids {
            disk::check(canceled)?;
            let mut first = true;
            let mut rows = reader.ordered(id, true, None, disk::OrderFilter::All)?;
            while let Some(stored) = rows.next()? {
                if stored.synthetic() {
                    continue;
                }
                let record = stored.record();
                let meta = reader.meta(record)?;
                let (row, event) = reader.projected_value(record, meta)?;
                if first {
                    for (lookup, summaries) in [
                        (&mut self.dns_sources, &mut self.summary.dns),
                        (&mut self.connection_sources, &mut self.summary.connections),
                    ] {
                        if let Some((slot, seen)) = lookup.get_mut(&id) {
                            seen.clear();
                            summaries[*slot] = source_row(id, &row.source_type, record);
                        }
                    }
                }
                let error = integer(&event["params"]["net_error"]);
                self.sources.replay(id, &row, error, first);
                self.summarize(id, &row, &event, error);
                first = false;
            }
        }
        Ok(())
    }

    fn finish_connections(&mut self, canceled: &AtomicBool) -> Result<(), AppError> {
        let rows = &mut self.summary.connections;
        let mut reordered = false;
        for id in std::mem::take(&mut self.bare_sockets) {
            disk::check(canceled)?;
            if !self.sources.has_connection_context(id) {
                continue;
            }
            let Some((first, kind)) = self.sources.first_observation(id) else {
                continue;
            };
            if let Some(&(i, _)) = self.connection_sources.get(&id) {
                rows[i].event_index = first;
            } else {
                rows.push(source_row(id, kind, first));
            }
            reordered = true;
        }
        if reordered {
            rows.sort_unstable_by_key(|row| row.event_index);
        }
        rows.retain(|row| {
            !row.fields.is_empty()
                || row.outcome.is_some()
                || self.sources.has_connection_context(row.source_id)
        });
        self.connection_sources = SourceFields::new();
        self.dns_sources = SourceFields::new();
        Ok(())
    }

    fn record_failure(
        &mut self,
        row: &NetlogEvent,
        category: &str,
        kind: &str,
        net_error: Option<i64>,
    ) {
        // Do not retain arbitrary parameters or an unbounded number of groups.
        let operation = if kind.len() <= 96
            && kind
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
        {
            kind
        } else {
            category
        };
        let group = net_error.map_or_else(
            || operation.to_owned(),
            |code| format!("{operation} ({code})"),
        );
        let groups = &mut self.summary.diagnostic_groups;
        if groups.len() < 64 || groups.contains_key(&group) {
            *groups.entry(group).or_default() += 1;
        } else {
            *groups.entry("Other operations".into()).or_default() += 1;
        }
        self.summary.failed_event_count += 1;
        self.summary.request_failures += usize::from(category == "request");
        self.summary.other_failures += usize::from(category == "other");
        if let Some(id) = row.source_id
            && !self.summary.failure_examples.contains_key(category)
        {
            self.summary.failure_examples.insert(
                category.into(),
                NetlogSummarySource {
                    source_id: id,
                    source_display_id: None,
                    source_type: row.source_type.clone(),
                    event_index: row.index,
                    supporting_records: vec![row.index],
                    fields: vec![],
                    outcome: None,
                    original_request_ids: vec![],
                },
            );
        }
        self.summary.socket_failures += usize::from(category == "socket");
    }

    pub(super) fn finish(
        mut self,
        index: Index,
        requests: Requests,
        document: &Value,
        sockets: usize,
        body_memory_bytes: u64,
        canceled: &AtomicBool,
    ) -> Result<(NetlogEvidence, NetlogSummary), AppError> {
        self.replay_reordered(&index, &document["constants"], canceled)?;
        self.sources.finish(&requests, canceled)?;
        self.finish_connections(canceled)?;
        let mut previous = None;
        for request in requests.iter() {
            *self
                .summary
                .outcomes
                .entry(request.result_kind.into())
                .or_default() += 1;
            if previous != Some(request.source) {
                self.summary.request_source_count += 1;
                previous = Some(request.source);
            }
        }
        // Cover the full observed interval, even when its last timestamp
        // belongs to a complete span. Only original records contribute counts.
        if let Some(start) = self.sources.start {
            self.activity.sample(self.sources.end, [0; 10]);
            self.sources
                .socket_counts(&mut self.activity, start..f64::INFINITY, || {
                    disk::check(canceled)
                })?;
        }
        self.summary.time_tick_offset = number(&document["constants"]["timeTickOffset"]);
        self.summary.activity = self.activity.bins;
        self.summary.capture_start_ms = self.sources.start;
        self.summary.capture_end_ms = self.sources.end;
        self.summary.interval_ms = self.activity.width.max(1);
        self.summary.request_evidence_limited = self.request_evidence_budget.limited;
        self.summary.indexed_event_count = self.summary.event_count;
        self.summary.dns_lookups = if self.scan.resolver_requests > 0 {
            self.scan.resolver_requests
        } else {
            self.scan.dns_transactions
        };
        self.summary.dns_failures = self.scan.dns_failures;
        self.summary.socket_count = sockets;
        self.summary.tls_handshakes = self.scan.tls_handshakes;
        self.summary.tls_failures = self.scan.tls_failures;
        self.summary.browser = browser_fields(document);
        self.summary.extensions = extension_fields(document);
        {
            let mut reader = index.read(&document["constants"], canceled)?;
            // Scope examples to the failing event just as the Events view
            // does. A source can span multiple destinations or retries.
            for row in self.summary.failure_examples.values_mut() {
                reader.check()?;
                let meta = reader.meta(row.event_index)?;
                let mut event = reader.projection(row.event_index, meta)?;
                let host = requests
                    .exact(row.source_id, meta, row.event_index)
                    .filter(|request| request.source == row.source_id)
                    .and_then(|request| request.host.as_ref());
                self.sources
                    .annotate(&mut event, false, &requests, vec![], host, &|_| false);
                row.source_display_id = self.sources.display_id(row.source_id);
                row.fields = event.fields;
            }
            for row in self
                .summary
                .dns
                .iter_mut()
                .chain(&mut self.summary.connections)
            {
                // Keep the first observation, including a deferred socket
                // marker, followed only by events that changed this finding.
                if row.supporting_records.first() != Some(&row.event_index) {
                    row.supporting_records.insert(0, row.event_index);
                }
                let mut ids = BTreeSet::new();
                for &record in &row.supporting_records {
                    reader.check()?;
                    let meta = reader.meta(record)?;
                    let event = reader.projection(record, meta)?;
                    for request in requests_for(&requests, &event, meta) {
                        ids.insert(request.original.clone());
                    }
                }
                row.original_request_ids = ids.into_iter().collect();
                self.sources.summarize(row, &requests);
            }
        }
        Ok((
            NetlogEvidence::new(
                index.seal(&document["constants"], requests)?,
                self.sources,
                body_memory_bytes,
            ),
            self.summary,
        ))
    }
}

fn index_flags(row: &NetlogEvent, event: &Value, earlier: bool, sample: &[u64; 10]) -> u16 {
    let kind = row.event_type.as_str();
    let source_type = row.source_type.as_str();
    let url = event["params"]["url"].is_string();
    let job = kind == "URL_REQUEST_START_JOB" && row.phase != "PHASE_END";
    let transport = transport_event(kind, &event["params"]);
    let mut flags = disk::event_flags(&row.category, row.failed);
    for (present, flag) in [
        (earlier, disk::EARLIER),
        (
            sample[..5].iter().chain(&sample[7..]).any(|n| *n > 0),
            disk::HAS_ACTIVITY,
        ),
        (
            matches!(row.phase.as_str(), "PHASE_BEGIN" | "PHASE_END")
                || kind.starts_with("COOKIE_")
                || kind.contains("BYTES")
                || kind.contains("HEADERS")
                || row.shared_attribution == SharedAttribution::Unattributed,
            disk::HAS_DETAILS,
        ),
        (url, disk::HAS_URL),
        (job, disk::IS_JOB),
        (transport, disk::IS_TRANSPORT),
        (
            crate::netlog_evidence::has_context_event(row),
            disk::IS_CONTEXT,
        ),
        (request_source(source_type), disk::IS_REQUEST),
        (
            socket_source(source_type) || kind == "SOCKET_ALIVE",
            disk::IS_SOCKET,
        ),
        (
            matches!(source_type, "SOCKET" | "HTTP2_SESSION" | "QUIC_SESSION"),
            disk::IS_CONNECTION,
        ),
    ] {
        if present {
            flags |= flag;
        }
    }
    flags
}

fn transport_event(kind: &str, parameters: &Value) -> bool {
    matches!(
        kind,
        "SSL_CERTIFICATES_RECEIVED"
            | "CERT_VERIFY_PROC"
            | "CERT_VERIFIER_JOB"
            | "SSL_CONNECT"
            | "SOCKET_IN_USE"
            | "TCP_CONNECT"
            | "HOST_RESOLVER_MANAGER_REQUEST"
            | "HOST_RESOLVER_IMPL_REQUEST"
            | "SSL_CLIENT_CERT_PROVIDED"
            | "QUIC_SESSION_CERTIFICATE_VERIFIED"
            | "QUIC_SESSION_CERTIFICATE_VERIFY_FAILED"
            | "QUIC_SESSION_CRYPTO_HANDSHAKE_COMPLETE"
    ) || [
        "remote_address",
        "local_address",
        "version",
        "cipher_suite",
        "negotiated_protocol",
    ]
    .iter()
    .any(|key| parameters.get(key).is_some_and(|value| !value.is_null()))
        || (kind.starts_with("SSL_")
            || kind.starts_with("CERT_")
            || kind.starts_with("QUIC_SESSION_CERTIFICATE"))
            && [
                "cert_status",
                "is_issued_by_known_root",
                "ssl_lib_error",
                "net_error",
            ]
            .iter()
            .any(|key| parameters.get(key).is_some())
}

pub(super) fn request_source(source: &str) -> bool {
    matches!(source, "URL_REQUEST" | "DOH_URL_REQUEST")
}

fn socket_source(source: &str) -> bool {
    matches!(
        source,
        "SOCKET" | "UDP_SOCKET" | "BROKERED_SOCKET" | "PROXY_CLIENT_SOCKET"
    )
}

fn category(event: &str, source: &str) -> &'static str {
    if event.starts_with("HOST_RESOLVER_")
        || event.starts_with("DNS_")
        || source.starts_with("DNS_TRANSACTION")
        || source.starts_with("HOST_RESOLVER_")
    {
        "dns"
    } else if event.starts_with("SSL_")
        || event.starts_with("TLS_")
        || event.starts_with("CERT_")
        || event.starts_with("QUIC_SESSION_CERTIFICATE")
        || event.starts_with("QUIC_SESSION_CRYPTO")
        || source.starts_with("CERT_VERIFIER")
        || source == "SSL_CONNECT_JOB"
    {
        "tls"
    } else if socket_source(source)
        || matches!(source, "HTTP2_SESSION" | "QUIC_SESSION")
        || event.starts_with("SOCKET_")
        || event.starts_with("TCP_")
        || event.starts_with("UDP_")
        || event.starts_with("QUIC_SESSION_")
        || event.starts_with("CONNECT_JOB")
        || source.ends_with("_CONNECT_JOB")
        || source.ends_with("_STREAM_ATTEMPT")
        || event == "SOCKET_POOL_CONNECT_JOB_CREATED"
    {
        "socket"
    } else if request_source(source)
        || event.starts_with("URL_REQUEST_")
        || event.starts_with("HTTP_TRANSACTION_")
        || event.starts_with("COOKIE_")
    {
        "request"
    } else {
        "other"
    }
}

// These codes describe a lookup miss or routine teardown. Retain the
// recorded code in details without reporting a failed operation.
fn expected_result(kind: &str, params: &Value, code: i64) -> Option<&'static str> {
    match (kind, code) {
        ("HTTP_CACHE_OPEN_ENTRY", -2) => Some("Cache miss"),
        ("QUIC_SESSION_POOL_CLOSE_ALL_SESSIONS", -3)
            if params["quic_error"] == "QUIC_CONNECTION_CANCELLED"
                && [
                    "before_all_sessions_size",
                    "after_all_sessions_size",
                    "before_active_sessions_size",
                    "after_active_sessions_size",
                ]
                .iter()
                .all(|key| integer(&params[*key]) == Some(0)) =>
        {
            Some("Empty QUIC pool closed")
        }
        _ => None,
    }
}

fn failed(kind: &str, params: &Value) -> bool {
    integer(&params["net_error"])
        .is_some_and(|code| code < -1 && expected_result(kind, params, code).is_none())
        || kind == "TCP_CONNECT_ATTEMPT"
            && integer(&params["os_error"]).is_some_and(|code| code != 0)
        || kind == "DNS_TRANSACTION_RESPONSE"
            && integer(&params["rcode"]).is_some_and(|code| code > 0)
        || failure_description(kind).is_some()
}

// These events establish failure even when net_error is absent or zero.
fn failure_description(kind: &str) -> Option<&'static str> {
    match kind {
        "SSL_HANDSHAKE_ERROR" => Some("TLS handshake failed"),
        "SSL_READ_ERROR" => Some("TLS read failed"),
        "SSL_WRITE_ERROR" => Some("TLS write failed"),
        "QUIC_SESSION_CERTIFICATE_VERIFY_FAILED" => Some("QUIC certificate verification failed"),
        "HOST_RESOLVER_DNS_TASK_EXTRACTION_FAILURE" => Some("DNS answer extraction failed"),
        "HOST_RESOLVER_DNS_TASK_TIMEOUT" => Some("DNS lookup timed out"),
        _ => None,
    }
}

#[derive(Default)]
struct CaptureScan {
    resolver_requests: usize,
    dns_transactions: usize,
    dns_failures: usize,
    tls_handshakes: usize,
    tls_failures: usize,
}

impl CaptureScan {
    fn count(&mut self, kind: &str, phase: &str, category: &str, failed: bool) {
        if phase != "PHASE_END" {
            match kind {
                "HOST_RESOLVER_MANAGER_REQUEST"
                | "HOST_RESOLVER_IMPL_REQUEST"
                | "HOST_RESOLVER_SERVICE_ENDPOINT_REQUEST" => self.resolver_requests += 1,
                "DNS_TRANSACTION" => self.dns_transactions += 1,
                "SSL_CONNECT" | "SSL_SERVER_HANDSHAKE" => self.tls_handshakes += 1,
                _ => {}
            }
        }
        if kind == "QUIC_SESSION_CRYPTO_HANDSHAKE_COMPLETE" {
            self.tls_handshakes += 1;
        }
        self.dns_failures += usize::from(category == "dns" && failed);
        self.tls_failures += usize::from(category == "tls" && failed);
    }
}

fn display_text(value: &str) -> Option<String> {
    (!value.is_empty() && !value.chars().any(char::is_control)).then(|| value.to_owned())
}

fn symbol(value: &str) -> Option<String> {
    if value.is_empty()
        || !value.bytes().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b' ' | b'/' | b'+')
        })
    {
        return None;
    }
    Some(value.into())
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::Bool(_) | Value::Number(_) => Some(value.to_string()),
        Value::String(text) => symbol(text),
        _ => None,
    }
}

fn decoded_name(decoded: &str, value: &Value) -> String {
    symbol(decoded)
        .or_else(|| scalar(value))
        .unwrap_or_else(|| "Unknown".into())
}

pub(in crate::traces::json) fn project_record(
    names: &Names<'_>,
    record: usize,
    original: Option<usize>,
    value: &Value,
) -> NetlogEvent {
    let kind = names.event(value);
    let category = category(kind, names.source(&value["source"]));
    let mut row = event_projection(
        names,
        record,
        value,
        category,
        failed(kind, &value["params"]),
        true,
    );
    if original.is_some() {
        row.source_original_id = value["source"]["originalId"]
            .as_str()
            .and_then(display_text);
        row.source_scope = value["source"]["scope"].as_str().and_then(display_text);
        row.original_record_index = original;
        if value["traceComplete"] == true {
            "PHASE_COMPLETE".clone_into(&mut row.phase);
        }
    }
    row
}

fn event_projection(
    names: &Names<'_>,
    index: usize,
    event: &Value,
    category: &'static str,
    failed: bool,
    raw_available: bool,
) -> NetlogEvent {
    let source = &event["source"];
    let params = &event["params"];
    let source_type = names.source(source);
    let kind = names.event(event);
    let stream_id = integer(&params["stream_id"]).or_else(|| integer(&params["quic_stream_id"]));
    let unattributed_shared = shared_caller_reference(kind)
        || kind == "SSL_READ_ERROR"
        || match source_type {
            "HTTP2_SESSION" => stream_id.is_some_and(|id| id > 0),
            "QUIC_SESSION" => stream_id.is_some_and(|id| id >= 0),
            _ => false,
        };
    let dependency = &params["source_dependency"];
    let dependencies = source_id(dependency)
        .map(|source_id| NetlogDependency {
            source_id,
            source_display_id: None,
            source_type: decoded_name(names.source(dependency), &dependency["type"]),
        })
        .into_iter()
        .collect();
    NetlogEvent {
        index,
        event_type: decoded_name(kind, &event["type"]),
        source_type: decoded_name(source_type, &source["type"]),
        source_id: source_id(source),
        source_original_id: None,
        source_scope: None,
        original_record_index: None,
        timestamp_ms: number(&event["time"]),
        duration_ms: None,
        offset_ms: None,
        already_active: kind == "REQUEST_ALIVE"
            && names.phase(event) == "PHASE_BEGIN"
            && params["is_pending"].is_boolean(),
        passive: event["wasPassivelyCaptured"] == true,
        source_info: None,
        phase: decoded_name(names.phase(event), &event["phase"]),
        phase_missing: event["phase"].is_null(),
        category: category.into(),
        failed,
        stream_id,
        shared_attribution: if unattributed_shared {
            SharedAttribution::Unattributed
        } else {
            SharedAttribution::Source
        },
        fields: event_fields(names, kind, category, params, stream_id),
        dependencies,
        requests: Vec::new(),
        requests_limited: false,
        raw_available,
    }
}

fn push_field(fields: &mut Vec<NetlogField>, label: &'static str, value: Option<String>) {
    if let Some(value) = value {
        let field = NetlogField {
            label: label.into(),
            value,
        };
        fields.push(field);
    }
}

pub(super) fn host(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text.chars().any(char::is_control) {
        return None;
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    let url = if text.contains("://") {
        url::Url::parse(text).ok()?
    } else {
        url::Url::parse(&format!("https://{text}")).ok()?
    };
    Some(url.host_str()?.into())
}

fn address(value: &Value) -> Option<String> {
    let address = value.as_str()?;
    if address.len() > 64 {
        return None;
    }
    address
        .parse::<SocketAddr>()
        .map(|address| address.to_string())
        .or_else(|_| address.parse::<IpAddr>().map(|address| address.to_string()))
        .ok()
}

fn projected_addresses(fields: &mut Vec<NetlogField>, params: &Value, depth: u8) {
    for key in [
        "address_list",
        "addresses",
        "endpoints",
        "ipv4_endpoints",
        "ipv6_endpoints",
    ] {
        if let Some(items) = params[key].as_array() {
            for item in items {
                push_field(fields, "Address", address(item));
                if depth > 0 && item.is_object() {
                    projected_addresses(fields, item, depth - 1);
                }
            }
        }
    }
    if depth > 0 {
        if let Some(results) = params["results"].as_array() {
            for item in results {
                projected_addresses(fields, item, depth - 1);
            }
        } else if params["results"].is_object() {
            projected_addresses(fields, &params["results"], depth - 1);
        }
    }
}

fn proxy_choice(value: &Value) -> Option<String> {
    // PAC results can contain multiple host:port entries. Skip values carrying
    // URL user information, query parameters, or fragments.
    let text = value.as_str()?.trim();
    if text.contains(['@', '?', '#']) {
        return None;
    }
    display_text(text)
}

fn connection_hosts(fields: &mut Vec<NetlogField>, params: &Value) {
    for key in [
        "host",
        "hostname",
        "host_and_port",
        "host_port_pair",
        "destination",
        "server_name",
        "group_id",
        "group_name",
        "origin",
        "url",
    ] {
        let raw = &params[key];
        let Some(text) = raw.as_str() else { continue };
        // Pool keys can prefix a scheme with privacy flags. Never expose a
        // path, user information or isolation key as part of a source label.
        let name = if matches!(key, "group_id" | "group_name") {
            let origin = text.split_once("://").map_or(text, |(_, address)| address);
            if origin.contains(['@', '?', '#']) {
                continue;
            }
            host(&Value::String(origin.into()))
        } else {
            host(raw)
        };
        push_field(fields, "Host", name);
    }
}

fn proxy_fields(fields: &mut Vec<NetlogField>, params: &Value) {
    for key in [
        "proxy_chain",
        "proxy_server",
        "proxy_info",
        "pac_string",
        "proxy_list",
        "bad_proxy",
    ] {
        let value = &params[key];
        push_field(fields, "Proxy", proxy_choice(value));
        for proxy in value.as_array().into_iter().flatten() {
            push_field(fields, "Proxy", proxy_choice(proxy));
        }
    }
}

fn network_result_fields(
    fields: &mut Vec<NetlogField>,
    names: &Names<'_>,
    kind: &str,
    params: &Value,
) {
    if let Some(code) = integer(&params["net_error"]) {
        let value = names
            .errors
            .get(&code)
            .and_then(|name| symbol(name))
            .map_or_else(|| code.to_string(), |name| format!("{name} ({code})"));
        if let Some(label) = expected_result(kind, params, code) {
            push_field(fields, "Network result", Some(format!("{label} · {value}")));
            return;
        }
        if code < -1 {
            push_field(fields, "Network error", Some(value));
            return;
        }
        push_field(fields, "Network result", Some(value));
    }
    push_field(
        fields,
        "Failure",
        failure_description(kind).map(str::to_owned),
    );
}

fn event_fields(
    names: &Names<'_>,
    kind: &str,
    category: &str,
    params: &Value,
    stream_id: Option<i64>,
) -> Vec<NetlogField> {
    let mut fields = Vec::new();
    network_result_fields(&mut fields, names, kind, params);
    if let Some(id) = stream_id {
        push_field(&mut fields, "Stream ID", Some(id.to_string()));
    }
    match category {
        "dns" => {
            for key in ["host", "hostname", "qname"] {
                push_field(&mut fields, "Host", host(&params[key]));
            }
            for (key, label) in [
                ("dns_query_type", "Query type"),
                ("query_type", "Query type"),
                ("secure_dns_policy", "Secure DNS policy"),
                ("secure", "Secure DNS"),
                ("rcode", "DNS response code"),
                ("answer_count", "Answer count"),
                ("os_error", "OS error"),
                ("extraction_error", "Extraction error"),
            ] {
                push_field(&mut fields, label, scalar(&params[key]));
            }
            projected_addresses(&mut fields, params, 2);
        }
        "socket" | "tls" => {
            for (key, label) in [
                ("address", "Address"),
                ("local_address", "Local address"),
                ("source_address", "Local address"),
                ("remote_address", "Remote address"),
                ("remote_endpoint", "Remote address"),
                ("peer_address", "Remote address"),
            ] {
                push_field(&mut fields, label, address(&params[key]));
            }
            projected_addresses(&mut fields, params, 1);
            if category == "tls" {
                for (key, label) in [
                    ("version", "TLS version"),
                    ("cipher_suite", "Cipher suite"),
                    ("next_proto", "ALPN"),
                    ("negotiated_protocol", "ALPN"),
                    ("is_resumed", "Session resumed"),
                    ("key_exchange_group", "Key exchange group"),
                    ("peer_signature_algorithm", "Peer signature algorithm"),
                    ("encrypted_client_hello", "Encrypted Client Hello"),
                    ("ssl_lib_error", "TLS library error"),
                    ("cert_status", "Certificate status"),
                    ("cert_count", "Client certificate count"),
                    ("is_issued_by_known_root", "Known trust root"),
                ] {
                    push_field(&mut fields, label, scalar(&params[key]));
                }
            } else {
                push_field(&mut fields, "OS error", scalar(&params["os_error"]));
            }
        }
        "request" => request_fields(&mut fields, kind, params),
        _ => {}
    }
    if matches!(category, "socket" | "tls") || kind.starts_with("HTTP_STREAM_") {
        connection_hosts(&mut fields, params);
    }
    if kind.contains("PROXY") {
        proxy_fields(&mut fields, params);
    }
    if kind == "QUIC_SESSION_VERSION_NEGOTIATED" {
        push_field(&mut fields, "QUIC version", scalar(&params["version"]));
    }
    if matches!(
        kind,
        "SSL_CERTIFICATES_RECEIVED" | "CERT_VERIFY_PROC" | "CERT_VERIFIER_JOB"
    ) {
        let chain = params["certificates"]
            .as_array()
            .or_else(|| params["verified_cert"]["certificates"].as_array())
            .or_else(|| params["verified_cert"].as_array());
        if let Some(chain) = chain {
            push_field(&mut fields, "Certificates", Some(chain.len().to_string()));
        }
    }
    if let Some(byte_count) = params["byte_count"].as_u64() {
        push_field(&mut fields, "Bytes", Some(byte_count.to_string()));
    }
    unique_fields(fields)
}

// DNS and PAC lists can contain thousands of distinct entries.
fn unique_fields(mut fields: Vec<NetlogField>) -> Vec<NetlogField> {
    if fields.len() > 1 {
        let mut seen = HashSet::new();
        fields.retain(|field| seen.insert(field.clone()));
    }
    fields
}

fn request_fields(fields: &mut Vec<NetlogField>, kind: &str, params: &Value) {
    if kind == "URL_REQUEST_START_JOB" {
        push_field(fields, "Host", host(&params["url"]));
        push_field(fields, "Method", scalar(&params["method"]));
    }
    if kind == "TRANSPORT_SECURITY_STATE_SHOULD_UPGRADE_TO_SSL" {
        for (key, label) in [
            ("should_upgrade_to_ssl", "HTTPS upgrade decision"),
            ("get_sts_state_result", "HSTS state found"),
            ("host_found_in_hsts_bypass_list", "HSTS bypass"),
        ] {
            push_field(
                fields,
                label,
                params[key].as_bool().map(|value| value.to_string()),
            );
        }
    }
    if response_headers(kind) || kind == "URL_REQUEST_FAKE_RESPONSE_HEADERS_CREATED" {
        push_field(
            fields,
            "HTTP status",
            recorded_status(&params["headers"]).map(|status| status.to_string()),
        );
    }
    if kind == "COOKIE_INCLUSION_STATUS" {
        for flag in params["status"]
            .as_str()
            .into_iter()
            .chain(
                params["status"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            )
            .flat_map(|s| s.split([',', '|', ' ']))
        {
            if flag.starts_with("WARN_") {
                let warning = match flag {
                    "WARN_SAMESITE_UNSPECIFIED_CROSS_SITE_CONTEXT"
                    | "WARN_SAMESITE_NONE_INSECURE"
                    | "WARN_SAMESITE_UNSPECIFIED_LAX_ALLOW_UNSAFE"
                    | "WARN_STRICT_LAX_DOWNGRADE_STRICT_SAMESITE"
                    | "WARN_STRICT_CROSS_DOWNGRADE_STRICT_SAMESITE"
                    | "WARN_STRICT_CROSS_DOWNGRADE_LAX_SAMESITE"
                    | "WARN_LAX_CROSS_DOWNGRADE_STRICT_SAMESITE"
                    | "WARN_LAX_CROSS_DOWNGRADE_LAX_SAMESITE"
                    | "WARN_THIRD_PARTY_PHASEOUT"
                    | "WARN_ATTRIBUTE_VALUE_EXCEEDS_MAX_SIZE"
                    | "WARN_DOMAIN_NON_ASCII"
                    | "WARN_PORT_MISMATCH"
                    | "WARN_SCHEME_MISMATCH" => flag,
                    _ => "Unrecognized cookie warning",
                };
                push_field(fields, "Cookie warning", Some(warning.into()));
            }
        }
    }
    if let Some((operation, decision)) = cookie_decision(kind, params) {
        push_field(fields, "Cookie operation", Some(operation.into()));
        match decision {
            CookieDecision::Include => {
                push_field(fields, "Cookie decision", Some("Included".into()));
            }
            CookieDecision::Exclude(reasons) => {
                for reason in reasons {
                    push_field(fields, "Cookie exclusion", Some(reason));
                }
            }
        }
    }
    if kind == "COOKIE_INCLUSION_STATUS" && !fields.iter().any(|f| f.label == "Cookie operation") {
        let operation = params["operation"]
            .as_str()
            .filter(|op| matches!(*op, "send" | "store" | "expire"))
            .unwrap_or("unknown");
        push_field(fields, "Cookie operation", Some(operation.into()));
        push_field(fields, "Cookie decision", Some("Unknown".into()));
    }
    if kind == "URL_REQUEST_REDIRECT_JOB" {
        push_field(
            fields,
            "Browser redirect reason",
            redirect_reason(params["reason"].as_str()).map(str::to_owned),
        );
    }
}

fn source_row(id: u64, kind: &str, first: usize) -> NetlogSummarySource {
    NetlogSummarySource {
        source_id: id,
        source_display_id: None,
        source_type: kind.to_owned(),
        event_index: first,
        supporting_records: Vec::new(),
        outcome: None,
        fields: Vec::new(),
        original_request_ids: Vec::new(),
    }
}

fn summarize_source(
    rows: &mut Vec<NetlogSummarySource>,
    lookup: &mut SourceFields,
    id: u64,
    event: &NetlogEvent,
    outcome: Option<&str>,
) {
    if event.fields.is_empty() && outcome.is_none() && !socket_source(&event.source_type) {
        return;
    }
    let (index, seen) = lookup.entry(id).or_insert_with(|| {
        let index = rows.len();
        rows.push(source_row(id, &event.source_type, event.index));
        (index, HashSet::new())
    });
    let row = &mut rows[*index];
    // A successful retry may have no fields of its own. Keep the record
    // that changed the result alongside any earlier pending observation.
    let mut changed = row.outcome.as_deref() != outcome;
    if changed {
        row.outcome = outcome.map(str::to_owned);
    }
    for field in &event.fields {
        if field.label != "Bytes" && seen.insert(field.clone()) {
            row.fields.push(field.clone());
            changed = true;
        }
    }
    if changed {
        row.supporting_records.push(event.index);
    }
}

// The exporter is not a verified socket owner. Parse only argv[0] using
// the originating platform's separators, without OS lookups.
fn exporter(command: &str) -> Option<&str> {
    let line = command.trim_start();
    let path = if let Some(quote @ ('"' | '\'')) = line.chars().next() {
        let (path, rest) = line[1..].split_once(quote)?;
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return None;
        }
        path
    } else {
        let mut words = line.split_whitespace();
        let path = words.next()?;
        if words.next().is_some_and(|arg| !arg.starts_with('-'))
            && !path.to_ascii_lowercase().ends_with(".exe")
        {
            return None;
        }
        path
    };
    let name = path.rsplit(['/', '\\']).next()?;
    if path.starts_with('-')
        || path.contains("://")
        || path.contains(['"', '\'', '<', '>', '|', '?', '*'])
        || (path.contains('\\') || !path.contains('/'))
            && !name.to_ascii_lowercase().ends_with(".exe")
        || name.len() > 255
        || name.trim() != name
        || name.starts_with(['-', '.'])
        || name.is_empty()
        || name.contains([':', '=', '[', ']'])
        || name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "redacted" | "unknown" | "removed"
        )
    {
        return None;
    }
    Some(name)
}

#[test]
fn netlog_exporter_reads_only_unambiguous_executable_names() {
    for (command, name) in [
        (
            r#""C:\Program Files\Browser\browser.exe" --profile=private"#,
            "browser.exe",
        ),
        (r"C:\Browser\other.EXE --private", "other.EXE"),
        ("/usr/bin/chromium --private", "chromium"),
        (
            "'/Applications/Browser.app/Contents/MacOS/Example Browser' --flag",
            "Example Browser",
        ),
    ] {
        assert_eq!(exporter(command), Some(name));
    }
    for command in [
        "",
        "--flag=/private/name.exe",
        r"C:\Program Files\Chromium.exe",
        r#""/usr/bin/browser"#,
        "<redacted>",
        "/usr/bin/",
        "unknown",
        "http://address?key=private",
        "https://example.invalid/secret",
    ] {
        assert_eq!(exporter(command), None);
    }
}

fn browser_fields(document: &Value) -> Vec<NetlogField> {
    let info = document["constants"]
        .get("clientInfo")
        .filter(|item| item.as_object().is_some_and(|obj| !obj.is_empty()))
        .or_else(|| document.get("clientInfo"));
    let info = info.unwrap_or(&Value::Null);
    [
        ("name", "Browser"),
        ("product", "Product"),
        ("version", "Version"),
        ("channel", "Channel"),
        ("os_type", "Platform"),
        ("os_version", "Platform version"),
        ("official", "Official build"),
        ("cl", "Revision"),
    ]
    .into_iter()
    .map(|(key, label)| (&info[key], label))
    .chain([
        (&document["constants"]["logCaptureMode"], "Capture mode"),
        (
            &document["constants"]["logFormatVersion"],
            "Log format version",
        ),
    ])
    .filter_map(|(value, label)| {
        Some(NetlogField {
            label: label.into(),
            value: match value {
                Value::String(text) => display_text(text)?,
                value => scalar(value)?,
            },
        })
    })
    .chain(
        info["command_line"]
            .as_str()
            .and_then(exporter)
            .map(|name| NetlogField {
                label: "NetLog exporter".into(),
                value: name.into(),
            }),
    )
    .collect()
}

fn extension_fields(document: &Value) -> Vec<NetlogField> {
    let polled = &document["polledData"];
    let client = &document["constants"]["clientInfo"];
    [
        &polled["extensionInfo"],
        &polled["extensions"],
        &client["extensions"],
        &document["clientInfo"]["extensions"],
        &document["extensionInfo"],
        &document["extensions"],
    ]
    .into_iter()
    .find_map(Value::as_array)
    .into_iter()
    .flatten()
    .filter_map(|entry| {
        let name = entry["name"].as_str().and_then(display_text);
        let id = entry["id"].as_str().and_then(symbol);
        let version = scalar(&entry["version"]);
        let value = match (name, id, version) {
            (Some(name), Some(id), Some(version)) => format!("{name} {version} ({id})"),
            (Some(name), Some(id), None) => format!("{name} ({id})"),
            (Some(name), None, Some(version)) => format!("{name} {version}"),
            (Some(value), None, None) | (None, Some(value), _) => value,
            (None, None, _) => return None,
        };
        Some(NetlogField {
            label: "Extension".into(),
            value,
        })
    })
    .collect()
}

fn response_headers(kind: &str) -> bool {
    kind.contains("READ_RESPONSE_HEADERS")
        || kind == "HTTP_TRANSACTION_READ_EARLY_HINTS_RESPONSE_HEADERS"
}

fn cookie_exclusion_flag(flag: &str) -> Option<&str> {
    // Chromium's CookieInclusionStatus::GetDebugString emits these tokens.
    // Preserve unfamiliar exclusion decisions without copying arbitrary text.
    let name = flag.strip_prefix("EXCLUDE_")?;
    Some(match name {
        "UNKNOWN_ERROR"
        | "HTTP_ONLY"
        | "SECURE_ONLY"
        | "DOMAIN_MISMATCH"
        | "NOT_ON_PATH"
        | "SAMESITE_STRICT"
        | "SAMESITE_LAX"
        | "SAMESITE_UNSPECIFIED_TREATED_AS_LAX"
        | "SAMESITE_NONE_INSECURE"
        | "USER_PREFERENCES"
        | "FAILURE_TO_STORE"
        | "NONCOOKIEABLE_SCHEME"
        | "OVERWRITE_SECURE"
        | "OVERWRITE_HTTP_ONLY"
        | "INVALID_DOMAIN"
        | "INVALID_PREFIX"
        | "INVALID_PARTITIONED"
        | "NAME_VALUE_PAIR_EXCEEDS_MAX_SIZE"
        | "ATTRIBUTE_VALUE_EXCEEDS_MAX_SIZE"
        | "DOMAIN_NON_ASCII"
        | "PORT_MISMATCH"
        | "SCHEME_MISMATCH"
        | "SHADOWING_DOMAIN"
        | "DISALLOWED_CHARACTER"
        | "THIRD_PARTY_PHASEOUT"
        | "NO_COOKIE_CONTENT"
        | "ANONYMOUS_CONTEXT"
        | "INVALID_PATH"
        | "AMBIGUOUS_SERIALIZATION" => flag,
        _ => "Unrecognized exclusion reason",
    })
}

enum CookieDecision {
    Include,
    Exclude(Vec<String>),
}

fn cookie_decision(kind: &str, params: &Value) -> Option<(&'static str, CookieDecision)> {
    match kind {
        "COOKIE_GET_BLOCKED_BY_NETWORK_DELEGATE" => Some((
            "send",
            CookieDecision::Exclude(vec!["Blocked by network delegate".into()]),
        )),
        "COOKIE_SET_BLOCKED_BY_NETWORK_DELEGATE" => Some((
            "store",
            CookieDecision::Exclude(vec!["Blocked by network delegate".into()]),
        )),
        "COOKIE_INCLUSION_STATUS" => {
            let operation = match params["operation"].as_str() {
                Some("send") => "send",
                Some("store") => "store",
                Some("expire") => "expire",
                _ => "unknown",
            };
            let status = &params["status"];
            let mut included = false;
            let mut reasons = Vec::new();
            for flag in status
                .as_str()
                .into_iter()
                .chain(
                    status
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str),
                )
                .flat_map(|value| value.split([',', '|', ' ']))
                .map(str::trim)
            {
                included |= flag == "INCLUDE";
                if let Some(reason) = cookie_exclusion_flag(flag)
                    && !reasons.contains(&reason)
                {
                    reasons.push(reason);
                }
            }
            if reasons.is_empty() {
                included.then_some((operation, CookieDecision::Include))
            } else {
                Some((
                    operation,
                    CookieDecision::Exclude(reasons.into_iter().map(str::to_owned).collect()),
                ))
            }
        }
        _ => None,
    }
}

fn redirect_reason(reason: Option<&str>) -> Option<&'static str> {
    match reason? {
        "HSTS" => Some("HSTS"),
        "HttpsUpgrades" | "HTTPS Upgrades" => Some("HTTPS Upgrades"),
        "HttpsFirstMode" | "HTTPS-First Mode" => Some("HTTPS-First Mode"),
        _ => None,
    }
}

fn header_value(headers: &Value, name: &str) -> Option<String> {
    header_lines(headers).find_map(|line| {
        let (label, value) = str::from_utf8(&line).ok()?.split_once(':')?;
        label
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

#[derive(Default)]
struct Redirect {
    job: Option<usize>,
    synthetic: Option<usize>,
    followed: Option<usize>,
    network_status: Option<(usize, u16)>,
    browser_status: Option<u16>,
    reason: Option<&'static str>,
    destination: Option<String>,
}

impl Redirect {
    fn observe(&mut self, event: &IndexedEvent<'_>, kind: &str, index: usize) {
        let params = &event.value["params"];
        match kind {
            "URL_REQUEST_REDIRECT_JOB" => {
                self.job = Some(index);
                self.reason = redirect_reason(params["reason"].as_str());
            }
            "URL_REQUEST_FAKE_RESPONSE_HEADERS_CREATED" => {
                self.synthetic = Some(index);
                let headers = &params["headers"];
                self.browser_status = recorded_status(headers);
                self.reason = self.reason.or_else(|| {
                    redirect_reason(header_value(headers, "Non-Authoritative-Reason").as_deref())
                });
                self.destination = header_value(headers, "Location")
                    .as_deref()
                    .and_then(display_text);
            }
            "URL_REQUEST_REDIRECTED" => {
                self.followed = Some(index);
                if let Some(location) = params["location"].as_str().and_then(display_text) {
                    self.destination = Some(location);
                }
            }
            _ if response_headers(kind) => {
                if let Some(status) =
                    recorded_status(&params["headers"]).filter(|&status| redirect_status(status))
                {
                    self.network_status = Some((index, status));
                }
            }
            _ => {}
        }
    }

    fn evidence(
        &self,
        request_url: Option<&str>,
        next_url: Option<&str>,
    ) -> Option<NetlogRedirect> {
        let scheme_is = |url: Option<&str>, expected: &str| {
            url.and_then(|url| url.split_once("://"))
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(expected))
        };
        if let Some(event_index) = self.synthetic.or(self.job) {
            let destination = self.destination.as_deref().or(next_url);
            let upgrade = scheme_is(request_url, "http")
                && if destination.is_some() {
                    scheme_is(destination, "https")
                } else {
                    self.reason.is_some()
                };
            Some(NetlogRedirect {
                event_index,
                kind: if upgrade {
                    "browser-https-upgrade"
                } else {
                    "browser-redirect"
                },
                status: self.browser_status,
                reason: self.reason,
            })
        } else {
            let event_index = self
                .followed
                .or_else(|| self.network_status.map(|(index, _)| index))?;
            Some(NetlogRedirect {
                event_index,
                kind: "redirect-observed",
                status: self.network_status.map(|(_, status)| status),
                reason: None,
            })
        }
    }
}

fn early_hints(
    kind: &str,
    event: &IndexedEvent<'_>,
    event_index: usize,
) -> Option<NetlogEarlyHint> {
    if !response_headers(kind) {
        return None;
    }
    let headers = &event["params"]["headers"];
    let explicit = kind == "HTTP_TRANSACTION_READ_EARLY_HINTS_RESPONSE_HEADERS";
    let status = recorded_status(headers).or(explicit.then_some(103))?;
    if status != 103 {
        return None;
    }
    let mut seen = HashSet::new();
    let header_names = header_lines(headers)
        .filter_map(|line| {
            let name = str::from_utf8(&line[..line.iter().position(|&b| b == b':')?])
                .ok()?
                .trim();
            transmog_core::HeaderField::from_recorded(name, "").ok()?;
            Some(name.to_ascii_lowercase())
        })
        .filter(|name| seen.insert(name.clone()))
        .collect();
    Some(NetlogEarlyHint {
        event_index,
        status,
        header_names,
    })
}

pub(super) struct RequestObservations {
    row: NetlogRequestEvidence,
    redirect: Redirect,
}

impl RequestObservations {
    pub(super) fn new(hop: usize) -> Self {
        Self {
            row: NetlogRequestEvidence {
                hop,
                cookies: Vec::new(),
                redirects: Vec::new(),
                early_hints: Vec::new(),
                outcome: None,
            },
            redirect: Redirect::default(),
        }
    }

    pub(super) fn observe(&mut self, kind: &str, event: &IndexedEvent<'_>) {
        let Some(index) = event.index else { return };
        self.redirect.observe(event, kind, index);
        if let Some((operation, decision)) = cookie_decision(kind, &event["params"]) {
            self.observe_cookie(index, operation, decision);
        }
        if let Some(hint) = early_hints(kind, event, index) {
            self.row.early_hints.push(hint);
        }
    }

    fn observe_cookie(
        &mut self,
        event_index: usize,
        operation: &'static str,
        decision: CookieDecision,
    ) {
        let (included, reasons) = match decision {
            CookieDecision::Include => {
                // One original record is enough to show inclusion for this operation.
                if self
                    .row
                    .cookies
                    .iter()
                    .any(|row| row.included && row.operation == operation)
                {
                    return;
                }
                (true, Vec::new())
            }
            CookieDecision::Exclude(reasons) => (false, reasons),
        };
        self.row.cookies.push(NetlogCookieDecision {
            event_index,
            operation,
            included,
            reasons,
        });
    }

    pub(super) fn finish(
        mut self,
        request_url: Option<&str>,
        next_url: Option<&str>,
    ) -> NetlogRequestEvidence {
        if let Some(redirect) = self.redirect.evidence(request_url, next_url) {
            self.row.redirects.push(redirect);
        }
        self.row
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::netlog_evidence::{NetlogEventQuery, redact_netlog_context};
    use serde_json::json;

    fn event(id: u64, source: &str, kind: &str, phase: &str, time: u64, params: Value) -> Value {
        let mut event =
            json!({"source":{"id":id,"type":source},"type":kind,"phase":phase,"time":time});
        event["params"] = params;
        event
    }

    #[test]
    fn netlog_expected_cache_and_pool_results_stay_out_of_failure_queries_and_bins() {
        let close = |id, params| {
            event(
                id,
                "QUIC_SESSION_POOL",
                "QUIC_SESSION_POOL_CLOSE_ALL_SESSIONS",
                "PHASE_NONE",
                id,
                params,
            )
        };
        let empty = json!({"net_error":-3, "quic_error":"QUIC_CONNECTION_CANCELLED",
            "before_all_sessions_size":0, "before_active_sessions_size":0,
            "after_all_sessions_size":0, "after_active_sessions_size":0});
        let mut active = empty.clone();
        active["before_all_sessions_size"] = json!(1);
        let mut different = empty.clone();
        different["quic_error"] = json!("QUIC_INTERNAL_ERROR");
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":[
                event(1,"URL_REQUEST","HTTP_CACHE_OPEN_ENTRY","PHASE_END",1,json!({"net_error":-2})),
                close(2,empty),
                event(3,"URL_REQUEST","HTTP_CACHE_OPEN_ENTRY","PHASE_END",3,json!({"net_error":-400})),
                event(4,"URL_REQUEST","HTTP_TRANSACTION_READ_HEADERS","PHASE_END",4,json!({"net_error":-2})),
                close(5,active), close(6,different), close(7,json!({"net_error":-3})),
            ]}),1,"expected-results",&AtomicBool::default(),&|_,_|{},false,
        ).unwrap();
        let summary = &imported.context["netlog"];
        assert_eq!(summary["failedEventCount"], 5);
        assert!(
            !summary["connections"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["sourceId"] == 2)
        );
        assert_eq!(
            summary["activity"]
                .as_object()
                .unwrap()
                .values()
                .map(|bin| bin[5].as_u64().unwrap())
                .sum::<u64>(),
            5
        );
        let evidence = imported.netlog_evidence.unwrap();
        let all = evidence.events(&NetlogEventQuery::default(), |_| true);
        for row in &all.events[..2] {
            assert!(!row.failed);
            assert!(
                row.fields
                    .iter()
                    .any(|field| field.label == "Network result")
            );
        }
        let failures = evidence.events(
            &NetlogEventQuery {
                failures_only: true,
                ..Default::default()
            },
            |_| true,
        );
        assert!(failures.events.iter().map(|event| event.index).eq(2..7));
    }

    #[test]
    fn netlog_out_of_range_ticks_are_untimed_and_cannot_anchor_the_plot() {
        let mut invalid = event(1, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", 0, json!({}));
        invalid["time"] = json!("9007199254740992");
        let mut negative = invalid.clone();
        negative["time"] = json!(-9_007_199_254_740_992_i64);
        let capture = json!({"constants":{}, "events":[
            invalid,
            event(1, "SOCKET", "TCP_CONNECT", "PHASE_BEGIN", 5, json!({})),
            negative,
            event(1, "SOCKET", "TCP_CONNECT", "PHASE_END", 9, json!({}))
        ]});
        for disk in [false, true] {
            let imported = super::super::import_fixture(
                &capture,
                1,
                "clock-range",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap();
            let summary = &imported.context["netlog"];
            assert_eq!(summary["captureStartMs"].as_f64(), Some(5.0));
            assert_eq!(summary["captureEndMs"].as_f64(), Some(9.0));
            assert_eq!(summary["earlierEventCount"], 0);
            assert_eq!(summary["activity"]["5"][6], 1);
            assert_eq!(summary["activity"]["9"][6], 1);
            let evidence = imported.netlog_evidence.unwrap();
            let page = evidence.events(
                &serde_json::from_value(json!({
                    "window":{}, "chronological":true, "untimedOnly":true
                }))
                .unwrap(),
                |_| true,
            );
            assert_eq!(page.matched, Some(2));
            assert!(page.events.iter().map(|e| e.index).eq([0, 2]));
            assert!(page.events.iter().all(|event| event.timestamp_ms.is_none()));
            assert!(
                evidence
                    .raw_event(0)
                    .unwrap()
                    .json
                    .contains("9007199254740992")
            );
        }
    }

    #[test]
    fn netlog_out_of_range_complete_end_cannot_inflate_socket_peaks() {
        let capture = json!({"traceEvents":[
            {"cat":"netlog","pid":1,"id":"0x1","name":"SOCKET_ALIVE","ph":"X",
             "ts":5000,"dur":1e22,"args":{"source_type":"SOCKET","params":{}}},
            {"cat":"netlog","pid":1,"id":"0x1","name":"SOCKET_BYTES_SENT","ph":"I",
             "ts":9000,"args":{"source_type":"SOCKET","params":{"byte_count":1}}}
        ]});
        for disk in [false, true] {
            let imported = super::super::import_fixture(
                &capture,
                1,
                "clock-span",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap();
            let summary = &imported.context["netlog"];
            assert_eq!(summary["captureEndMs"].as_f64(), Some(9.0));
            assert_eq!(summary["activity"]["5"][9], 0);
            assert_eq!(summary["activity"]["9"][4], 1);
        }
    }

    #[test]
    fn netlog_separates_passive_records_source_creation_and_observed_time() {
        let socket = |id, time| event(id, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", time, json!({}));
        let mut first = socket(1, 1);
        first["wasPassivelyCaptured"] = json!(true);
        let mut last = socket(2, 72_000_011);
        last["source"]["start_time"] = json!("71997256");
        let mut overlapping = socket(3, 72_000_003);
        overlapping["wasPassivelyCaptured"] = json!(true);
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":[first,socket(4,72_000_001),overlapping,last,socket(2,72_000_012)]}),
            1,"clocks",&AtomicBool::default(),&|_,_|{},false,
        ).unwrap();
        let summary = &imported.context["netlog"];
        assert_eq!(summary["captureStartMs"].as_f64(), Some(72_000_001.0));
        assert_eq!(summary["captureEndMs"].as_f64(), Some(72_000_012.0));
        assert_eq!(summary["earlierEventCount"], 2);
        let evidence = imported.netlog_evidence.unwrap();
        let earlier = evidence.events(
            &NetlogEventQuery {
                earlier_only: true,
                ..Default::default()
            },
            |_| true,
        );
        assert!(
            earlier
                .events
                .iter()
                .all(|e| e.passive && !e.already_active)
        );
        assert!(earlier.events.iter().map(|event| event.index).eq([0, 2]));
        let range = evidence.events(
            &NetlogEventQuery {
                start_ms: Some(72_000_001.0),
                end_ms: Some(72_000_013.0),
                ..Default::default()
            },
            |_| true,
        );
        assert!(range.events.iter().map(|event| event.index).eq([1, 3, 4]));
        let page = evidence.events(
            &NetlogEventQuery {
                group_sources: true,
                source_sort: Some("start".into()),
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(page.events[1].source_id, Some(2));
        let info = serde_json::to_value(&page.events[1].source_info).unwrap();
        assert_eq!(info["createdMs"], 71_997_256.0);
        assert_eq!(info["startMs"], 72_000_011.0);
        assert_eq!(info["endMs"], 72_000_012.0);
    }

    fn split_failure_events() -> Vec<Value> {
        let mut events = vec![
            event(
                12,
                "DNS_TRANSACTION",
                "DNS_TRANSACTION",
                "PHASE_BEGIN",
                1,
                json!({"hostname":"missing.example"}),
            ),
            event(
                20,
                "TCP_CONNECT_JOB",
                "SOCKET_POOL_CONNECT_JOB_CREATED",
                "PHASE_NONE",
                2,
                json!({"group_id":"https://api.example:443"}),
            ),
            event(
                21,
                "SOCKET",
                "SOCKET_ALIVE",
                "PHASE_BEGIN",
                3,
                json!({"source_dependency":{"id":20,"type":"TCP_CONNECT_JOB"}}),
            ),
            event(
                21,
                "SOCKET",
                "TCP_CONNECT_ATTEMPT",
                "PHASE_BEGIN",
                4,
                json!({"address":"192.0.2.21:443"}),
            ),
        ];
        for n in 5..1050 {
            events.push(event(
                30,
                "SOCKET",
                "SOCKET_BYTES_RECEIVED",
                "PHASE_NONE",
                n,
                json!({"byte_count":1}),
            ));
        }
        events.extend([
            event(
                12,
                "DNS_TRANSACTION",
                "DNS_TRANSACTION_RESPONSE",
                "PHASE_NONE",
                1050,
                json!({"rcode":3}),
            ),
            event(
                12,
                "DNS_TRANSACTION",
                "DNS_TRANSACTION",
                "PHASE_END",
                1051,
                json!({"net_error":-105}),
            ),
            event(
                21,
                "SOCKET",
                "TCP_CONNECT_ATTEMPT",
                "PHASE_END",
                1052,
                json!({"net_error":-118}),
            ),
            event(
                20,
                "TCP_CONNECT_JOB",
                "CONNECT_JOB",
                "PHASE_END",
                1053,
                json!({"net_error":-118}),
            ),
        ]);
        events
    }

    #[test]
    fn netlog_source_search_keeps_split_failures_and_cross_page_dependencies() {
        let events = split_failure_events();
        let mut imported = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            1,
            "sources",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let summary = &imported.context["netlog"];
        assert_eq!(summary["socketFailures"], 2);
        assert!(summary["connections"].to_string().contains("api.example"));
        let evidence = imported.netlog_evidence.take().unwrap();
        let search = |query: &NetlogEventQuery| evidence.events(query, |_| true);
        let dns = search(&NetlogEventQuery {
            search: Some("MISSING.EXAMPLE".into()),
            category: Some("dns".into()),
            failures_only: true,
            ..Default::default()
        });
        assert_eq!(dns.total, 2);
        assert!(
            dns.events
                .iter()
                .all(|e| e.fields.iter().any(|f| f.value == "missing.example"))
        );
        assert_eq!(dns.events[1].duration_ms, Some(1050.0));
        let socket = search(&NetlogEventQuery {
            search: Some("api.example".into()),
            source_id: Some(21),
            failures_only: true,
            ..Default::default()
        });
        assert_eq!(socket.total, 1);
        let attempt = &socket.events[0];
        assert!(attempt.fields.iter().any(|f| f.value == "192.0.2.21:443"));
        assert_eq!(attempt.duration_ms, Some(1048.0));
        let info = serde_json::to_value(attempt).unwrap();
        assert_eq!(
            info["sourceInfo"]["failure"],
            "Attempt to 192.0.2.21:443 failed (-118)"
        );
        assert_eq!(info["sourceInfo"]["via"], 20);
        assert_eq!(info["sourceInfo"]["related"][0]["sourceId"], 20);
        let mut q = NetlogEventQuery {
            group_sources: true,
            failures_only: true,
            limit: Some(1),
            ..Default::default()
        };
        for id in [12, 20, 21] {
            let page = search(&q);
            assert_eq!(page.total, 1);
            assert_eq!(page.events[0].source_id, Some(id));
            q.after = page.next_cursor;
            if id == 21 {
                q.before = page.previous_cursor;
            }
        }
        assert_eq!(q.after, None);
        assert_eq!(search(&q).events[0].source_id, Some(20));
        redact_netlog_context(&mut imported.context);
        assert!(!imported.context.to_string().contains("api.example"));
        assert!(!imported.context.to_string().contains("missing.example"));
    }

    #[test]
    fn netlog_failure_search_matches_the_address_of_the_paired_attempt_and_dns_reason() {
        let mut events = split_failure_events();
        events.extend([
            event(
                21,
                "SOCKET",
                "TCP_CONNECT_ATTEMPT",
                "PHASE_BEGIN",
                1054,
                json!({"address":"192.0.2.22:443"}),
            ),
            event(
                21,
                "SOCKET",
                "TCP_CONNECT_ATTEMPT",
                "PHASE_END",
                1055,
                json!({}),
            ),
        ]);
        let evidence = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            1,
            "failure-search",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap()
        .netlog_evidence
        .unwrap();
        for group_sources in [false, true] {
            let search = |term: &str| {
                evidence.events(
                    &NetlogEventQuery {
                        search: Some(term.into()),
                        failures_only: true,
                        count_matches: true,
                        group_sources,
                        ..Default::default()
                    },
                    |_| true,
                )
            };
            let timeout = search("192.0.2.21:443");
            assert_eq!(timeout.matched, Some(1));
            assert_eq!(timeout.events[0].phase, "PHASE_END");
            assert!(
                timeout.events[0]
                    .fields
                    .iter()
                    .any(|field| field.label == "Attempt address")
            );
            assert_eq!(search("192.0.2.22").matched, Some(0));
            let dns = search("NxDomain");
            assert_eq!(dns.matched, Some(1));
            assert_eq!(dns.events[0].event_type, "DNS_TRANSACTION_RESPONSE");
        }
    }

    #[test]
    fn netlog_endpoint_search_distinguishes_candidates_from_attempts() {
        let first = "192.0.2.1:443";
        let second = "192.0.2.2:443";
        let socket = |id, kind, phase, time, params| event(id, "SOCKET", kind, phase, time, params);
        let candidates = json!({"address_list":[first, second]});
        let timeout = json!({"net_error":-118});
        let initial = json!({"host":"initial.example", "address":first});
        let result = json!({"host":"final.example", "remote_address":second, "net_error":-118});
        let events = json!([
            socket(31, "TCP_CONNECT", "PHASE_BEGIN", 1, candidates.clone()),
            socket(
                31,
                "TCP_CONNECT_ATTEMPT",
                "PHASE_BEGIN",
                2,
                json!({"address":second})
            ),
            socket(31, "TCP_CONNECT_ATTEMPT", "PHASE_END", 3, timeout.clone()),
            socket(31, "TCP_CONNECT", "PHASE_END", 4, timeout),
            socket(32, "TCP_CONNECT", "PHASE_BEGIN", 5, candidates),
            socket(
                32,
                "TCP_CONNECT",
                "PHASE_END",
                6,
                json!({"remote_address":second})
            ),
            socket(33, "TCP_CONNECT_ATTEMPT", "PHASE_BEGIN", 7, initial),
            socket(33, "TCP_CONNECT_ATTEMPT", "PHASE_END", 8, result),
        ]);
        let evidence = super::super::import_fixture(
            &json!({"constants":{}, "events":events}),
            1,
            "endpoints",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap()
        .netlog_evidence
        .unwrap();
        let search = |term: &str, failures_only| {
            evidence
                .events(
                    &NetlogEventQuery {
                        search: Some(term.into()),
                        failures_only,
                        ..Default::default()
                    },
                    |_| true,
                )
                .events
                .into_iter()
                .map(|row| row.index)
                .collect::<Vec<_>>()
        };
        assert_eq!(search(first, false), [0, 4, 6]);
        assert_eq!(search(first, true), [] as [usize; 0]);
        assert_eq!(search(second, true), [2, 7]);
        assert_eq!(search(second, false), [0, 1, 2, 4, 5, 7]);
        assert_eq!(search("initial.example", true), [] as [usize; 0]);
        assert_eq!(search("final.example", true), [7]);
    }

    #[test]
    fn netlog_endpoint_keeps_distinct_names_without_guessing_the_failed_host() {
        let events = json!([
            event(
                31,
                "SOCKET",
                "SSL_CONNECT",
                "PHASE_BEGIN",
                1,
                json!({"host":"proxy.example:443", "server_name":"origin.example"})
            ),
            event(
                31,
                "SOCKET",
                "SSL_CONNECT",
                "PHASE_END",
                2,
                json!({"net_error":-107})
            ),
        ]);
        let capture = super::super::import_fixture(
            &json!({"constants":{}, "events":events}),
            1,
            "endpoint-hosts",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let example = &capture.context["netlog"]["failureExamples"]["tls"];
        assert_eq!(example["eventIndex"], 1);
        assert!(!example["fields"].to_string().contains(".example"));
        let evidence = capture.netlog_evidence.unwrap();
        let page = evidence.events(
            &NetlogEventQuery {
                source_id: Some(31),
                ..Default::default()
            },
            |_| true,
        );
        let info = serde_json::to_value(&page.events[0].source_info).unwrap();
        assert_eq!(info["hosts"], json!(["proxy.example", "origin.example"]));
        assert!(
            !page.events[1]
                .fields
                .iter()
                .any(|f| f.label == "Source host")
        );
    }

    #[test]
    fn netlog_source_result_uses_the_destination_response_after_a_redirect() {
        for status in [None, Some(200)] {
            let request =
                |kind, phase, time, params| event(28, "URL_REQUEST", kind, phase, time, params);
            let mut events = vec![
                request(
                    "URL_REQUEST_START_JOB",
                    "PHASE_BEGIN",
                    1,
                    json!({"url":"https://first.example/"}),
                ),
                request(
                    "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                    "PHASE_NONE",
                    2,
                    json!({"headers":["HTTP/1.1 302 Found", "Location: https://second.example/"]}),
                ),
                request(
                    "URL_REQUEST_REDIRECTED",
                    "PHASE_NONE",
                    3,
                    json!({"location":"https://second.example/"}),
                ),
                request(
                    "URL_REQUEST_START_JOB",
                    "PHASE_BEGIN",
                    4,
                    json!({"url":"https://second.example/"}),
                ),
            ];
            if let Some(code) = status {
                events.push(request(
                    "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                    "PHASE_NONE",
                    5,
                    json!({"headers":[format!("HTTP/1.1 {code} OK")]}),
                ));
            } else {
                events.push(request(
                    "REQUEST_ALIVE",
                    "PHASE_END",
                    5,
                    json!({"net_error":-105}),
                ));
            }
            let evidence = super::super::import_fixture(
                &json!({"constants":{},"events":events}),
                1,
                "redirect-result",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap()
            .netlog_evidence
            .unwrap();
            let page = evidence.events(
                &NetlogEventQuery {
                    group_sources: true,
                    ..Default::default()
                },
                |_| true,
            );
            let info = serde_json::to_value(&page.events[0]).unwrap()["sourceInfo"].clone();
            assert_eq!(info["hops"][0]["status"], 302);
            assert_eq!(info["hops"][1]["status"], json!(status));
            assert_eq!(info["outcome"], json!(status.map(|n| format!("HTTP {n}"))));
            if status.is_none() {
                assert_eq!(info["failure"], "-105");
            }
        }
    }

    #[test]
    fn netlog_bodyless_responses_ignore_unexpected_filtered_chunks() {
        for (method, status) in [("HEAD", 200), ("GET", 204), ("GET", 205), ("GET", 304)] {
            let request =
                |kind, phase, time, params| event(1, "URL_REQUEST", kind, phase, time, params);
            let events = [
                request(
                    "URL_REQUEST_START_JOB",
                    "PHASE_BEGIN",
                    1,
                    json!({"url":"https://example.invalid/","method":method}),
                ),
                request(
                    "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                    "PHASE_NONE",
                    2,
                    json!({"headers":[format!("HTTP/1.1 {status} Test")]}),
                ),
                request(
                    "URL_REQUEST_JOB_FILTERED_BYTES_READ",
                    "PHASE_NONE",
                    3,
                    json!({"byte_count":3,"bytes":"YWJj"}),
                ),
                request(
                    "URL_REQUEST_JOB_FILTERED_BYTES_READ",
                    "PHASE_NONE",
                    4,
                    json!({"byte_count":4,"bytes":"YWJj"}),
                ),
                request(
                    "URL_REQUEST_JOB_BYTES_READ",
                    "PHASE_NONE",
                    5,
                    json!({"byte_count":7}),
                ),
                request("REQUEST_ALIVE", "PHASE_END", 6, Value::Null),
            ];
            let imported = super::super::import_fixture(
                &json!({"constants":{},"events":events}),
                1,
                "bodyless",
                &AtomicBool::new(false),
                &|_, _| {},
                false,
            )
            .unwrap();
            let response = imported
                .bodies
                .iter()
                .find(|body| {
                    body.boundary == transmog_core::observe::ExchangeBoundary::ClientResponse
                })
                .unwrap();
            assert!(response.complete);
            assert_eq!(response.source.length(), Some(0));
            assert_eq!(response.observed, 0);
            let entry = imported.entries.values().next().unwrap();
            assert_eq!(entry.timings["NetLog response body"], "No body expected");
            assert_eq!(entry.timings["NetLog filtered bytes"], "7");
            assert!(!entry.diagnostics[0].contains("recovered"));
        }
    }

    #[test]
    fn netlog_index_budget_counts_duplicated_request_and_transport_metadata() {
        let endpoint = "p".repeat(64 * 1024);
        let path = "r".repeat(8 * 1024);
        let mut events = vec![event(
            3,
            "SOCKET",
            "TCP_CONNECT",
            "PHASE_END",
            1,
            json!({"remote_address": endpoint}),
        )];
        for id in 1..=2 {
            events.push(event(
                id,
                "URL_REQUEST",
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                2,
                json!({"url": format!("https://example.invalid/{path}")}),
            ));
            events.push(event(
                id,
                "URL_REQUEST",
                "SOCKET_POOL_BOUND_TO_SOCKET",
                "PHASE_NONE",
                3,
                json!({"source_dependency":{"id":3,"type":"SOCKET"}}),
            ));
        }
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            1,
            "metadata-budget",
            &AtomicBool::new(false),
            &|_, _| {},
            false,
        )
        .unwrap();
        assert_eq!(imported.sessions.len(), 2);
        for session in &imported.sessions {
            assert_eq!(
                session.performance.transports[0].peer.as_deref(),
                Some(endpoint.as_str())
            );
        }
        assert!(imported.index_bytes >= 2 * endpoint.len() + 4 * path.len());
    }

    #[test]
    fn netlog_records_explicit_cookie_inclusion_without_saving_cookie_identifiers() {
        let cookie = |operation, status, time| {
            event(
                1,
                "URL_REQUEST",
                "COOKIE_INCLUSION_STATUS",
                "PHASE_NONE",
                time,
                json!({"operation": operation, "status": status, "name": "private-name"}),
            )
        };
        let document = json!({"constants": {}, "events": [
            event(1, "URL_REQUEST", "URL_REQUEST_START_JOB", "PHASE_BEGIN", 1,
                json!({"url": "https://example.invalid/"})),
            cookie("send", "INCLUDE, DO_NOT_WARN, NO_EXEMPTION", 2),
            cookie("send", "INCLUDE, DO_NOT_WARN, NO_EXEMPTION", 3),
            cookie("store", "INCLUDE, DO_NOT_WARN, NO_EXEMPTION", 4),
            cookie("store", "DO_NOT_WARN, NO_EXEMPTION", 5),
        ]});
        let imported = super::super::import_fixture(
            &document,
            1,
            "cookie-decisions",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let summary = &imported.context["netlog"]["requests"]["1:1"];
        assert_eq!(
            summary["cookies"],
            json!([
                {"eventIndex": 1, "operation": "send", "included": true, "reasons": []},
                {"eventIndex": 3, "operation": "store", "included": true, "reasons": []},
            ])
        );
        assert!(!summary.to_string().contains("private-name"));
        let evidence = imported.netlog_evidence.unwrap();
        let saved = evidence
            .saved_observations(&["1:1".to_owned()].into())
            .unwrap();
        assert_eq!(&saved["1:1"], summary);
        let page = evidence.events(
            &NetlogEventQuery {
                records: vec![1],
                ..Default::default()
            },
            |_| true,
        );
        assert!(
            page.events[0]
                .fields
                .iter()
                .any(|field| { field.label == "Cookie decision" && field.value == "Included" })
        );
    }

    fn repeated_cookies() -> [Vec<u8>; 2] {
        let mut lines = include_str!("../tests/fixtures/browser/placeholder.jsonl")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        lines[0]["constants"]["clientInfo"] = json!({"name":"Example Browser","os_type":"Windows","command_line":r#""C:\Program Files\Example Browser\example.exe" --profile-directory=Private"#});
        let cookie = lines[0]["constants"]["logEventTypes"]["COOKIE_INCLUSION_STATUS"].clone();
        let mut row = lines[102]["event"].clone();
        assert_eq!(row["source"]["id"], 27);
        row["type"] = cookie;
        lines.splice(
            103..103,
            (0..60).map(|n| {
                let status = match n {
                    55..=58 => "EXCLUDE_SAMESITE_LAX, DO_NOT_WARN, NO_EXEMPTION",
                    59 => "INCLUDE, WARN_SAMESITE_UNSPECIFIED_CROSS_SITE_CONTEXT, NO_EXEMPTION",
                    _ => "INCLUDE, DO_NOT_WARN, NO_EXEMPTION",
                };
                row["params"] = json!({"operation":"send","status":status,"name":"hidden_name"});
                json!({"type":"event","event":row})
            }),
        );
        let events = lines
            .iter()
            .filter_map(|line| line.get("event"))
            .collect::<Vec<_>>();
        let document = json!({"constants":lines[0]["constants"],"events":events});
        [
            serde_json::to_vec(&document).unwrap(),
            lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes(),
        ]
    }

    #[test]
    fn netlog_window_cache_charges_queries_once_and_releases_on_suspend() {
        let events: Vec<_> = (0..256)
            .map(|tick| event(1, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", tick, json!({})))
            .collect();
        let document = json!({"constants":{}, "events":events});
        for disk in [false, true] {
            let imported = super::super::import_fixture(
                &document,
                1,
                "cache-charge",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap();
            let evidence = imported.netlog_evidence.unwrap();
            let query =
                |options| evidence.events(&serde_json::from_value(options).unwrap(), |_| true);
            let before = evidence.retained_memory_bytes();
            query(json!({"window":{}, "chronological":true}));
            let loaded = evidence.retained_memory_bytes();
            assert!(loaded >= before + 256 * size_of::<usize>() as u64);
            query(json!({"window":{"start":100}, "chronological":true, "limit":10}));
            assert_eq!(evidence.retained_memory_bytes(), loaded);
            query(json!({"window":{}, "search":"x".repeat(8192)}));
            assert!(evidence.retained_memory_bytes() >= loaded + 8192);
            evidence.suspend(true);
            assert_eq!(evidence.retained_memory_bytes(), before);
            evidence.suspend(false);
            assert_eq!(
                query(json!({"window":{}, "chronological":true})).matched,
                Some(256)
            );
            assert_eq!(evidence.retained_memory_bytes(), loaded);

            // Equal-sized queries with no final hits should retain the same
            // memory, even when one matched every row before its second term.
            let empty = |term: &str| {
                evidence.suspend(true);
                evidence.suspend(false);
                let page = query(json!({"window":{"terms":["missing"]}, "search":term}));
                assert_eq!(page.matched, Some(0));
                evidence.retained_memory_bytes()
            };
            assert_eq!(empty("SOCKET_ALIVE"), empty("NOT_AN_EVENT"));
        }
    }

    #[test]
    fn netlog_socket_peaks_include_complete_spans_and_clip_to_zoom() {
        let lifetime = |id: &str, start, duration| {
            json!({
                "cat":"netlog","pid":5,"id":id,"name":"SOCKET_ALIVE","ph":"X",
                "ts":start,"dur":duration,"args":{"source_type":"SOCKET","params":{}}
            })
        };
        let document = json!({"traceEvents":[
            lifetime("0x1", 1000, 5000),
            lifetime("0x2", 2000, 2000),
            lifetime("0x3", 4000, 1000),
            lifetime("0x4", 3000, 0),
            lifetime("0x5", 6000, 0)
        ]});
        for disk in [false, true] {
            let imported = super::super::import_fixture(
                &document,
                1,
                "socket-peak",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap();
            let summary = &imported.context["netlog"];
            let bins = &summary["activity"];
            assert_eq!(summary["eventCount"], 5);
            assert_eq!(bins["1"][9], 1);
            assert_eq!(bins["2"][9], 2);
            assert_eq!(bins["3"][9], 2);
            assert_eq!(bins["4"][9], 2);
            assert_eq!(bins["5"][9], 1);
            assert_eq!(bins["6"][9], 0);

            let evidence = imported.netlog_evidence.unwrap();
            let zoom = evidence
                .events(
                    &NetlogEventQuery {
                        timeline_only: true,
                        start_ms: Some(3.0),
                        end_ms: Some(6.1),
                        ..Default::default()
                    },
                    |_| true,
                )
                .activity
                .unwrap();
            assert_eq!(zoom.bins[&3][9], 2);
            assert_eq!(zoom.bins[&4][9], 2);
            assert_eq!(zoom.bins[&5][9], 1);
            assert_eq!(zoom.bins[&6][9], 0);
        }
    }

    #[test]
    fn netlog_socket_peaks_exclude_lifetimes_before_fractional_capture_start() {
        let socket = |id, phase, time| {
            let mut row = event(id, "SOCKET", "SOCKET_ALIVE", phase, 0, json!({}));
            row["time"] = json!(time);
            row
        };
        let imported = super::super::import_fixture(
            &json!({"constants":{}, "events":[
                socket(1,"PHASE_NONE",1.75),
                socket(2,"PHASE_BEGIN",1.25), socket(2,"PHASE_END",1.70),
                socket(3,"PHASE_BEGIN",1.60), socket(3,"PHASE_END",2.25)
            ]}),
            1,
            "socket-origin",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let summary = &imported.context["netlog"];
        assert_eq!(summary["captureStartMs"], 1.75);
        assert_eq!(summary["activity"]["1"][9], 1);
        assert_eq!(summary["activity"]["2"][9], 1);
    }

    #[test]
    fn netlog_socket_peaks_respect_both_bounds_of_partial_bins() {
        let socket = |id, phase, time| event(id, "SOCKET", "SOCKET_ALIVE", phase, time, json!({}));
        let document = json!({"constants":{}, "events":[
            socket(1,"PHASE_BEGIN",0), socket(1,"PHASE_END",1),
            socket(2,"PHASE_BEGIN",1), socket(3,"PHASE_NONE",2),
            socket(2,"PHASE_END",3), socket(4,"PHASE_NONE",52),
            socket(5,"PHASE_BEGIN",53), socket(5,"PHASE_END",54)
        ]});
        let imported = super::super::import_fixture(
            &document,
            1,
            "socket-bounds",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        assert_eq!(imported.context["netlog"]["activity"]["0"][9], 1);
        let evidence = imported.netlog_evidence.unwrap();
        let zoom = evidence
            .events(
                &NetlogEventQuery {
                    timeline_only: true,
                    start_ms: Some(2.0),
                    end_ms: Some(53.0),
                    ..Default::default()
                },
                |_| true,
            )
            .activity
            .unwrap();
        assert_eq!(zoom.width, 2);
        assert_eq!(zoom.bins[&2][9], 1);
        assert_eq!(zoom.bins[&52][9], 0);
    }

    #[test]
    fn netlog_windows_keep_request_and_search_identity_across_storage_formats() {
        let canceled = AtomicBool::default();
        for input in repeated_cookies() {
            for records in [disk::Records::memory(), disk::Records::disk().unwrap()] {
                let decoded =
                    crate::traces::json::decode_netlog(input.as_slice(), &canceled, Some(records))
                        .unwrap();
                let imported = super::super::import(
                    decoded.records.unwrap(),
                    &decoded.document,
                    1,
                    "cookies",
                    &canceled,
                    &|_, _| {},
                )
                .unwrap();
                let browser = imported.context["netlog"]["browser"].to_string();
                assert!(browser.contains("example.exe") && !browser.contains("Private"));
                let evidence = imported.netlog_evidence.unwrap();
                let query = |q| {
                    serde_json::to_value(
                        evidence.events(&serde_json::from_value(q).unwrap(), |_| true),
                    )
                    .unwrap()
                };
                let direct = query(
                    json!({"window":{"fold":true,"direct":true},"chronological":true,"originalRequestId":"27:1"}),
                );
                assert_eq!(direct["matched"], 109);
                assert_eq!(direct["window"]["request"]["related"], 43);
                let jumps = &direct["window"]["request"]["jumps"];
                assert!(jumps.to_string().contains("Response headers"));
                assert!(jumps.to_string().contains("Request headers"));
                assert!(
                    direct["events"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|e| e["sourceId"] == 27)
                );
                let detail = direct["window"]["details"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| {
                        r["group"]
                            .as_str()
                            .is_some_and(|s| s.starts_with("Send cookies"))
                    })
                    .unwrap();
                assert!(
                    detail["group"]
                        .as_str()
                        .unwrap()
                        .contains("60 decisions · 56 included · 4 excluded · 1 warning")
                );
                let mut seen = std::collections::BTreeSet::new();
                for start in [0, 50, 100, 150] {
                    let page = query(
                        json!({"window":{"start":start},"chronological":true,"originalRequestId":"27:1","limit":50}),
                    );
                    assert_eq!(page["matched"], 152);
                    for e in page["events"].as_array().unwrap() {
                        assert!(seen.insert(e["index"].as_u64().unwrap()));
                    }
                }
                assert_eq!(seen.len(), 152);
                let history = query(
                    json!({"window":{"fold":true},"chronological":true,"sourceId":"27","focusRecord":157,"limit":9}),
                );
                assert_eq!(history["window"]["revealed"], 102);
                assert_eq!(history["events"][3]["index"], 157);
                let hit = query(
                    json!({"window":{"terms":["style.css"],"exclude":["type:SOCKET"]},"search":"EXCLUDE_SAMESITE","groupSources":true}),
                );
                assert_eq!(hit["events"][0]["index"], 157);
                let warnings = query(json!({"window":{},"search":"WARN_SAMESITE"}));
                assert_eq!(warnings["matched"], 1);
                assert_eq!(warnings["events"][0]["index"], 161);
                for (term, expected) in [("type:URL_REQUEST", 0), ("\"type:URL_REQUEST\"", 1)] {
                    let result =
                        query(json!({"window":{"exclude":[term]},"search":"WARN_SAMESITE"}));
                    assert_eq!(result["matched"], expected, "{term}");
                }
                assert_eq!(
                    query(json!({"window":{},"search":"hidden_name"}))["matched"],
                    0
                );
                assert_eq!(
                    query(
                        json!({"window":{"direct":true},"originalRequestId":"27:1","startMs":1,"endMs":65})
                    )["matched"],
                    0
                );
            }
        }
    }

    #[test]
    fn netlog_windows_merge_sparse_sources_and_bound_tied_intervals() {
        let mut events: Vec<_> = (100..140)
            .map(|id| event(id, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", id, json!({})))
            .collect();
        events.extend([
            event(7, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", 150, json!({})),
            event(8, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", 145, json!({})),
            event(
                7,
                "SOCKET",
                "TCP_CONNECT",
                "PHASE_END",
                155,
                json!({"remote_address":"192.0.2.1:80"}),
            ),
            event(
                8,
                "SOCKET",
                "SOCKET_ALIVE",
                "PHASE_NONE",
                150,
                json!({"source_dependency":{"type":"SOCKET","id":101}}),
            ),
            event(9, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", 155, json!({})),
            event(8, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", 152, json!({})),
            event(10, "SOCKET", "TCP_CONNECT", "PHASE_END", 156, json!({})),
            event(11, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", 160, json!({})),
            event(11, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", 159, json!({})),
        ]);
        events[45].as_object_mut().unwrap().remove("time");
        events[47].as_object_mut().unwrap().remove("time");
        for disk in [false, true] {
            let imported = super::super::import_fixture(
                &json!({"constants":{},"events":events}),
                1,
                "sparse-sources",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap();
            let connections = &imported.context["netlog"]["connections"];
            assert_eq!(connections[0]["sourceId"], 101);
            assert_eq!(connections[1]["supportingRecords"], json!([40, 42]));
            assert_eq!(connections[2]["sourceId"], 8);
            assert_eq!(connections[2]["supportingRecords"], json!([41]));
            assert_eq!(connections[3]["outcome"], "Connected");
            assert_eq!(connections[3]["supportingRecords"], json!([46]));
            assert_eq!(connections.as_array().unwrap().len(), 5);
            let evidence = imported.netlog_evidence.unwrap();
            let indices = |q| {
                evidence
                    .events(&serde_json::from_value(q).unwrap(), |_| true)
                    .events
                    .iter()
                    .map(|row| row.index)
                    .collect::<Vec<_>>()
            };
            for sort in [None, Some("-duration")] {
                assert_eq!(
                    indices(
                        json!({"window":{},"sourceIds":["11"],"groupSources":true,"search":"SOCKET_ALIVE","sourceSort":sort})
                    ),
                    [48]
                );
            }
            assert_eq!(
                indices(json!({"window":{},"compareSources":[7,8,7]})),
                [41, 40, 43, 42, 45]
            );
            assert_eq!(
                indices(json!({"window":{},"sourceId":8,"chronological":true})),
                [41, 43, 45]
            );
            assert_eq!(
                indices(json!({"window":{},"startMs":150,"endMs":155,"chronological":true})),
                [40, 43]
            );
            assert_eq!(
                indices(json!({"window":{},"startMs":155,"endMs":150,"chronological":true})),
                [] as [usize; 0]
            );
        }
    }

    #[test]
    fn netlog_retry_without_recorded_headers_does_not_reuse_discarded_headers() {
        let request =
            |kind, time, params| event(1, "URL_REQUEST", kind, "PHASE_NONE", time, params);
        let document = json!({"constants":{}, "events":[
            request("URL_REQUEST_START_JOB", 1, json!({"url":"https://example.invalid/","method":"POST"})),
            request("HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS", 2, json!({"headers":["X-Try: one"]})),
            request("UPLOAD_DATA_STREAM_READ", 3, json!({"byte_count":5})),
            request("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", 4, json!({"headers":["HTTP/1.1 421 Misdirected Request"]})),
            request("HTTP_TRANSACTION_RESTART_MISDIRECTED_REQUEST", 5, json!({})),
            request("HTTP_TRANSACTION_SEND_REQUEST_HEADERS", 6, json!({"line":"POST / HTTP/1.1"})),
            request("UPLOAD_DATA_STREAM_READ", 7, json!({"byte_count":5})),
            request("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", 8, json!({"headers":["HTTP/1.1 200 OK"]}))
        ]});
        let imported = super::super::import_fixture(
            &document,
            1,
            "retry-missing",
            &AtomicBool::default(),
            &|_, _| {},
            true,
        )
        .unwrap();
        let page = imported.netlog_evidence.unwrap().events(
            &serde_json::from_value(json!({"window":{"direct":true}, "originalRequestId":"1:1"}))
                .unwrap(),
            |_| true,
        );
        assert_eq!(
            serde_json::to_value(page.window).unwrap()["request"]["jumps"],
            json!([["Response headers", 7]])
        );
        let request = &imported.sessions[0].request_heads[0].head;
        assert_eq!(request.headers.fields(), []);
        assert_eq!(request.method, "POST");
        assert!(
            imported
                .entries
                .values()
                .next()
                .unwrap()
                .request_head_gaps
                .headers
        );
        assert_eq!(
            imported.sessions[0]
                .bodies
                .iter()
                .find(|body| body.boundary == super::super::ExchangeBoundary::ClientRequest)
                .unwrap()
                .observed_bytes,
            5
        );
    }

    #[test]
    fn netlog_out_of_order_attempts_pair_by_time_and_keep_record_ids() {
        let socket = |kind, phase, time, params| event(2, "SOCKET", kind, phase, time, params);
        let document = json!({"constants":{}, "events":[
            event(1,"OTHER","OTHER","PHASE_NONE",0,json!({})),
            socket("SOCKET_ALIVE","PHASE_END",10,json!({})),
            socket("TCP_CONNECT_ATTEMPT","PHASE_BEGIN",6,json!({"address":"192.0.2.2:443"})),
            socket("TCP_CONNECT_ATTEMPT","PHASE_END",4,json!({"net_error":-101})),
            socket("TCP_CONNECT_ATTEMPT","PHASE_BEGIN",1,json!({"address":"192.0.2.1:443"})),
            socket("TCP_CONNECT_ATTEMPT","PHASE_END",8,json!({})),
            socket("SOCKET_ALIVE","PHASE_BEGIN",1,json!({})),
            // An already paired lifetime on a reordered source counts once.
            event(3,"SOCKET","SOCKET_ALIVE","PHASE_BEGIN",2,json!({})),
            event(3,"SOCKET","SOCKET_ALIVE","PHASE_END",6,json!({})),
            event(3,"SOCKET","TCP_CONNECT","PHASE_BEGIN",3,json!({})),
            // A missing time leaves the source in file order.
            event(4,"SOCKET","TCP_CONNECT_ATTEMPT","PHASE_BEGIN",5,json!({"address":"192.0.2.4:443"})),
            event(4,"SOCKET","TCP_CONNECT_ATTEMPT","PHASE_END",3,json!({"net_error":-101})),
            {"source":{"id":4,"type":"SOCKET"},"type":"UNTIMED"},
            event(5,"SOCKET","SOCKET_BYTES_SENT","PHASE_NONE",8,json!({"byte_count":1})),
            event(5,"SOCKET","SOCKET_ALIVE","PHASE_BEGIN",7,json!({}))
        ]});
        for disk in [false, true] {
            let imported = super::super::import_fixture(
                &document,
                1,
                "reordered",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap();
            let evidence = imported.netlog_evidence.unwrap();
            let search = |term: &str| {
                evidence.events(
                    &NetlogEventQuery {
                        search: Some(term.into()),
                        failures_only: true,
                        count_matches: true,
                        ..Default::default()
                    },
                    |_| true,
                )
            };
            assert_eq!(search("192.0.2.2").matched, Some(0));
            assert_eq!(search("192.0.2.4").matched, Some(0));
            let found = search("192.0.2.1");
            assert_eq!(found.matched, Some(1));
            assert_eq!(found.events[0].index, 3);
            assert_eq!(found.events[0].duration_ms, Some(3.0));
            let bins = &imported.context["netlog"]["activity"];
            assert_eq!(bins["1"][9], 1);
            assert_eq!(bins["3"][9], 2);
            assert_eq!(bins["9"][9], 1);
            assert_eq!(bins["10"][9], 0);
            let active = evidence.events(
                &serde_json::from_value(json!({
                    "window":{"active":true}, "groupSources":true
                }))
                .unwrap(),
                |_| true,
            );
            assert!(active.events.iter().any(|e| e.source_id == Some(5)));
            assert!(
                !active
                    .events
                    .iter()
                    .any(|e| matches!(e.source_id, Some(2 | 3)))
            );
        }
    }

    #[test]
    fn netlog_jumps_target_the_imported_headers_after_a_retry() {
        let request =
            |kind, time, params| event(1, "URL_REQUEST", kind, "PHASE_NONE", time, params);
        for send in [
            "HTTP_TRANSACTION_SEND_REQUEST_HEADERS",
            "HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS",
            "HTTP_TRANSACTION_HTTP3_SEND_REQUEST_HEADERS",
            "HTTP_TRANSACTION_QUIC_SEND_REQUEST_HEADERS",
        ] {
            let document = json!({"constants":{}, "events":[
                request("URL_REQUEST_START_JOB", 1, json!({"url":"https://example.invalid/","method":"GET"})),
                request("HTTP_TRANSACTION_SEND_TUNNEL_HEADERS", 2, json!({"headers":["Host: proxy.example"]})),
                request("HTTP_TRANSACTION_SEND_REQUEST_HEADERS", 3, json!({"headers":["X-Try: one"]})),
                request("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", 4, json!({"headers":["HTTP/1.1 421 Misdirected Request"]})),
                request("HTTP_TRANSACTION_RESTART_MISDIRECTED_REQUEST", 5, json!({})),
                request(send, 6, json!({"headers":["X-Try: two"]})),
                request("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", 7, json!({"headers":["HTTP/1.1 103 Early Hints"]})),
                request("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", 8, json!({"headers":["HTTP/1.1 200 OK"]})),
                request("FAILED", 9, json!({"net_error":-101}))
            ]});
            let evidence = super::super::import_fixture(
                &document,
                1,
                "retry-jumps",
                &AtomicBool::default(),
                &|_, _| {},
                true,
            )
            .unwrap()
            .netlog_evidence
            .unwrap();
            let jumps = |start, end| {
                let page = evidence.events(
                    &serde_json::from_value(json!({
                        "window":{"direct":true,"fold":true}, "originalRequestId":"1:1",
                        "chronological":true, "startMs":start, "endMs":end, "limit":1
                    }))
                    .unwrap(),
                    |_| true,
                );
                serde_json::to_value(page.window).unwrap()["request"]["jumps"].clone()
            };
            assert_eq!(
                jumps(1, 10),
                json!([
                    ["Request headers", 5],
                    ["Response headers", 7],
                    ["Final failure", 8]
                ]),
                "{send}"
            );
            assert_eq!(jumps(1, 6), json!([]), "{send}");
            assert_eq!(jumps(6, 8), json!([["Request headers", 5]]), "{send}");
        }
    }

    #[test]
    fn netlog_overlapping_streams_keep_their_own_timing_and_failure_fields() {
        let stream = |phase, time, params| {
            event(
                5,
                "HTTP2_SESSION",
                "HTTP2_SESSION_STREAM",
                phase,
                time,
                params,
            )
        };
        let document = json!({"constants":{}, "events":[
            stream("PHASE_BEGIN",1,json!({"stream_id":1,"host":"one.example"})),
            stream("PHASE_BEGIN",3,json!({"stream_id":3,"host":"two.example"})),
            stream("PHASE_END",5,json!({"stream_id":"1","net_error":-101})),
            stream("PHASE_END",9,json!({"stream_id":3})),
            stream("PHASE_BEGIN",10,json!({"stream_id":5})),
            stream("PHASE_END",11,json!({"stream_id":7})),
            stream("PHASE_END",12,json!({"stream_id":5}))
        ]});
        for disk in [false, true] {
            let evidence = super::super::import_fixture(
                &document,
                1,
                "stream-pairs",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap()
            .netlog_evidence
            .unwrap();
            let page = evidence.events(
                &serde_json::from_value(json!({
                    "window":{"fold":true},"sourceId":5,"chronological":true
                }))
                .unwrap(),
                |_| true,
            );
            assert_eq!(page.events.len(), 7);
            assert_eq!(page.events[2].duration_ms, Some(4.0));
            assert_eq!(page.events[3].duration_ms, Some(6.0));
            assert_eq!(page.events[5].duration_ms, None);
            assert_eq!(page.events[6].duration_ms, Some(2.0));
            for (host, expected) in [("one.example", 1), ("two.example", 0)] {
                let page = evidence.events(
                    &serde_json::from_value(json!({
                        "window":{}, "search":host,"failuresOnly":true
                    }))
                    .unwrap(),
                    |_| true,
                );
                assert_eq!(page.matched, Some(expected));
            }
        }
    }

    #[test]
    fn netlog_racing_attempts_do_not_guess_a_failed_endpoint() {
        let attempt =
            |phase, time, params| event(6, "SOCKET", "TCP_CONNECT_ATTEMPT", phase, time, params);
        let document = json!({"constants":{}, "events":[
            attempt("PHASE_BEGIN",1,json!({"address":"192.0.2.1:443"})),
            attempt("PHASE_BEGIN",2,json!({"address":"192.0.2.2:443"})),
            attempt("PHASE_END",3,json!({"net_error":-118})),
            attempt("PHASE_END",5,json!({})),
            attempt("PHASE_BEGIN",6,json!({"address":"192.0.2.3:443"})),
            attempt("PHASE_END",9,json!({"net_error":-101}))
        ]});
        let evidence = super::super::import_fixture(
            &document,
            1,
            "racing-attempts",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap()
        .netlog_evidence
        .unwrap();
        let page = evidence.events(&NetlogEventQuery::default(), |_| true);
        for row in [&page.events[2], &page.events[3]] {
            assert_eq!(row.duration_ms, None);
            assert!(
                !row.fields
                    .iter()
                    .any(|field| field.label == "Attempt address")
            );
        }
        assert_eq!(page.events[5].duration_ms, Some(3.0));
        assert!(
            page.events[5]
                .fields
                .iter()
                .any(|field| field.value == "192.0.2.3:443")
        );
        let filtered = evidence.events(
            &serde_json::from_value(json!({
                "window":{}, "search":"192.0.2.2","failuresOnly":true
            }))
            .unwrap(),
            |_| true,
        );
        assert_eq!(filtered.matched, Some(0));
    }

    #[test]
    fn netlog_quic_stream_zero_stays_out_of_related_request_setup() {
        let document = json!({"constants":{}, "events":[
            event(5,"QUIC_SESSION","QUIC_SESSION","PHASE_BEGIN",1,json!({})),
            event(5,"QUIC_SESSION","QUIC_SESSION_STREAM_FRAME_RECEIVED","PHASE_NONE",2,json!({"quic_stream_id":0,"host":"other-stream.example"})),
            event(1,"URL_REQUEST","URL_REQUEST_START_JOB","PHASE_BEGIN",3,json!({"url":"https://example.invalid","source_dependency":{"id":5,"type":"QUIC_SESSION"}})),
            event(1,"URL_REQUEST","HTTP_TRANSACTION_READ_RESPONSE_HEADERS","PHASE_NONE",4,json!({"headers":["HTTP/1.1 200 OK"]}))
        ]});
        let evidence = super::super::import_fixture(
            &document,
            1,
            "quic-stream",
            &AtomicBool::default(),
            &|_, _| {},
            true,
        )
        .unwrap()
        .netlog_evidence
        .unwrap();
        let page = evidence.events(
            &serde_json::from_value(json!({
                "window":{}, "originalRequestId":"1:1"
            }))
            .unwrap(),
            |_| true,
        );
        assert_eq!(
            page.events.iter().map(|e| e.index).collect::<Vec<_>>(),
            [0, 2, 3]
        );
        let unrelated = evidence.events(
            &serde_json::from_value(json!({
                "window":{}, "originalRequestId":"1:1", "search":"other-stream.example"
            }))
            .unwrap(),
            |_| true,
        );
        assert_eq!(unrelated.matched, Some(0));
        let stream = evidence.events(
            &serde_json::from_value(json!({
                "window":{}, "search":"other-stream.example"
            }))
            .unwrap(),
            |_| true,
        );
        assert_eq!(stream.matched, Some(1));
        assert_eq!(stream.events[0].index, 1);
        let page = evidence.events(&NetlogEventQuery::default(), |_| true);
        assert!(
            !page.events[0]
                .fields
                .iter()
                .any(|field| field.value == "other-stream.example")
        );
        assert!(page.events[1].requests.is_empty());
        assert!(
            page.events[1]
                .fields
                .iter()
                .any(|f| f.label == "Stream ID" && f.value == "0")
        );
    }

    #[test]
    fn netlog_group_repeats_accepts_missing_phases_but_preserves_unknown_phases() {
        let cookie = json!({"source":{"id":1,"type":"URL_REQUEST"},"type":"COOKIE_INCLUSION_STATUS",
            "params":{"operation":"send","status":"INCLUDE"}});
        let mut unknown = cookie.clone();
        unknown["phase"] = json!("UNKNOWN_PHASE");
        let transfer = json!({"source":{"id":2,"type":"SOCKET"},"type":"SOCKET_BYTES_RECEIVED",
            "params":{"byte_count":u64::MAX}});
        let document =
            json!({"constants":{},"events":[cookie, cookie, unknown, unknown, transfer, transfer]});
        let imported = super::super::import_fixture(
            &document,
            1,
            "implicit-phase",
            &AtomicBool::default(),
            &|_, _| {},
            true,
        )
        .unwrap();
        let page = imported.netlog_evidence.unwrap().events(
            &serde_json::from_value(json!({"window":{"fold":true},"chronological":true})).unwrap(),
            |_| true,
        );
        let window = serde_json::to_value(page.window).unwrap();
        assert_eq!(window["rows"], 4);
        assert_eq!(
            window["details"][3]["group"],
            "SOCKET_BYTES_RECEIVED · 2 transfers · 36893488147419103230 bytes"
        );
        assert_eq!(
            window["details"][0]["group"],
            "Send cookies · 2 decisions · 2 included · 0 excluded"
        );
        assert_eq!(page.events[1].phase, "UNKNOWN_PHASE");
    }

    #[test]
    fn netlog_transfer_runs_keep_protocol_layers_and_directions_separate() {
        let kinds = [
            ("SOCKET", "SOCKET_BYTES_RECEIVED"),
            ("SOCKET", "SSL_SOCKET_BYTES_RECEIVED"),
            ("SOCKET", "SSL_SOCKET_BYTES_SENT"),
            ("URL_REQUEST", "URL_REQUEST_JOB_BYTES_READ"),
            ("URL_REQUEST", "URL_REQUEST_JOB_FILTERED_BYTES_READ"),
        ];
        let mut events = Vec::new();
        for (source, kind) in kinds {
            for count in [7, 9] {
                let id = if source == "SOCKET" { 1 } else { 2 };
                events.push(event(
                    id,
                    source,
                    kind,
                    "PHASE_NONE",
                    0,
                    json!({"byte_count":count}),
                ));
            }
        }
        let imported = super::super::import_fixture(
            &json!({"constants":{}, "events":events}),
            1,
            "byte-layers",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let page = imported.netlog_evidence.unwrap().events(
            &serde_json::from_value(json!({"window":{"fold":true},"chronological":true})).unwrap(),
            |_| true,
        );
        let window = serde_json::to_value(page.window).unwrap();
        assert_eq!(window["rows"], kinds.len());
        for (index, (_, kind)) in kinds.iter().enumerate() {
            assert_eq!(
                window["details"][index]["group"],
                format!("{kind} · 2 transfers · 16 bytes")
            );
        }
    }

    #[test]
    fn netlog_windows_keep_unpaired_and_intervening_records() {
        let socket = |kind, phase, tick, params| event(1, "SOCKET", kind, phase, tick, params);
        let document = json!({"constants":{},"events":[
            socket("SOCKET_ALIVE","PHASE_BEGIN",1,json!({})),
            socket("TCP_CONNECT","PHASE_BEGIN",2,json!({})),
            socket("TCP_CONNECT","PHASE_END",4,json!({})),
            socket("SOCKET_BYTES_SENT","PHASE_NONE",4,json!({"byte_count":1})),
            socket("SOCKET_BYTES_SENT","PHASE_NONE",4,json!({"byte_count":2})),
            socket("SOCKET_BYTES_SENT","PHASE_NONE",4,json!({"byte_count":3,"stream_id":2})),
            socket("SOCKET_BYTES_SENT","PHASE_NONE",5,json!({"byte_count":4})),
            socket("SOCKET_BYTES_RECEIVED","PHASE_NONE",6,json!({"byte_count":1})),
            socket("SOCKET_BYTES_SENT","PHASE_NONE",7,json!({"byte_count":5})),
            socket("SOCKET_ALIVE","PHASE_END",8,json!({})),
            event(2,"SOCKET","SOCKET_ALIVE","PHASE_BEGIN",9,json!({}))
        ]});
        let imported = super::super::import_fixture(
            &document,
            1,
            "folding",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let evidence = imported.netlog_evidence.unwrap();
        let query = |q| {
            serde_json::to_value(evidence.events(&serde_json::from_value(q).unwrap(), |_| true))
                .unwrap()
        };
        let page = query(json!({"window":{"fold":true},"sourceId":"1","chronological":true}));
        assert_eq!(page["window"]["rows"], 8);
        assert_eq!(page["window"]["details"][1]["group"], "TCP_CONNECT · 2 ms");
        assert_eq!(
            page["window"]["details"][2]["group"],
            "SOCKET_BYTES_SENT · 2 transfers · 3 bytes"
        );
        assert_eq!(page["window"]["details"][2]["depth"], 1);
        // Two expanded groups, reverse click order, and a read straddling both.
        let expanded = query(
            json!({"window":{"fold":true,"expanded":[3,1,3],"start":2},"sourceId":"1","chronological":true,"limit":4}),
        );
        assert_eq!(expanded["window"]["rows"], 10);
        for (i, event) in expanded["events"].as_array().unwrap().iter().enumerate() {
            assert_eq!(event["index"], i + 2);
        }
        let focused = query(
            json!({"window":{"fold":true,"expanded":[1]},"sourceId":"1","chronological":true,"focusRecord":4,"limit":3}),
        );
        assert_eq!(focused["window"]["revealed"], 3);
        assert_eq!(focused["window"]["focus"], 4);
        assert_eq!(focused["events"][1]["index"], 4);
        let collapsed = query(
            json!({"window":{"fold":true},"sourceId":"1","chronological":true,"focusRecord":5,"limit":3}),
        );
        assert_eq!(collapsed["window"]["rows"], 8);
        assert_eq!(collapsed["window"]["focus"], 3);
        let active =
            query(json!({"window":{"active":true},"groupSources":true,"sourceSort":"-active"}));
        assert_eq!(active["matched"], 1);
        assert_eq!(active["events"][0]["index"], 10);
        let sent = query(json!({"window":{"fold":true},"search":"SOCKET_BYTES_SENT"}));
        assert_eq!(sent["window"]["rows"], 4);
    }
    #[test]
    fn netlog_routine_http_outcomes_cannot_displace_late_cookie_decisions() {
        let mut events = Vec::new();
        for id in 1..=6000 {
            events.push(event(
                id,
                "URL_REQUEST",
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                1,
                json!({"url":"https://example.invalid/"}),
            ));
            events.push(event(
                id,
                "URL_REQUEST",
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "PHASE_NONE",
                2,
                json!({"headers":["HTTP/1.1 200 OK"]}),
            ));
            if id >= 5999 {
                events.push(event(
                    id,
                    "URL_REQUEST",
                    "COOKIE_INCLUSION_STATUS",
                    "PHASE_NONE",
                    2,
                    json!({"operation":"send","status":"INCLUDE, DO_NOT_WARN, NO_EXEMPTION"}),
                ));
            }
        }
        events.push(event(
            6000,
            "URL_REQUEST",
            "COOKIE_INCLUSION_STATUS",
            "PHASE_NONE",
            3,
            json!({"operation":"send","status":"EXCLUDE_SECURE_ONLY"}),
        ));
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            1,
            "budget",
            &AtomicBool::new(false),
            &|_, _| {},
            false,
        )
        .unwrap();
        let summary = &imported.context["netlog"];
        let included_cookie = &summary["requests"]["5999:1"];
        assert_eq!(included_cookie["cookies"][0]["included"], true);
        let late = &summary["requests"]["6000:1"];
        assert_eq!(
            late["cookies"][1]["reasons"],
            json!(["EXCLUDE_SECURE_ONLY"])
        );
        assert_eq!(summary["requests"]["1:1"]["outcome"]["status"], 200);
        assert!(summary["requests"]["5998:1"].is_null());
        assert_eq!(summary["requestEvidenceLimited"], true);

        let included = (1..=6000).map(|id| format!("{id}:1")).collect();
        let rows = imported
            .netlog_evidence
            .unwrap()
            .saved_observations(&included)
            .unwrap();
        assert_eq!(&rows["5999:1"], included_cookie);
        assert_eq!(&rows["6000:1"], late);
        assert_eq!(rows["1:1"]["outcome"]["status"], 200);
        assert!(rows.contains_key("5998:1"));
    }

    #[test]
    fn netlog_search_cancels_while_resolving_request_matches() {
        let events: Vec<_> = (1..=2)
            .map(|id| {
                event(
                    id,
                    "URL_REQUEST",
                    "URL_REQUEST_START_JOB",
                    "PHASE_BEGIN",
                    1,
                    json!({"url":"https://example.invalid/"}),
                )
            })
            .collect();
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            1,
            "cancel-search",
            &AtomicBool::new(false),
            &|_, _| {},
            false,
        )
        .unwrap();
        let canceled = std::sync::Arc::new(AtomicBool::new(false));
        let resolved = std::cell::Cell::new(0);
        let result = imported.netlog_evidence.unwrap().search(
            &NetlogEventQuery {
                search: Some("0000".into()),
                ..NetlogEventQuery::default()
            },
            &canceled,
            |_| {
                resolved.set(resolved.get() + 1);
                canceled.store(true, std::sync::atomic::Ordering::Release);
                true
            },
        );
        assert!(result.is_err());
        assert_eq!(resolved.get(), 1);
    }

    #[test]
    fn netlog_keeps_http_events_without_a_reconstructable_request() {
        let document = json!({"constants": {}, "events": [
            event(1, "SOCKET", "TCP_CONNECT_ATTEMPT", "PHASE_END", 1, json!({"net_error": -118})),
            event(2, "URL_REQUEST", "HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "PHASE_NONE", 2,
                json!({"headers": ["HTTP/1.1 200 OK"]})),
        ]});
        let imported = super::super::import_fixture(
            &document,
            2,
            "fixture",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        assert!(imported.sessions.is_empty());
        assert_eq!(imported.context["netlog"]["requestCount"], 0);
        assert_eq!(imported.context["netlog"]["failedEventCount"], 1);
        let page = imported.netlog_evidence.unwrap().events(
            &NetlogEventQuery {
                search: Some("HTTP_TRANSACTION_READ_RESPONSE_HEADERS".into()),
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(page.events.len(), 1);
        let response = &page.events[0];
        assert_eq!(response.index, 1);
        assert!(response.requests.is_empty());
        assert!(
            response
                .fields
                .iter()
                .any(|field| field.label == "HTTP status" && field.value == "200")
        );
    }

    #[test]
    fn netlog_pending_connections_need_a_terminal_result() {
        let connect =
            |id, time, params| event(id, "SOCKET", "TCP_CONNECT", "PHASE_END", time, params);
        let pending = |id| {
            connect(
                id,
                1,
                json!({"net_error":-1,"remote_address":"192.0.2.1:443"}),
            )
        };
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":[
                pending(1), pending(2), pending(3),
                connect(2, 2, json!({})), connect(3, 3, json!({"net_error":-118}))
            ]}),
            3,
            "pending-connection",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let summary = &imported.context["netlog"]["connections"];
        let page = imported.netlog_evidence.unwrap().events(
            &NetlogEventQuery {
                group_sources: true,
                ..Default::default()
            },
            |_| true,
        );
        let rows = serde_json::to_value(page.events).unwrap();
        for (index, expected) in [json!("Pending"), json!("Connected"), Value::Null]
            .into_iter()
            .enumerate()
        {
            assert_eq!(rows[index]["sourceInfo"]["outcome"], expected);
            assert_eq!(summary[index]["outcome"], expected);
        }
        assert_eq!(rows[2]["sourceInfo"]["failure"], "-118");
        assert_eq!(summary[1]["supportingRecords"], json!([1, 3]));
        assert_eq!(summary[2]["supportingRecords"], json!([2, 4]));
    }

    #[test]
    fn netlog_failure_reasons_survive_success_and_pending_network_results() {
        let events = [
            event(
                1,
                "DNS_TRANSACTION",
                "DNS_TRANSACTION_RESPONSE",
                "PHASE_NONE",
                1,
                json!({"hostname":"missing.example","net_error":0,"rcode":3}),
            ),
            event(
                2,
                "SOCKET",
                "TCP_CONNECT_ATTEMPT",
                "PHASE_END",
                2,
                json!({"net_error":-1,"os_error":10060}),
            ),
            event(
                3,
                "SOCKET",
                "SSL_HANDSHAKE_ERROR",
                "PHASE_NONE",
                3,
                json!({"remote_address":"192.0.2.1:443"}),
            ),
            event(
                4,
                "HOST_RESOLVER_MANAGER_JOB",
                "HOST_RESOLVER_DNS_TASK_TIMEOUT",
                "PHASE_NONE",
                4,
                json!({}),
            ),
        ];
        let capture = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            1,
            "failure-reasons",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let evidence = capture.netlog_evidence.unwrap();
        let page = evidence.events(
            &NetlogEventQuery {
                failures_only: true,
                group_sources: true,
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(page.total, 4);
        let rows = serde_json::to_value(&page.events).unwrap();
        assert_eq!(rows[0]["sourceInfo"]["failure"], "NXDOMAIN");
        assert_eq!(
            rows[1]["sourceInfo"]["failure"],
            "Attempt failed (OS error 10060)"
        );
        assert_eq!(rows[2]["sourceInfo"]["failure"], "TLS handshake failed");
        assert_eq!(rows[3]["sourceInfo"]["failure"], "DNS lookup timed out");
        assert_eq!(rows[0]["fields"][0]["label"], "Network result");
        assert_eq!(rows[0]["fields"][0]["value"], "0");
    }

    #[test]
    fn source_counts_exclude_unrecorded_dependencies_and_preserve_mixed_ids() {
        let events = [
            event(
                11,
                "SOCKET",
                "SOCKET_ALIVE",
                "PHASE_BEGIN",
                1,
                json!({"source_dependency":{"id":99,"type":"TCP_CONNECT_JOB"}}),
            ),
            event(12, "SOCKET", "SOCKET_ALIVE", "PHASE_BEGIN", 2, json!({})),
            event(13, "SOCKET", "SOCKET_ALIVE", "PHASE_BEGIN", 3, json!({})),
            event(
                13,
                "DNS_TRANSACTION",
                "DNS_TRANSACTION",
                "PHASE_BEGIN",
                4,
                json!({}),
            ),
        ];
        let capture = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            3,
            "counts",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let evidence = capture.netlog_evidence.unwrap();
        let mut query = NetlogEventQuery {
            limit: Some(1),
            group_sources: true,
            count_matches: true,
            ..Default::default()
        };
        assert_eq!(evidence.events(&query, |_| true).matched, Some(3));
        query.source_types = vec!["SOCKET".into()];
        assert_eq!(evidence.events(&query, |_| true).matched, Some(3));
        query.source_types = vec!["dns_transaction".into()];
        let page = evidence.events(&query, |_| true);
        assert_eq!(page.matched, Some(1));
        assert_eq!(page.events[0].index, 3);
        query.source_ids = vec!["99".into()];
        assert_eq!(evidence.events(&query, |_| true).matched, Some(0));
    }

    #[test]
    fn netlog_comparison_keeps_mixed_source_timestamps_across_storage_modes() {
        let socket = |id, time| event(id, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", time, json!({}));
        let mut untimed = socket(31, 0);
        untimed.as_object_mut().unwrap().remove("time");
        let document = json!({"constants": {}, "events": [
            socket(31, 8), socket(32, 10), untimed, socket(31, 3), socket(32, 3), socket(32, 1)
        ]});
        let input = serde_json::to_vec(&document).unwrap();
        let canceled = AtomicBool::default();
        for records in [disk::Records::memory(), disk::Records::disk().unwrap()] {
            let decoded =
                crate::traces::json::decode_netlog(input.as_slice(), &canceled, Some(records))
                    .unwrap();
            let imported = super::super::import(
                decoded.records.unwrap(),
                &decoded.document,
                1,
                "mixed-comparison",
                &canceled,
                &|_, _| {},
            )
            .unwrap();
            let evidence = imported.netlog_evidence.unwrap();
            // Source order still uses the first record of the mixed source
            // and the earliest timestamp of the fully timed source.
            let grouped = evidence.events(
                &NetlogEventQuery {
                    group_sources: true,
                    ..Default::default()
                },
                |_| true,
            );
            assert!(grouped.events.iter().map(|row| row.index).eq([0, 5]));
            let chronological = NetlogEventQuery {
                chronological: true,
                count_matches: true,
                limit: Some(2),
                ..Default::default()
            };
            assert_linked_pages(&evidence, &chronological);
            for scope in [
                chronological,
                NetlogEventQuery {
                    compare_sources: vec![31, 32],
                    limit: Some(2),
                    ..Default::default()
                },
            ] {
                let page = |after, before| {
                    let result = evidence.events(
                        &NetlogEventQuery {
                            after,
                            before,
                            ..scope.clone()
                        },
                        |_| true,
                    );
                    let indices = result
                        .events
                        .iter()
                        .map(|row| row.index)
                        .collect::<Vec<_>>();
                    (indices, result.previous_cursor, result.next_cursor)
                };
                let first = page(None, None);
                assert_eq!(first, (vec![5, 3], None, Some(3)));
                let middle = page(first.2, None);
                assert_eq!(middle, (vec![4, 0], Some(4), Some(0)));
                let last = page(middle.2, None);
                assert_eq!(last, (vec![1, 2], Some(1), None));
                assert_eq!(page(None, last.1), middle);
                assert_eq!(page(None, middle.1), first);
                assert_eq!(page(Some(6), None), (vec![], None, None));
                assert_eq!(page(None, Some(usize::MAX)), (vec![], None, None));
            }
        }
    }

    fn assert_linked_pages(evidence: &NetlogEvidence, chronological: &NetlogEventQuery) {
        let focused = evidence.events(
            &NetlogEventQuery {
                source_id: Some(31),
                focus_record: Some(2),
                ..chronological.clone()
            },
            |_| true,
        );
        assert_eq!(focused.matched, Some(3));
        assert_eq!(focused.previous_cursor, Some(2));
        assert_eq!(focused.events[0].index, 2);
        let previous = evidence.events(
            &NetlogEventQuery {
                source_id: Some(31),
                before: focused.previous_cursor,
                ..chronological.clone()
            },
            |_| true,
        );
        assert!(previous.events.iter().map(|row| row.index).eq([3, 0]));
        assert!(previous.events[0].source_info.is_some());
        assert!(previous.events[1].source_info.is_none());
        assert_eq!(previous.previous_cursor, None);
        assert_eq!(previous.next_cursor, Some(0));
        let linked = evidence.events(
            &NetlogEventQuery {
                linked_sources: vec![31, 32, 31],
                focus_record: Some(4),
                ..chronological.clone()
            },
            |_| true,
        );
        assert_eq!(linked.matched, Some(6));
        assert!(linked.events.iter().map(|row| row.index).eq([4, 0]));
        assert_eq!(linked.previous_cursor, Some(4));
        let context = evidence.events(
            &NetlogEventQuery {
                linked_sources: vec![31, 32],
                focus_record: Some(0),
                limit: Some(8),
                ..chronological.clone()
            },
            |_| true,
        );
        assert!(
            context
                .events
                .iter()
                .map(|row| row.index)
                .eq([3, 4, 0, 1, 2])
        );
        assert_eq!(context.previous_cursor, Some(3));
        let supporting = evidence.events(
            &NetlogEventQuery {
                records: vec![0, 2, 3, 4, 4, 5],
                after: Some(3),
                ..chronological.clone()
            },
            |_| true,
        );
        assert!(supporting.events.iter().map(|row| row.index).eq([4, 0]));
        assert_eq!(supporting.next_cursor, Some(0));
        let range = evidence.events(
            &NetlogEventQuery {
                start_ms: Some(3.0),
                end_ms: Some(8.0),
                linked_sources: vec![31],
                focus_record: Some(0),
                ..chronological.clone()
            },
            |_| true,
        );
        assert_eq!(range.matched, Some(1));
        assert!(range.events.iter().map(|row| row.index).eq([3]));
    }

    #[test]
    fn netlog_comparison_pages_share_one_clock_and_keep_untimed_rows() {
        let large = 9_007_199_254_740_993_u64;
        let mut blank = event(31, "SOCKET", "SOCKET_ALIVE", "PHASE_END", 9, json!({}));
        blank.as_object_mut().unwrap().remove("time");
        let events = vec![
            event(
                large,
                "SOCKET",
                "TCP_CONNECT",
                "PHASE_END",
                7,
                json!({"net_error":-118}),
            ),
            event(31, "SOCKET", "SOCKET_ALIVE", "PHASE_BEGIN", 2, json!({})),
            blank,
            event(
                large,
                "SOCKET",
                "TCP_CONNECT",
                "PHASE_BEGIN",
                2,
                json!({"address":"192.0.2.5:443"}),
            ),
            event(3, "SOCKET", "SOCKET_ALIVE", "PHASE_BEGIN", 1, json!({})),
        ];
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            2,
            "compare",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        assert_eq!(imported.context["netlog"]["captureStartMs"], 7.0);
        assert_eq!(imported.context["netlog"]["captureEndMs"], 7.0);
        let evidence = imported.netlog_evidence.unwrap();
        let mut q: NetlogEventQuery = serde_json::from_value(json!({
            "compareSources":[31,large.to_string(),31],"limit":2
        }))
        .unwrap();
        let indices = |q: &NetlogEventQuery| {
            evidence
                .events(q, |_| true)
                .events
                .into_iter()
                .map(|e| e.index)
                .collect::<Vec<_>>()
        };
        assert_eq!(indices(&q), [1, 3]);
        q.after = Some(3);
        assert_eq!(indices(&q), [0, 2]);
        q.after = None;
        q.before = Some(0);
        assert_eq!(indices(&q), [1, 3]);

        let mut filter = NetlogEventQuery {
            group_sources: true,
            source_types: vec!["socket".into()],
            start_ms: Some(2.0),
            end_ms: Some(7.0),
            count_matches: true,
            limit: Some(1),
            ..Default::default()
        };
        let first = evidence.events(&filter, |_| true);
        assert_eq!(first.matched, Some(2));
        assert_eq!(first.total, 1);
        assert_eq!(first.events[0].source_id, Some(31));
        // Two records with only one timestamp cannot establish a zero duration.
        let info = serde_json::to_value(&first.events[0].source_info).unwrap();
        assert_eq!(info["startMs"], 2.0);
        assert_eq!(info["endMs"], Value::Null);
        filter.after = first.next_cursor;
        let second = evidence.events(&filter, |_| true);
        assert_eq!(second.events[0].index, 3);
        let info = serde_json::to_value(&second.events[0].source_info).unwrap();
        assert_eq!(info["startMs"], 2.0);
        assert_eq!(info["endMs"], 7.0);
        filter.after = None;
        filter.source_ids = vec![large.to_string()];
        filter.failures_only = true;
        assert_eq!(indices(&filter), [] as [usize; 0]);
        filter.end_ms = Some(8.0);
        assert_eq!(indices(&filter), [0]);
        filter.source_types = vec!["SOCK".into()];
        assert_eq!(indices(&filter), [] as [usize; 0]);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn netlog_diagnostics_keep_non_http_evidence_and_bound_explicit_raw_views() {
        let mut events = vec![
            event(
                1,
                "HOST_RESOLVER_MANAGER_JOB",
                "HOST_RESOLVER_MANAGER_REQUEST",
                "PHASE_BEGIN",
                1,
                json!({"host":"https://resolver.example:443","dns_query_type":"A"}),
            ),
            event(
                1,
                "HOST_RESOLVER_MANAGER_JOB",
                "HOST_RESOLVER_MANAGER_REQUEST",
                "PHASE_END",
                2,
                json!({"net_error":-105,"rawField":"private-param"}),
            ),
            event(
                2,
                "SOCKET",
                "TCP_CONNECT",
                "PHASE_END",
                3,
                json!({"local_address":"[::1]:4500","remote_address":"192.0.2.9:443"}),
            ),
            event(2, "SOCKET", "SSL_CONNECT", "PHASE_BEGIN", 4, json!({})),
            event(
                2,
                "SOCKET",
                "SSL_CONNECT",
                "PHASE_END",
                5,
                json!({"version":"TLS 1.3","next_proto":"h2","cipher_suite":4865}),
            ),
            event(
                3,
                "SOCKET",
                "SSL_HANDSHAKE_ERROR",
                "PHASE_NONE",
                6,
                json!({"net_error":-107,"ssl_lib_error":7}),
            ),
        ];
        events.push(event(
            3,
            "SOCKET",
            "SSL_CONNECT",
            "PHASE_END",
            7,
            json!({"net_error":-107}),
        ));
        events.push(event(
            4,
            "NONE",
            "LARGE_RECORD",
            "PHASE_NONE",
            8,
            json!({"large":"✨".repeat(MAX_RAW_EVENT_BYTES)}),
        ));
        let document = json!({
            "constants":{"netError":{"ERR_NAME_NOT_RESOLVED":-105},
                "clientInfo":{"name":"Chromium","version":"123.0.0","os_type":"Windows (x86_64)","command_line":"--private-arg"}},
            "polledData":{"extensionInfo":[{"name":"Test extension","id":"abcdefghijklmnop","version":"1.0","description":"private-param"}]},
            "events": events
        });
        let mut imported = super::super::import_fixture(
            &document,
            2,
            "isolated",
            &AtomicBool::new(false),
            &|_, _| {},
            false,
        )
        .unwrap();
        assert!(imported.sessions.is_empty());
        let summary = &imported.context["netlog"];
        assert_eq!(summary["eventCount"], 8);
        assert_eq!(summary["indexedEventCount"], 8);
        assert_eq!(summary["requestCount"], 0);
        assert_eq!(summary["dnsLookups"], 1);
        assert_eq!(summary["dnsFailures"], 1);
        assert_eq!(summary["socketCount"], 2);
        assert_eq!(summary["tlsHandshakes"], 1);
        assert_eq!(summary["tlsFailures"], 2);
        assert!(summary["browser"].to_string().contains("Windows (x86_64)"));
        assert!(summary["extensions"].to_string().contains("Test extension"));
        assert!(summary["connections"].to_string().contains("TLS 1.3"));
        assert!(!summary.to_string().contains("private-param"));
        assert!(!summary.to_string().contains("--private-arg"));

        let evidence = imported.netlog_evidence.unwrap();
        let page = evidence.events(
            &NetlogEventQuery {
                search: Some("NAME_NOT_RESOLVED".into()),
                category: Some("dns".into()),
                failures_only: true,
                ..NetlogEventQuery::default()
            },
            |_| true,
        );
        assert_eq!(page.total, 1);
        assert_eq!(page.events[0].index, 1);
        assert!(page.events[0].requests.is_empty());
        assert!(
            evidence
                .raw_event(1)
                .unwrap()
                .json
                .contains("private-param")
        );
        let exceptions = evidence.events(
            &NetlogEventQuery {
                category: Some("tls".into()),
                failures_only: true,
                ..NetlogEventQuery::default()
            },
            |_| true,
        );
        assert_eq!(exceptions.total, 2);
        assert!(
            exceptions
                .events
                .iter()
                .all(|event| event.source_id == Some(3))
        );
        let truncated = evidence.raw_event(7).unwrap();
        assert!(truncated.truncated);
        assert!(truncated.json.len() <= MAX_RAW_EVENT_BYTES);
        assert!(evidence.raw_event(8).is_none());
        redact_netlog_context(&mut imported.context);
        assert!(imported.context.get("polledData").is_none());
        assert!(imported.context["constants"].get("clientInfo").is_none());
        let redacted = imported.context["netlog"].to_string();
        assert!(redacted.contains("ERR_NAME_NOT_RESOLVED"));
        assert!(!redacted.contains("Test extension"));
        assert!(!redacted.contains("192.0.2.9"));
        assert!(!redacted.contains("resolver.example"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn netlog_diagnostics_link_the_exact_hop_and_keep_local_redirects_and_hints_separate() {
        let request =
            |kind, time, params| event(11, "URL_REQUEST", kind, "PHASE_NONE", time, params);
        let request_events = vec![
            request(
                "URL_REQUEST_START_JOB",
                1,
                json!({"url":"http://example.invalid/url?secret=1"}),
            ),
            request(
                "COOKIE_INCLUSION_STATUS",
                2,
                json!({"operation":"send","status":"EXCLUDE_SECURE_ONLY, EXCLUDE_PRIVATE_TOKEN, WARN_TEST", "name":"private-cookie","value":"private-value"}),
            ),
            request("URL_REQUEST_REDIRECT_JOB", 3, json!({"reason":"HSTS"})),
            request(
                "URL_REQUEST_FAKE_RESPONSE_HEADERS_CREATED",
                4,
                json!({"headers":["HTTP/1.1 307 Internal Redirect", "Location: https://example.invalid/next?secret=2", "Non-Authoritative-Reason: HSTS"]}),
            ),
            request(
                "URL_REQUEST_REDIRECTED",
                5,
                json!({"location":"https://example.invalid/next?secret=2"}),
            ),
            request(
                "URL_REQUEST_START_JOB",
                6,
                json!({"url":"https://example.invalid/next?secret=2"}),
            ),
            request(
                "BOUND",
                7,
                json!({"source_dependency":{"id":12,"type":"SOCKET"}}),
            ),
            request(
                "HTTP_TRANSACTION_READ_EARLY_HINTS_RESPONSE_HEADERS",
                8,
                json!({"headers":["HTTP/1.1 103 Early Hints","Link: </private-script>; rel=preload", "LINK: duplicate", format!("{}: private-value", "Z".repeat(70_000))]}),
            ),
            request(
                "COOKIE_INCLUSION_STATUS",
                9,
                json!({"operation":"store","status":"INCLUDE, WARN_TEST"}),
            ),
            event(
                12,
                "SOCKET",
                "SSL_CONNECT",
                "PHASE_END",
                10,
                json!({"version":"TLS 1.3"}),
            ),
        ];
        let document = json!({"constants":{}, "events":request_events});
        let import = |prefix| {
            super::super::import_fixture(
                &document,
                prefix,
                "fixture",
                &AtomicBool::new(false),
                &|_, _| {},
                false,
            )
            .unwrap()
        };
        let imported = import(2);
        assert_eq!(imported.sessions.len(), 2);
        assert!(
            imported
                .sessions
                .iter()
                .all(|session| session.response_heads.is_empty())
        );
        assert!(!matches!(
            imported.sessions[0].terminal,
            Some(transmog_session::SessionTerminal::Failed(_))
        ));
        let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
        let outcome = imported
            .netlog_evidence
            .as_ref()
            .unwrap()
            .request_context("11:1", &exchange, &AtomicBool::default())
            .unwrap()
            .outcome
            .unwrap();
        assert_eq!(outcome.title, "The browser followed a local redirect.");
        assert_eq!(outcome.records, [3, 4]);
        let summary = &imported.context["netlog"];
        let first = &summary["requests"]["11:1"];
        assert_eq!(first["hop"], 1);
        assert_eq!(
            first["cookies"][0]["reasons"],
            json!(["EXCLUDE_SECURE_ONLY", "Unrecognized exclusion reason"])
        );
        assert_eq!(first["redirects"][0]["kind"], "browser-https-upgrade");
        assert_eq!(first["redirects"][0]["status"], 307);
        assert_eq!(first["redirects"][0]["reason"], "HSTS");
        let second = &summary["requests"]["11:2"];
        assert_eq!(second["hop"], 2);
        assert_eq!(
            second["cookies"],
            json!([{"eventIndex": 8, "operation": "store", "included": true, "reasons": []}])
        );
        assert_eq!(second["earlyHints"][0]["status"], 103);
        assert_eq!(
            second["earlyHints"][0]["headerNames"],
            json!(["link", "z".repeat(70_000)])
        );
        for secret in [
            "private-cookie",
            "private-value",
            "private-script",
            "EXCLUDE_PRIVATE_TOKEN",
            "WARN_TEST",
            "secret=",
        ] {
            assert!(!summary.to_string().contains(secret));
        }
        assert_eq!(
            summary["connections"][0]["originalRequestIds"],
            json!(["11:2"])
        );

        let linked = |evidence: NetlogEvidence| {
            evidence
                .events(
                    &NetlogEventQuery {
                        category: Some("tls".into()),
                        ..NetlogEventQuery::default()
                    },
                    |_| true,
                )
                .events[0]
                .requests
                .clone()
        };
        let first_import = linked(imported.netlog_evidence.unwrap());
        let second_import = linked(import(3).netlog_evidence.unwrap());
        assert_eq!(first_import[0].original_id, "11:2");
        assert_eq!(second_import[0].original_id, "11:2");
        assert_ne!(first_import[0].id, second_import[0].id);

        let mut with_final = document;
        with_final["events"].as_array_mut().unwrap().push(request("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", 11,
            json!({"headers":["HTTP/1.1 302 Found","Non-Authoritative-Reason: HSTS","Location: https://example.invalid/again"]})));
        let imported = super::super::import_fixture(
            &with_final,
            4,
            "final",
            &AtomicBool::new(false),
            &|_, _| {},
            false,
        )
        .unwrap();
        assert_eq!(imported.sessions[1].response_heads[0].head.status, 302);
        let evidence = &imported.context["netlog"]["requests"]["11:2"];
        assert_eq!(evidence["redirects"][0]["kind"], "redirect-observed");
        assert!(evidence["redirects"][0]["reason"].is_null());
        assert_eq!(evidence["earlyHints"][0]["status"], 103);
    }

    #[test]
    fn netlog_redirect_destination_owns_its_pre_job_events() {
        let request =
            |kind, phase, time, params| event(7, "URL_REQUEST", kind, phase, time, params);
        let start = |time, url| {
            request(
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                time,
                json!({"url":url}),
            )
        };
        let redirected = |time, url| {
            request(
                "URL_REQUEST_REDIRECTED",
                "PHASE_NONE",
                time,
                json!({"location":url}),
            )
        };
        let response = |time, status| {
            request(
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "PHASE_NONE",
                time,
                json!({"headers":[status]}),
            )
        };
        let document = json!({"constants":{}, "events":[
            start(1, "https://first.invalid/"),
            response(2, "HTTP/1.1 302 Found"),
            redirected(3, "http://destination.invalid/"),
            request("NETWORK_DELEGATE_BEFORE_URL_REQUEST", "PHASE_BEGIN", 3, json!({})),
            request("NETWORK_DELEGATE_BEFORE_URL_REQUEST", "PHASE_END", 3, json!({})),
            request("COOKIE_INCLUSION_STATUS", "PHASE_NONE", 3,
                json!({"operation":"send","status":"EXCLUDE_SECURE_ONLY"})),
            request("TRANSPORT_SECURITY_STATE_SHOULD_UPGRADE_TO_SSL", "PHASE_NONE", 3,
                json!({"host":"destination.invalid","should_upgrade_to_ssl":true})),
            start(3, "http://destination.invalid/"),
            request("URL_REQUEST_REDIRECT_JOB", "PHASE_NONE", 4, json!({"reason":"HSTS"})),
            redirected(4, "https://destination.invalid/"),
            start(5, "https://destination.invalid/"),
            response(6, "HTTP/1.1 200 OK"),
            request("REQUEST_ALIVE", "PHASE_END", 7, json!({})),
        ]});
        let imported = super::super::import_fixture(
            &document,
            2,
            "fixture",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        assert_eq!(imported.sessions[0].response_heads[0].head.status, 302);
        assert_eq!(imported.sessions[1].response_heads.len(), 0);
        assert_eq!(imported.sessions[2].response_heads[0].head.status, 200);
        let summaries = &imported.context["netlog"]["requests"];
        assert_eq!(summaries["7:1"]["cookies"], json!([]));
        assert_eq!(summaries["7:1"]["redirects"][0]["eventIndex"], 2);
        assert_eq!(summaries["7:2"]["cookies"][0]["eventIndex"], 5);
        assert_eq!(
            summaries["7:2"]["redirects"][0]["kind"],
            "browser-https-upgrade"
        );
        let evidence = imported.netlog_evidence.unwrap();
        for (id, records) in [("7:1", 0..3), ("7:2", 3..10), ("7:3", 10..13)] {
            let page = evidence.events(
                &NetlogEventQuery {
                    original_request_id: Some(id.into()),
                    ..Default::default()
                },
                |_| true,
            );
            assert!(page.events.iter().map(|event| event.index).eq(records));
            assert!(
                page.events
                    .iter()
                    .all(|event| event.requests[0].original_id == id)
            );
        }
    }

    #[test]
    fn netlog_delegate_cancellation_before_the_first_job_stays_in_its_preamble() {
        let request =
            |kind, phase, time, params| event(7, "URL_REQUEST", kind, phase, time, params);
        let cancellation = |time| {
            request(
                "CANCELLED",
                "PHASE_NONE",
                time,
                json!({"source":"delegate"}),
            )
        };
        for predecessor in [
            None,
            Some(("URL_REQUEST_REDIRECTED", "PHASE_NONE")),
            Some(("URL_REQUEST_START_JOB", "PHASE_END")),
        ] {
            let mut events = Vec::new();
            if let Some((kind, phase)) = predecessor {
                events.extend([cancellation(1), request(kind, phase, 2, json!({}))]);
            }
            let preamble = events.len();
            events.extend([
                request(
                    "NETWORK_DELEGATE_BEFORE_URL_REQUEST",
                    "PHASE_BEGIN",
                    3,
                    json!({}),
                ),
                request(
                    "NETWORK_DELEGATE_BEFORE_URL_REQUEST",
                    "PHASE_END",
                    4,
                    json!({}),
                ),
                cancellation(5),
                request(
                    "URL_REQUEST_START_JOB",
                    "PHASE_BEGIN",
                    6,
                    json!({"url":"https://example.invalid/blocked","method":"HEAD"}),
                ),
                request(
                    "URL_REQUEST_START_JOB",
                    "PHASE_END",
                    7,
                    json!({"net_error":-20}),
                ),
                request("REQUEST_ALIVE", "PHASE_END", 8, json!({"net_error":-20})),
            ]);
            let imported = super::super::import_fixture(
                &json!({"constants":{"timeTickOffset":"1767225600000"},"events":events}),
                2,
                "delegate",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap();
            assert_eq!(imported.sessions.len(), 1);
            let snapshot = &imported.sessions[0];
            assert_eq!(snapshot.state(), "cancelled");
            assert!(
                snapshot
                    .terminal_at
                    .is_some_and(|end| end >= snapshot.metadata.started_at)
            );
            assert!(snapshot.bodies.iter().any(|body| {
                body.boundary == transmog_core::observe::ExchangeBoundary::ClientResponse
                    && body.truncated
            }));
            let evidence = imported.netlog_evidence.unwrap();
            let exchange = format!("{:032x}", snapshot.exchange_id.0);
            let context = evidence
                .request_context("7:1", &exchange, &AtomicBool::default())
                .unwrap();
            assert_eq!(
                context.outcome.unwrap().records,
                [preamble + 2, preamble + 4]
            );
            assert_eq!(context.observations["outcome"]["networkError"], -20);
            let page = evidence.events(
                &NetlogEventQuery {
                    original_request_id: Some("7:1".into()),
                    ..Default::default()
                },
                |_| true,
            );
            assert!(
                page.events
                    .iter()
                    .map(|event| event.index)
                    .eq(preamble..preamble + 6)
            );
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Exercise scoped rows, observations, and timings against the same partial capture"
    )]
    fn netlog_first_recorded_job_excludes_its_missing_predecessors_evidence() {
        let request =
            |kind, phase, time, params| event(7, "URL_REQUEST", kind, phase, time, params);
        let response = |time, status| {
            request(
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "PHASE_NONE",
                time,
                json!({"headers":[status]}),
            )
        };
        let cookie = |time| {
            request(
                "COOKIE_INCLUSION_STATUS",
                "PHASE_NONE",
                time,
                json!({"operation":"send","status":"EXCLUDE_SECURE_ONLY"}),
            )
        };
        for with_preamble in [true, false] {
            let mut old_cookie = cookie(1);
            if !with_preamble {
                old_cookie.as_object_mut().unwrap().remove("time");
            }
            let mut events = vec![
                old_cookie,
                response(2, "HTTP/1.1 103 Early Hints"),
                response(3, "HTTP/1.1 302 Found"),
                request(
                    "URL_REQUEST_REDIRECTED",
                    "PHASE_NONE",
                    4,
                    json!({"location":"https://destination.invalid/"}),
                ),
                request("URL_REQUEST_START_JOB", "PHASE_END", 5, json!({})),
                request("URL_REQUEST_SET_PRIORITY", "PHASE_NONE", 5, json!({})),
            ];
            let evidence_start = events.len();
            if with_preamble {
                events.extend([
                    request(
                        "NETWORK_DELEGATE_BEFORE_URL_REQUEST",
                        "PHASE_BEGIN",
                        6,
                        json!({}),
                    ),
                    request(
                        "NETWORK_DELEGATE_BEFORE_URL_REQUEST",
                        "PHASE_END",
                        7,
                        json!({}),
                    ),
                ]);
            }
            let job = events.len();
            events.extend([
                request(
                    "URL_REQUEST_START_JOB",
                    "PHASE_BEGIN",
                    8,
                    json!({"url":"https://destination.invalid/"}),
                ),
                cookie(9),
                response(10, "HTTP/1.1 200 OK"),
                request("REQUEST_ALIVE", "PHASE_END", 11, json!({})),
            ]);
            let count = events.len();
            let imported = super::super::import_fixture(
                &json!({"constants":{}, "events":events}),
                2,
                "partial",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap();
            assert_eq!(imported.sessions.len(), 1);
            let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
            let timings = &imported.entries[&exchange].timings;
            assert_eq!(timings["NetLog start (monotonic ms)"], "8");
            assert_eq!(timings["NetLog elapsed (ms)"], "3");
            assert_eq!(
                timings
                    .get("NetLog NETWORK_DELEGATE_BEFORE_URL_REQUEST (ms)")
                    .map(String::as_str),
                with_preamble.then_some("1"),
            );
            let evidence = imported.netlog_evidence.unwrap();
            let full = evidence.events(&NetlogEventQuery::default(), |_| true);
            assert_eq!(full.events.len(), count);
            assert!(
                full.events[..evidence_start]
                    .iter()
                    .all(|event| event.requests.is_empty())
            );
            let scoped = evidence.events(
                &NetlogEventQuery {
                    original_request_id: Some("7:1".into()),
                    ..Default::default()
                },
                |_| true,
            );
            assert!(
                scoped
                    .events
                    .iter()
                    .map(|event| event.index)
                    .eq(evidence_start..count)
            );
            let context = evidence
                .request_context("7:1", &exchange, &AtomicBool::default())
                .unwrap();
            assert!(context.timings.iter().all(|finding| {
                finding
                    .records
                    .iter()
                    .all(|&record| record >= evidence_start)
            }));
            assert_eq!(context.observations["cookies"].as_array().unwrap().len(), 1);
            assert_eq!(context.observations["cookies"][0]["eventIndex"], job + 1);
            assert_eq!(context.observations["earlyHints"], json!([]));
            assert_eq!(context.observations["redirects"], json!([]));
        }
    }

    #[test]
    fn netlog_restarted_job_owns_pre_job_events_without_an_explicit_redirect() {
        let request =
            |kind, phase, time, params| event(7, "URL_REQUEST", kind, phase, time, params);
        for (restart, phase, destination, untimed) in [
            (
                "URL_REQUEST_RETRY_WITH_STORAGE_ACCESS",
                "PHASE_NONE",
                "https://first.invalid/",
                false,
            ),
            (
                "URL_REQUEST_START_JOB",
                "PHASE_END",
                "https://destination.invalid/",
                false,
            ),
            (
                "URL_REQUEST_RETRY_WITH_STORAGE_ACCESS",
                "PHASE_NONE",
                "https://first.invalid/",
                true,
            ),
        ] {
            let mut cookie = request(
                "COOKIE_INCLUSION_STATUS",
                "PHASE_NONE",
                2,
                json!({"operation":"send","status":"EXCLUDE_SECURE_ONLY"}),
            );
            if untimed {
                cookie.as_object_mut().unwrap().remove("time");
            }
            let document = json!({"constants":{}, "events":[
                request("URL_REQUEST_START_JOB", "PHASE_BEGIN", 1, json!({"url":"https://first.invalid/"})),
                request(restart, phase, 2, json!({})),
                request("NETWORK_DELEGATE_BEFORE_URL_REQUEST", "PHASE_BEGIN", 2, json!({})),
                cookie,
                request("NETWORK_DELEGATE_BEFORE_URL_REQUEST", "PHASE_END", 3, json!({})),
                request("URL_REQUEST_START_JOB", "PHASE_BEGIN", 4, json!({"url":destination})),
                request("REQUEST_ALIVE", "PHASE_END", 6, json!({})),
            ]});
            let imported = super::super::import_fixture(
                &document,
                2,
                "fixture",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap();
            let first_id = format!("{:032x}", imported.sessions[0].exchange_id.0);
            let second_id = format!("{:032x}", imported.sessions[1].exchange_id.0);
            let delegate = "NetLog NETWORK_DELEGATE_BEFORE_URL_REQUEST (ms)";
            let first = &imported.entries[&first_id].timings;
            let second = &imported.entries[&second_id].timings;
            assert!(!first.contains_key(delegate));
            assert_eq!(first["NetLog elapsed (ms)"], "1");
            assert_eq!(second[delegate], "1");
            assert_eq!(second["NetLog start (monotonic ms)"], "4");
            assert_eq!(second["NetLog elapsed (ms)"], "2");

            let evidence = imported.netlog_evidence.unwrap();
            for (original_id, exchange_id, records) in
                [("7:1", &first_id, 0..2), ("7:2", &second_id, 2..7)]
            {
                let page = evidence.events(
                    &NetlogEventQuery {
                        original_request_id: Some(original_id.into()),
                        ..Default::default()
                    },
                    |_| true,
                );
                assert!(page.events.iter().map(|event| event.index).eq(records));
                assert!(
                    page.events
                        .iter()
                        .all(|event| &event.requests[0].id == exchange_id)
                );
            }
            let context = evidence
                .request_context("7:2", &second_id, &AtomicBool::default())
                .unwrap();
            assert_eq!(context.observations["cookies"][0]["eventIndex"], 3);
        }
    }

    #[test]
    fn netlog_restarted_job_bounds_shared_setup_at_the_next_hop() {
        let request =
            |kind, phase, time, params| event(7, "URL_REQUEST", kind, phase, time, params);
        let socket = |kind, phase, time, params| event(8, "SOCKET", kind, phase, time, params);
        let job = |path, time| {
            request(
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                time,
                json!({
                    "url": format!("https://example.invalid/{path}"),
                    "source_dependency": {"id": 8, "type": "SOCKET"},
                }),
            )
        };
        for (untimed, earlier_response) in [(false, false), (true, false), (false, true)] {
            let mut before_job = request(
                "NETWORK_DELEGATE_BEFORE_URL_REQUEST",
                "PHASE_BEGIN",
                5,
                json!({}),
            );
            if untimed {
                before_job.as_object_mut().unwrap().remove("time");
            }
            let document = json!({"constants":{}, "events":[
                socket("SSL_CONNECT", "PHASE_BEGIN", 0, json!({})),
                socket("SSL_CONNECT", "PHASE_END", 1, json!({"net_error": 0})),
                job("first", 2),
                if earlier_response {
                    request("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "PHASE_NONE", 3,
                        json!({"headers": ["HTTP/1.1 200 OK"]}))
                } else {
                    request("URL_REQUEST_JOB_BYTES_READ", "PHASE_NONE", 3, json!({}))
                },
                request("URL_REQUEST_START_JOB", "PHASE_END", 4, json!({})),
                socket("SSL_CLIENT_CERT_PROVIDED", "PHASE_NONE", 4, json!({"cert_count": 0})),
                before_job,
                socket("SSL_HANDSHAKE_ERROR", "PHASE_NONE", if untimed { 1 } else { 5 }, json!({"net_error": -107})),
                job("replacement", 6),
                request("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "PHASE_NONE", 7,
                    json!({"headers": ["HTTP/1.1 200 OK"]})),
            ]});
            let imported = super::super::import_fixture(
                &document,
                2,
                "fixture",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap();
            let evidence = imported.netlog_evidence.unwrap();
            for (hop, session) in imported.sessions.iter().enumerate() {
                let original = format!("7:{}", hop + 1);
                let exchange = format!("{:032x}", session.exchange_id.0);
                for query in [
                    NetlogEventQuery {
                        original_request_id: Some(original.clone()),
                        ..Default::default()
                    },
                    NetlogEventQuery {
                        search: Some(original.clone()),
                        ..Default::default()
                    },
                ] {
                    let page = evidence.events(&query, |_| true);
                    let has = |record| page.events.iter().any(|event| event.index == record);
                    assert!(has(0) && has(1));
                    assert_eq!(has(5), hop == 1 || !earlier_response);
                    assert_eq!(has(7), hop == 1);
                }
                let context = evidence
                    .request_context(&original, &exchange, &AtomicBool::default())
                    .unwrap();
                let has_finding = |record| {
                    context
                        .connections
                        .iter()
                        .any(|finding| finding.records.contains(&record))
                };
                assert!(has_finding(0) && has_finding(1));
                assert_eq!(has_finding(7), hop == 1);
            }
        }
    }

    #[test]
    fn netlog_first_hop_keeps_lifetime_evidence_before_its_job_start() {
        for redirect in [false, true] {
            let request =
                |kind, phase, time, params| event(7, "URL_REQUEST", kind, phase, time, params);
            let mut events = vec![
                request("REQUEST_ALIVE", "PHASE_BEGIN", 10, json!({})),
                request(
                    "URL_REQUEST_START_JOB",
                    "PHASE_BEGIN",
                    12,
                    json!({"url":"https://example.invalid/first"}),
                ),
            ];
            if redirect {
                events.extend([
                    request("URL_REQUEST_REDIRECTED", "PHASE_NONE", 13, json!({})),
                    request(
                        "URL_REQUEST_START_JOB",
                        "PHASE_BEGIN",
                        14,
                        json!({"url":"https://example.invalid/second"}),
                    ),
                ]);
            }
            events.push(request("REQUEST_ALIVE", "PHASE_END", 20, json!({})));
            let last_record = events.len() - 1;
            let imported = super::super::import_fixture(
                &json!({"constants":{},"events":events}),
                2,
                "fixture",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap();
            let evidence = imported.netlog_evidence.unwrap();
            let first_id = format!("{:032x}", imported.sessions[0].exchange_id.0);
            let context = evidence
                .request_context("7:1", &first_id, &AtomicBool::default())
                .unwrap();
            let lifetime = context
                .timings
                .iter()
                .find(|finding| finding.title == "Request lifetime")
                .unwrap();
            if redirect {
                assert_eq!(lifetime.records, [0]);
                let second_id = format!("{:032x}", imported.sessions[1].exchange_id.0);
                let second = evidence
                    .request_context("7:2", &second_id, &AtomicBool::default())
                    .unwrap();
                assert!(second.timings.iter().any(|finding| {
                    finding.title == "Request lifetime" && finding.records == [last_record]
                }));
            } else {
                assert_eq!(lifetime.records, [0, last_record]);
                assert!(lifetime.detail.starts_with("Duration 10.0 ms ·"));
            }
            let page = evidence.events(
                &NetlogEventQuery {
                    original_request_id: Some("7:1".into()),
                    ..Default::default()
                },
                |_| true,
            );
            assert_eq!(page.events[0].index, 0);
            assert_eq!(page.events[0].requests[0].id, first_id);
            assert_eq!(
                page.events.last().unwrap().index,
                if redirect { 2 } else { last_record }
            );
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Exercise evidence and navigation against one capture"
    )]
    fn netlog_request_context_distinguishes_attempt_failures_reuse_and_the_final_response() {
        let response = json!({"headers": ["HTTP/1.1 200 OK"]});
        let bound = json!({"source_dependency":{"id":3,"type":"SOCKET"}});
        let document = json!({"constants": {}, "events":[
            event(1,"URL_REQUEST","URL_REQUEST_START_JOB","PHASE_BEGIN",10,json!({"url":"https://example.invalid/first"})),
            event(1,"URL_REQUEST","SOCKET_POOL_BOUND_TO_SOCKET","PHASE_NONE",11,bound.clone()),
            event(3,"SOCKET","TCP_CONNECT_ATTEMPT","PHASE_BEGIN",11,json!({"address":"192.0.2.193:443"})),
            event(3,"SOCKET","TCP_CONNECT_ATTEMPT","PHASE_END",20,json!({"os_error":10060})),
            event(3,"SOCKET","TCP_CONNECT_ATTEMPT","PHASE_END",20,json!({"net_error":0,"address":"192.0.2.194:443"})),
            event(1,"URL_REQUEST","HTTP_TRANSACTION_READ_RESPONSE_HEADERS","PHASE_NONE",20,response.clone()),
            event(2,"URL_REQUEST","URL_REQUEST_START_JOB","PHASE_BEGIN",50,json!({"url":"https://example.invalid/reuse"})),
            event(2,"URL_REQUEST","SOCKET_POOL_REUSED_AN_EXISTING_SOCKET","PHASE_NONE",51,bound),
            event(2,"URL_REQUEST","HTTP_TRANSACTION_READ_RESPONSE_HEADERS","PHASE_NONE",60,response),
            event(3,"SOCKET","TCP_CONNECT_ATTEMPT","PHASE_END",60,json!({"net_error":-118})),
            event(3,"SOCKET","SOCKET_POOL_BOUND_TO_SOCKET","PHASE_NONE",71,json!({"source_dependency":{"id":4,"type":"SOCKET"}})),
            event(4,"SOCKET","SSL_CONNECT","PHASE_END",14,json!({"net_error":-107})),
        ]});
        let imported = super::super::import_fixture(
            &document,
            2,
            "fixture",
            &AtomicBool::new(false),
            &|_, _| {},
            false,
        )
        .unwrap();
        let evidence = imported.netlog_evidence.unwrap();
        let first = format!("{:032x}", imported.sessions[0].exchange_id.0);
        let second = format!("{:032x}", imported.sessions[1].exchange_id.0);
        let first = evidence
            .request_context("1:1", &first, &AtomicBool::default())
            .unwrap();
        assert!(
            !first
                .connections
                .iter()
                .any(|finding| finding.records.contains(&11))
        );
        let first = first.outcome.unwrap();
        assert_eq!(first.records, [2, 3, 5]);
        assert!(first.title.contains("timed out"));
        assert!(first.detail.contains("192.0.2.193:443"));
        assert_eq!(
            first.title,
            "A related connection attempt timed out. The browser received HTTP 200."
        );
        let second = evidence
            .request_context("2:1", &second, &AtomicBool::default())
            .unwrap();
        assert_eq!(second.outcome.unwrap().records, [8]);
        assert!(
            second
                .connections
                .iter()
                .any(|finding| finding.title == "Connection reused")
        );
        assert!(
            second
                .connections
                .iter()
                .any(|finding| finding.records == [2, 3]
                    && finding.detail.contains("before request start"))
        );
        assert!(
            !second
                .connections
                .iter()
                .any(|finding| finding.records.contains(&9))
        );
        let page = evidence.events(
            &NetlogEventQuery {
                records: first.records,
                ..NetlogEventQuery::default()
            },
            |_| true,
        );
        assert_eq!(
            page.events
                .iter()
                .map(|event| event.index)
                .collect::<Vec<_>>(),
            [2, 3, 5]
        );
        let page = evidence.events(
            &NetlogEventQuery {
                original_request_id: Some("2:1".into()),
                limit: Some(2),
                ..NetlogEventQuery::default()
            },
            |_| true,
        );
        let all_related = evidence.events(
            &NetlogEventQuery {
                original_request_id: Some("2:1".into()),
                ..NetlogEventQuery::default()
            },
            |_| true,
        );
        assert!(!all_related.events.iter().any(|event| event.index >= 9));
        assert_eq!(
            page.events
                .iter()
                .map(|event| event.index)
                .collect::<Vec<_>>(),
            [2, 3]
        );
        let next = evidence.events(
            &NetlogEventQuery {
                original_request_id: Some("2:1".into()),
                after: page.next_cursor,
                limit: Some(2),
                ..NetlogEventQuery::default()
            },
            |_| true,
        );
        assert_eq!(
            next.events
                .iter()
                .map(|event| event.index)
                .collect::<Vec<_>>(),
            [4, 6]
        );
        let previous = evidence.events(
            &NetlogEventQuery {
                original_request_id: Some("2:1".into()),
                before: next.previous_cursor,
                limit: Some(2),
                ..NetlogEventQuery::default()
            },
            |_| true,
        );
        assert_eq!(
            previous
                .events
                .iter()
                .map(|event| event.index)
                .collect::<Vec<_>>(),
            [2, 3]
        );
    }

    fn shared_connection_capture() -> (Value, NetlogEvidence) {
        let at =
            |id, source, kind, time, params| event(id, source, kind, "PHASE_NONE", time, params);
        let dependency = |id, kind| json!({"source_dependency": {"id": id, "type": kind}});
        let start = |id, time, url| {
            at(
                id,
                "URL_REQUEST",
                "URL_REQUEST_START_JOB",
                time,
                json!({"url": url, "source_dependency": {"id": 100, "type": "QUIC_SESSION"}}),
            )
        };
        let bind = |id, time| {
            at(
                id,
                "URL_REQUEST",
                "HTTP_STREAM_REQUEST_BOUND_TO_JOB",
                time,
                dependency(200, "SOCKET"),
            )
        };
        let response = |id, time| {
            at(
                id,
                "URL_REQUEST",
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                time,
                json!({"headers": ["HTTP/1.1 200 OK"]}),
            )
        };
        let document = json!({"constants": {}, "events": [
            at(100, "QUIC_SESSION", "QUIC_SESSION", 1, json!({})),
            at(200, "SOCKET", "TCP_CONNECT", 2, json!({"remote_address": "192.0.2.1:443"})),
            start(1, 3, "https://example.invalid/first"),
            bind(1, 4),
            response(1, 5),
            at(100, "QUIC_SESSION", "QUIC_CONNECTION_MIGRATION_SUCCESS", 6,
                json!({"peer_address": "192.0.2.2:443"})),
            start(2, 7, "https://second.invalid/path?private=hidden"),
            bind(2, 8),
            response(2, 9),
        ]});
        let imported = super::super::import_fixture(
            &document,
            2,
            "fixture",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        (imported.context, imported.netlog_evidence.unwrap())
    }

    #[test]
    fn netlog_summary_links_match_their_supporting_records() {
        let (context, evidence) = shared_connection_capture();
        let rows = context["netlog"]["connections"].as_array().unwrap();
        for (row, (record, expected)) in
            rows.iter().zip([(1, vec!["1:1", "2:1"]), (5, vec!["2:1"])])
        {
            assert_eq!(row["supportingRecords"], json!([record]));
            assert_eq!(row["originalRequestIds"], json!(expected));
            let labels = row["fields"].to_string();
            assert!(labels.contains("second.invalid"));
            assert!(!labels.contains("private"));
            assert_eq!(labels.contains("example.invalid"), record == 1);
            let page = evidence.events(
                &NetlogEventQuery {
                    records: vec![record],
                    ..Default::default()
                },
                |_| true,
            );
            assert!(
                page.events[0]
                    .requests
                    .iter()
                    .map(|link| link.original_id.as_str())
                    .eq(expected)
            );
        }
        assert_eq!(rows.len(), 2);
        // A lookup by the first origin must not include the later migration.
        let find = |name: &str| {
            evidence.events(
                &NetlogEventQuery {
                    search: Some(name.into()),
                    records: vec![1, 5],
                    ..Default::default()
                },
                |_| true,
            )
        };
        let first = find("example.invalid");
        assert_eq!(first.total, 1);
        assert_eq!(first.events[0].index, 1);
        assert!(
            first.events[0]
                .fields
                .iter()
                .any(|f| { f.label == "Related host" && f.value == "example.invalid" })
        );
        assert_eq!(find("second.invalid").total, 2);
    }

    #[test]
    fn removing_traffic_keeps_related_hostnames_on_recorded_events() {
        let (_, evidence) = shared_connection_capture();
        let query = NetlogEventQuery {
            search: Some("second.invalid".into()),
            records: vec![1, 5],
            ..Default::default()
        };
        let both = evidence.events(&query, |_| true);
        assert_eq!(both.events.len(), 2);
        let removed = evidence.events(&query, |_| false);
        assert_eq!(removed.events.len(), 2);
        for (event, original) in removed.events.iter().zip(&both.events) {
            assert_eq!(event.requests.len(), 0);
            assert_eq!(event.fields, original.fields);
        }
    }

    #[test]
    fn netlog_request_startup_preserves_both_times() {
        let document = json!({"constants": {}, "events":[
            event(1,"URL_REQUEST","URL_REQUEST_START_JOB","PHASE_BEGIN",10,json!({"url":"https://example.invalid/first"})),
            event(1,"URL_REQUEST","URL_REQUEST_START_JOB","PHASE_END",20,json!({})),
        ]});
        let imported = super::super::import_fixture(
            &document,
            2,
            "fixture",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let id = format!("{:032x}", imported.sessions[0].exchange_id.0);
        let context = imported
            .netlog_evidence
            .unwrap()
            .request_context("1:1", &id, &AtomicBool::default())
            .unwrap();
        let startup = &context.timings[0];
        assert_eq!(startup.title, "Request startup");
        assert_eq!(startup.records, [0, 1]);
        assert!(startup.detail.starts_with("Duration 10.0 ms"));
        assert!(startup.detail.contains("+10.0 ms from request start"));
    }

    #[test]
    fn netlog_shared_session_links_exclude_unattributed_stream_records() {
        let document = json!({"constants": {}, "events":[
            event(100,"HTTP2_SESSION","HTTP2_SESSION","PHASE_BEGIN",0,json!({})),
            event(100,"HTTP2_SESSION","HTTP2_SESSION_RECV_WINDOW_UPDATE","PHASE_NONE",1,json!({"stream_id":0})),
            event(1,"URL_REQUEST","URL_REQUEST_START_JOB","PHASE_BEGIN",2,json!({"url":"https://example.invalid/a","source_dependency":{"id":100,"type":"HTTP2_SESSION"}})),
            event(100,"HTTP2_SESSION","HTTP2_SESSION_RECV_HEADERS","PHASE_NONE",3,json!({"stream_id":1})),
            event(2,"URL_REQUEST","URL_REQUEST_START_JOB","PHASE_BEGIN",4,json!({"url":"https://example.invalid/b","source_dependency":{"id":100,"type":"HTTP2_SESSION"}})),
            event(100,"HTTP2_SESSION","HTTP2_SESSION_RECV_HEADERS","PHASE_NONE",5,json!({"stream_id":3})),
            event(2,"URL_REQUEST","HTTP_TRANSACTION_READ_RESPONSE_HEADERS","PHASE_NONE",6,json!({"headers":["HTTP/1.1 200 OK"]})),
        ]});
        let evidence = super::super::import_fixture(
            &document,
            2,
            "fixture",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap()
        .netlog_evidence
        .unwrap();
        for query in [
            NetlogEventQuery {
                original_request_id: Some("2:1".into()),
                ..Default::default()
            },
            NetlogEventQuery {
                search: Some("2:1".into()),
                ..Default::default()
            },
        ] {
            let page = evidence.events(&query, |_| true);
            let records = page
                .events
                .iter()
                .map(|event| event.index)
                .collect::<Vec<_>>();
            assert_eq!(records, [0, 1, 4, 6]);
        }
        let page = evidence.events(
            &NetlogEventQuery {
                search: Some("HTTP2_SESSION_RECV_HEADERS".into()),
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(page.events.len(), 2);
        assert!(page.events.iter().all(|event| event.requests.is_empty()));
    }

    #[test]
    fn netlog_shared_source_backlinks_do_not_attribute_other_callers_to_a_request() {
        let at =
            |id, source, kind, time, params| event(id, source, kind, "PHASE_NONE", time, params);
        let dependency = |id, kind| json!({"source_dependency":{"id":id,"type":kind}});
        let start = |id, path: &str| {
            at(
                id,
                "URL_REQUEST",
                "URL_REQUEST_START_JOB",
                1,
                json!({"url": format!("https://example.invalid/{path}")}),
            )
        };
        let response = at(
            1,
            "URL_REQUEST",
            "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
            8,
            json!({"headers":["HTTP/1.1 200 OK"]}),
        );
        for (pool, forward, reciprocal) in [
            (
                "HTTP2_SESSION",
                "HTTP2_SESSION_POOL_FOUND_EXISTING_SESSION",
                "HTTP2_SESSION_SEND_HEADERS",
            ),
            (
                "QUIC_SESSION",
                "QUIC_SESSION_POOL_USE_EXISTING_SESSION",
                "QUIC_SESSION_POOL_ATTACH_HTTP_STREAM_JOB_TO_EXISTING_SESSION",
            ),
            (
                "QUIC_SESSION_POOL_JOB",
                "BOUND_TO_QUIC_SESSION_POOL_JOB",
                "QUIC_SESSION_POOL_JOB_BOUND_TO",
            ),
            (
                "QUIC_STREAM_FACTORY_JOB",
                "HTTP_STREAM_JOB_BOUND_TO_QUIC_STREAM_FACTORY_JOB",
                "QUIC_STREAM_FACTORY_JOB_BOUND_TO_HTTP_STREAM_JOB",
            ),
            ("SOCKET", "SOCKET_POOL_BOUND_TO_SOCKET", "SOCKET_IN_USE"),
        ] {
            let mut caller_reference = dependency(20, "HTTP_STREAM_JOB");
            if pool == "HTTP2_SESSION" {
                caller_reference["stream_id"] = json!(3);
            }
            let document = json!({"constants":{}, "events":[
                at(100, pool, pool, 0, json!({})),
                start(1, "selected"),
                at(1, "URL_REQUEST", "HTTP_STREAM_REQUEST_STARTED_JOB", 2, dependency(10, "HTTP_STREAM_JOB")),
                at(10, "HTTP_STREAM_JOB", forward, 3, dependency(100, pool)),
                start(2, "other"),
                at(2, "URL_REQUEST", "HTTP_STREAM_REQUEST_STARTED_JOB", 4, dependency(20, "HTTP_STREAM_JOB")),
                at(20, "HTTP_STREAM_JOB", forward, 5, dependency(100, pool)),
                at(100, pool, reciprocal, 5, caller_reference),
                at(20, "HTTP_STREAM_JOB", "PROXY_RESOLUTION_SERVICE", 6, json!({})),
                response,
            ]});
            let evidence = super::super::import_fixture(
                &document,
                2,
                "fixture",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap()
            .netlog_evidence
            .unwrap();
            for query in [
                NetlogEventQuery {
                    original_request_id: Some("1:1".into()),
                    ..Default::default()
                },
                NetlogEventQuery {
                    search: Some("1:1".into()),
                    ..Default::default()
                },
            ] {
                let page = evidence.events(&query, |_| true);
                assert!(
                    page.events
                        .iter()
                        .map(|event| event.index)
                        .eq([0, 1, 2, 3, 9])
                );
            }
            let page = evidence.events(
                &NetlogEventQuery {
                    source_id: Some(100),
                    search: Some(reciprocal.into()),
                    ..Default::default()
                },
                |_| true,
            );
            assert_eq!(page.events.len(), 1);
            assert_eq!(page.events[0].dependencies[0].source_id, 20);
            assert!(page.events[0].requests.is_empty());
        }
    }

    #[test]
    fn netlog_response_wait_is_distinct_from_receiving_headers() {
        let start = |source, time| {
            event(
                source,
                "URL_REQUEST",
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                time,
                json!({"url": "https://example.invalid/"}),
            )
        };
        let read = |source, phase, time, params| {
            event(
                source,
                "URL_REQUEST",
                "HTTP_TRANSACTION_READ_HEADERS",
                phase,
                time,
                params,
            )
        };
        let document = json!({"constants": {}, "events": [
            start(1, 1),
            read(1, "PHASE_BEGIN", 2, json!({})),
            start(2, 3),
            read(2, "PHASE_BEGIN", 4, json!({})),
            read(2, "PHASE_END", 7, json!({"net_error": -118})),
            start(3, 8),
            event(3, "URL_REQUEST", "HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "PHASE_NONE", 9,
                json!({"headers": ["HTTP/1.1 200 OK"]})),
        ]});
        let canceled = AtomicBool::default();
        let imported =
            super::super::import_fixture(&document, 2, "fixture", &canceled, &|_, _| {}, false)
                .unwrap();
        let evidence = imported.netlog_evidence.unwrap();
        for (position, title, records) in [
            (0, "Waiting for response headers", &[1][..]),
            (1, "Response header read failed", &[3, 4][..]),
            (2, "Response headers", &[6][..]),
        ] {
            let id = format!("{:032x}", imported.sessions[position].exchange_id.0);
            let context = evidence
                .request_context(&format!("{}:1", position + 1), &id, &canceled)
                .unwrap();
            assert!(
                context
                    .timings
                    .iter()
                    .any(|finding| { finding.title == title && finding.records == records }),
                "{:?}",
                context.timings
            );
        }
    }

    #[test]
    fn netlog_request_context_links_http2_reuse_from_ip_pooling() {
        let lookup = "HTTP2_SESSION_POOL_FOUND_EXISTING_SESSION_FROM_IP_POOL";
        let document = json!({"constants": {}, "events": [
            event(100, "HTTP2_SESSION", "HTTP2_SESSION", "PHASE_BEGIN", 0, json!({})),
            event(1, "URL_REQUEST", "URL_REQUEST_START_JOB", "PHASE_BEGIN", 1,
                json!({"url": "https://another.example.invalid/"})),
            event(1, "URL_REQUEST", "HTTP_STREAM_REQUEST_STARTED_JOB", "PHASE_NONE", 2,
                json!({"source_dependency": {"id": 10, "type": "HTTP_STREAM_JOB"}})),
            event(10, "HTTP_STREAM_JOB", lookup, "PHASE_NONE", 3,
                json!({"source_dependency": {"id": 100, "type": "HTTP2_SESSION"}})),
            event(1, "URL_REQUEST", "HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "PHASE_NONE", 4,
                json!({"headers": ["HTTP/2 200 OK"]})),
        ]});
        let imported = super::super::import_fixture(
            &document,
            2,
            "fixture",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
        let evidence = imported.netlog_evidence.unwrap();
        let context = evidence
            .request_context("1:1", &exchange, &AtomicBool::default())
            .unwrap();
        let finding = context
            .connections
            .into_iter()
            .find(|finding| finding.title == "HTTP/2 connection reused through IP pooling")
            .unwrap();
        assert_eq!(finding.records, [3]);
        let page = evidence.events(
            &NetlogEventQuery {
                records: finding.records,
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].event_type, lookup);
        assert_eq!(page.events[0].dependencies[0].source_id, 100);
    }

    #[test]
    fn netlog_quic_packet_details_leave_room_for_connection_findings() {
        let begin = event(
            1,
            "URL_REQUEST",
            "URL_REQUEST_START_JOB",
            "PHASE_BEGIN",
            1,
            json!({"url":"https://example.invalid/","source_dependency":{"id":100,"type":"QUIC_SESSION"}}),
        );
        let quic =
            |kind, time, params| event(100, "QUIC_SESSION", kind, "PHASE_NONE", time, params);
        let mut events = vec![begin, quic("QUIC_SESSION", 2, json!({}))];
        for time in 3..43 {
            events.push(quic(
                "QUIC_SESSION_PACKET_RECEIVED",
                time,
                json!({"peer_address":"192.0.2.100:443","self_address":"192.0.2.1:443"}),
            ));
        }
        events.extend([
            quic("QUIC_SESSION_CERTIFICATE_VERIFIED", 43, json!({})),
            quic("QUIC_SESSION_CRYPTO_HANDSHAKE_COMPLETE", 44, json!({})),
            quic(
                "QUIC_CONNECTIVITY_PROBING_MANAGER_START_PROBING",
                45,
                json!({"peer_address":"192.0.2.101:443"}),
            ),
            quic("QUIC_CONNECTION_MIGRATION_SUCCESS", 46, json!({})),
            event(
                1,
                "URL_REQUEST",
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "PHASE_NONE",
                47,
                json!({"headers":["HTTP/1.1 200 OK"]}),
            ),
        ]);
        let imported = super::super::import_fixture(
            &json!({"constants":{}, "events":events}),
            2,
            "fixture",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
        let evidence = imported.netlog_evidence.unwrap();
        let context = evidence
            .request_context("1:1", &exchange, &AtomicBool::default())
            .unwrap();
        assert!(
            context
                .certificates
                .iter()
                .any(|finding| finding.records == [42])
        );
        assert!(
            context
                .timings
                .iter()
                .any(|finding| finding.records == [43])
        );
        assert!(
            context
                .connections
                .iter()
                .any(|finding| finding.records == [44])
        );
        assert!(
            context
                .connections
                .iter()
                .any(|finding| finding.records == [45])
        );
        assert!(
            !context
                .connections
                .iter()
                .any(|finding| finding.title == "QUIC_SESSION_PACKET_RECEIVED")
        );
        let page = evidence.events(
            &NetlogEventQuery {
                search: Some("QUIC_SESSION_PACKET_RECEIVED".into()),
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(page.events.len(), 40);
    }

    #[test]
    fn long_browser_and_extension_details_are_preserved() {
        let long = "A".repeat(1024);
        let doc = json!({"clientInfo":{"name":long},"extensions":[{"name":long,"version":long,"id":long}]});
        assert_eq!(browser_fields(&doc)[0].value, long);
        assert_eq!(
            extension_fields(&doc)[0].value,
            format!("{long} {long} ({long})")
        );
    }

    #[test]
    fn netlog_shared_record_search_matches_requests_beyond_the_link_display_limit() {
        let mut events = vec![event(
            100,
            "HTTP2_SESSION",
            "HTTP2_SESSION",
            "PHASE_BEGIN",
            0,
            json!({"privatePayload": "q".repeat(300)+"CAFÉ"}),
        )];
        for source in 1..=40 {
            events.push(event(source, "URL_REQUEST", "URL_REQUEST_START_JOB", "PHASE_BEGIN", 1,
                json!({"url":"https://example.invalid/","source_dependency":{"id":100,"type":"HTTP2_SESSION"}})));
            events.push(event(
                source,
                "URL_REQUEST",
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "PHASE_NONE",
                2,
                json!({"headers":["HTTP/1.1 200 OK"]}),
            ));
        }
        let late = events.len();
        events.push(event(
            100,
            "HTTP2_SESSION",
            "HTTP2_SESSION",
            "PHASE_END",
            3,
            json!({}),
        ));
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            2,
            "fixture",
            &AtomicBool::new(false),
            &|_, _| {},
            false,
        )
        .unwrap();
        let evidence = imported.netlog_evidence.unwrap();
        let page = evidence.events(
            &NetlogEventQuery {
                search: Some("9:1".into()),
                ..NetlogEventQuery::default()
            },
            |_| true,
        );
        assert_eq!(page.events[0].index, 0);
        assert_eq!(page.events[0].requests.len(), 32);
        assert!(page.events[0].requests_limited);
        let next = evidence.events(
            &NetlogEventQuery {
                records: vec![0],
                request_offset: 32,
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(next.events[0].requests.len(), 8);
        assert!(!next.events[0].requests_limited);
        assert!(
            next.events[0]
                .requests
                .iter()
                .any(|link| link.original_id == "9:1")
        );
        for (end, count) in [("café", 1), ("abc", 0)] {
            let page = evidence.events(
                &NetlogEventQuery {
                    search: Some("Q".repeat(300) + end),
                    include_original: true,
                    ..Default::default()
                },
                |_| true,
            );
            assert_eq!(page.events.len(), count);
        }
        assert!(!page.events.iter().any(|event| event.index == late));
        assert!(
            !page.events[0]
                .requests
                .iter()
                .any(|request| request.original_id == "9:1")
        );
    }

    #[test]
    fn netlog_trace_links_keep_scoped_display_ids_and_distinct_targets() {
        let events: Vec<_> = [5,7].into_iter().flat_map(|pid| [
            json!({"cat":"netlog","pid":pid,"id":"0x10","name":"SOCKET_ALIVE","ph":"I","ts":10,
                "args":{"source_type":"SOCKET","params":{"host":"asset.example"}}}),
            json!({"cat":"netlog","pid":pid,"id":"0x20","name":"URL_REQUEST_START_JOB","ph":"I","ts":20,
                "args":{"source_type":"URL_REQUEST","params":{"url":"https://asset.example/",
                    "source_dependency":{"id":"0x10","type":"SOCKET"}}}}),
            json!({"cat":"netlog","pid":pid,"id":"0x20","name":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","ph":"I","ts":30,
                "args":{"source_type":"URL_REQUEST","params":{"headers":["HTTP/1.1 200 OK"]}}}),
        ]).collect();
        let mut capture = super::super::import_fixture(
            &json!({"traceEvents":events}),
            2,
            "scoped-links",
            &AtomicBool::default(),
            &|_, _| {},
            true,
        )
        .unwrap();
        let evidence = capture.netlog_evidence.unwrap();
        let page = evidence.events(
            &NetlogEventQuery {
                group_sources: true,
                source_ids: vec!["0x20".into()],
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(page.total, 2);
        let mut targets = HashSet::new();
        for event in &page.events {
            let scope = event.source_scope.as_deref().unwrap();
            let expected = format!("0x10 ({scope})");
            let link = &event.dependencies[0];
            assert!(targets.insert(link.source_id));
            assert_eq!(link.source_display_id.as_deref(), Some(expected.as_str()));
            let row = serde_json::to_value(event).unwrap();
            assert_eq!(row["sourceInfo"]["related"][0]["sourceDisplayId"], expected);
            let target = evidence.events(
                &NetlogEventQuery {
                    source_id: Some(link.source_id),
                    ..Default::default()
                },
                |_| true,
            );
            assert_eq!(target.events[0].source_scope, event.source_scope);
            assert!(
                capture.context["netlog"]["connections"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|source| source["sourceId"] == link.source_id
                        && source["sourceDisplayId"] == expected)
            );
        }
        redact_netlog_context(&mut capture.context);
        assert!(!capture.context.to_string().contains("sourceDisplayId"));
    }

    fn netlog_step_activity() -> [Value; 11] {
        [
            event(
                28,
                "URL_REQUEST",
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                72_000_000,
                json!({"url":"https://test.invalid/start","method":"GET"}),
            ),
            event(
                28,
                "URL_REQUEST",
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "PHASE_NONE",
                72_000_001,
                json!({"headers":["HTTP/1.1 302 Found","Location: /api/checkout"]}),
            ),
            event(
                28,
                "URL_REQUEST",
                "URL_REQUEST_REDIRECTED",
                "PHASE_NONE",
                72_000_002,
                json!({"location":"https://test.invalid/api/checkout"}),
            ),
            event(
                28,
                "URL_REQUEST",
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                72_000_003,
                json!({"url":"https://test.invalid/api/checkout?omitted=yes","method":"GET"}),
            ),
            event(
                29,
                "SOCKET",
                "TCP_CONNECT_ATTEMPT",
                "PHASE_BEGIN",
                72_000_004,
                json!({}),
            ),
            event(
                29,
                "SOCKET",
                "TCP_CONNECT_ATTEMPT",
                "PHASE_END",
                72_000_005,
                json!({"net_error":-102}),
            ),
            event(
                30,
                "DNS_TRANSACTION",
                "DNS_TRANSACTION",
                "PHASE_BEGIN",
                72_000_006,
                json!({}),
            ),
            event(
                29,
                "SOCKET",
                "SOCKET_BYTES_SENT",
                "PHASE_NONE",
                72_000_007,
                json!({"byte_count":30}),
            ),
            event(
                29,
                "SOCKET",
                "SOCKET_BYTES_RECEIVED",
                "PHASE_NONE",
                72_000_008,
                json!({"byte_count":80}),
            ),
            event(
                28,
                "URL_REQUEST",
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "PHASE_NONE",
                72_000_009,
                json!({"headers":["HTTP/1.1 503 Unavailable"]}),
            ),
            event(
                28,
                "URL_REQUEST",
                "REQUEST_ALIVE",
                "PHASE_END",
                72_000_010,
                json!({}),
            ),
        ]
    }

    #[test]
    fn netlog_request_results_do_not_count_retries_and_zoom_preserves_every_series() {
        let events = netlog_step_activity();
        let imported = super::super::import_fixture(
            &json!({"constants":{"logCaptureMode":"Default","logFormatVersion":1},"events":events}),
            1,
            "step-results",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let summary = &imported.context["netlog"];
        assert_eq!(summary["requestSourceCount"], 1);
        assert_eq!(summary["outcomes"], json!({"redirect":1,"httpError":1}));
        assert_eq!(summary["diagnosticGroups"]["TCP_CONNECT_ATTEMPT (-102)"], 1);
        assert_eq!(summary["browser"][0]["value"], "Default");
        assert_eq!(summary["browser"][1]["value"], "1");
        let evidence = imported.netlog_evidence.unwrap();
        let mut query = NetlogEventQuery {
            group_sources: true,
            search: Some("/API/checkout".into()),
            request_outcome: Some("httpError".into()),
            ..Default::default()
        };
        let page = evidence.events(&query, |_| true);
        assert_eq!(page.events.len(), 1);
        let info = serde_json::to_value(&page.events[0]).unwrap();
        assert_eq!(
            info["sourceInfo"]["hops"][1]["destination"],
            "GET /api/checkout"
        );
        query.request_outcome = Some("redirect".into());
        assert!(evidence.events(&query, |_| true).events.is_empty());
        let zoom = evidence
            .events(
                &NetlogEventQuery {
                    timeline_only: true,
                    start_ms: Some(72_000_000.0),
                    end_ms: Some(72_000_010.0),
                    ..Default::default()
                },
                |_| true,
            )
            .activity
            .unwrap();
        let totals: [u64; 7] = std::array::from_fn(|i| zoom.bins.values().map(|row| row[i]).sum());
        assert_eq!(totals, [2, 1, 1, 80, 30, 1, 10]);
    }

    #[test]
    fn netlog_step_search_keeps_the_matching_id_when_the_path_is_shortened() {
        let mut events = netlog_step_activity();
        events[3]["params"]["url"] = Value::String(format!(
            "https://test.invalid/{}/checkout/{}/receipt",
            "a".repeat(180),
            "b".repeat(180)
        ));
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            1,
            "step-search",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let evidence = imported.netlog_evidence.unwrap();
        for (search, id) in [("28:1", "28:1"), ("28:2", "28:2"), ("/CHECKOUT/", "28:2")] {
            let page = evidence.events(
                &NetlogEventQuery {
                    group_sources: true,
                    search: Some(search.into()),
                    ..Default::default()
                },
                |_| true,
            );
            let row = page
                .events
                .iter()
                .find(|event| event.source_id == Some(28))
                .unwrap();
            let info = &serde_json::to_value(row).unwrap()["sourceInfo"];
            assert_eq!(info["matchingRequestIds"], json!([id]));
            let label = info["hops"][1]["destination"].as_str().unwrap();
            assert!(label.contains('…'));
            assert!(!label.contains("checkout"));
        }
    }

    #[test]
    fn netlog_source_match_navigation_visits_each_term_in_time_order() {
        let mut untimed = event(7, "SOCKET", "LAST_RED", "PHASE_NONE", 0, json!({}));
        untimed.as_object_mut().unwrap().remove("time");
        let document = json!({"constants":{}, "events":[
            untimed,
            event(7, "SOCKET", "RED", "PHASE_NONE", 3, json!({})),
            event(7, "SOCKET", "BLUE", "PHASE_NONE", 1, json!({})),
            event(7, "SOCKET", "UNRELATED", "PHASE_NONE", 2, json!({})),
            event(7, "SOCKET", "BLUE", "PHASE_NONE", 3, json!({})),
            event(8, "SOCKET", "BLUE", "PHASE_NONE", 4, json!({})),
            event(9, "SOCKET", "RED_BLUE", "PHASE_NONE", 5, json!({})),
            event(9, "SOCKET", "EXCLUDED", "PHASE_NONE", 6, json!({})),
            event(10, "SOCKET", "RED", "PHASE_NONE", 7, json!({})),
            event(10, "SOCKET", "RED_BLUE", "PHASE_NONE", 9, json!({})),
            event(10, "SOCKET", "RED_BLUE", "PHASE_NONE", 8, json!({}))
        ]});
        for disk in [false, true] {
            let evidence = super::super::import_fixture(
                &document,
                1,
                "source-matches",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap()
            .netlog_evidence
            .unwrap();
            let records = |query| {
                evidence
                    .events(&serde_json::from_value(query).unwrap(), |_| true)
                    .events
                    .iter()
                    .map(|event| event.index)
                    .collect::<Vec<_>>()
            };
            for (first, second) in [("RED", "BLUE"), ("BLUE", "RED")] {
                let mut query = json!({"groupSources":true,"search":first,
                    "window":{"terms":[second],"exclude":["EXCLUDED"]}});
                assert_eq!(records(query.clone()), [2, 10]);
                query["groupSources"] = json!(false);
                query["chronological"] = json!(true);
                assert_eq!(records(query.clone()), [6, 10, 9]);
                query["window"]["sourceMatches"] = json!(true);
                query["sourceId"] = json!(7);
                assert_eq!(records(query.clone()), [2, 1, 4, 0]);
                query["sourceId"] = json!(8);
                assert_eq!(records(query.clone()), Vec::<usize>::new());
                query["sourceId"] = json!(9);
                assert_eq!(records(query.clone()), Vec::<usize>::new());
                query["sourceId"] = json!(10);
                assert_eq!(records(query), [10, 9]);
            }
        }
    }

    #[test]
    fn netlog_window_sorts_trace_sources_by_displayed_id_across_scopes() {
        let socket = |id: &str, pid| {
            json!({
                "cat":"netlog","pid":pid,"id":id,"name":"SOCKET_ALIVE","ph":"I","ts":10,
                "args":{"source_type":"SOCKET","params":{}}
            })
        };
        let document = json!({"traceEvents":[
            socket("0x10", 2), socket("0x2", 1), socket("0x2", 2), socket("0x3", 1)
        ]});
        for disk in [false, true] {
            let evidence = super::super::import_fixture(
                &document,
                1,
                "sort-trace-id",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap()
            .netlog_evidence
            .unwrap();
            for (sort, expected) in [
                ("id", ["0x2", "0x2", "0x3", "0x10"]),
                ("-id", ["0x10", "0x3", "0x2", "0x2"]),
            ] {
                let mut distinct = HashSet::new();
                for (start, id) in expected.into_iter().enumerate() {
                    let page = evidence.events(&serde_json::from_value(json!({
                        "window":{"start":start}, "sourceSort":sort, "groupSources":true, "limit":1
                    })).unwrap(), |_|true);
                    assert_eq!(page.matched, Some(4));
                    let row = &page.events[0];
                    assert_eq!(row.source_original_id.as_deref(), Some(id));
                    assert!(distinct.insert(row.source_id));
                }
            }
        }
    }

    #[test]
    fn netlog_window_marks_redirect_steps_independently_of_term_order() {
        let mut events = netlog_step_activity().to_vec();
        events.push(event(
            44,
            "URL_REQUEST",
            "URL_REQUEST_START_JOB",
            "PHASE_BEGIN",
            72_000_050,
            json!({"url":"https://test.invalid/api/pay","method":"GET"}),
        ));
        let document = json!({"constants":{}, "events":events});
        for disk in [false, true] {
            let evidence = super::super::import_fixture(
                &document,
                2,
                "sort-redirect",
                &AtomicBool::default(),
                &|_, _| {},
                disk,
            )
            .unwrap()
            .netlog_evidence
            .unwrap();
            let query = |search: &str, term: &str, sort: &str| {
                let page = evidence.events(
                    &serde_json::from_value(json!({
                        "window":{"terms":[term]}, "search":search, "sourceSort":sort,
                        "groupSources":true, "sourceTypes":["URL_REQUEST"]
                    }))
                    .unwrap(),
                    |_| true,
                );
                serde_json::to_value(page.events).unwrap()
            };
            for (first, second) in [
                ("URL_REQUEST_START_JOB", "/checkout"),
                ("/checkout", "URL_REQUEST_START_JOB"),
                ("test.invalid", "/checkout"),
                ("/checkout", "test.invalid"),
            ] {
                let rows = query(first, second, "id");
                assert_eq!(
                    rows[0]["sourceInfo"]["matchingRequestIds"],
                    json!(["28:2"]),
                    "{first} {second}"
                );
            }
            let both = query("/start", "/checkout", "id");
            assert_eq!(
                both[0]["sourceInfo"]["matchingRequestIds"],
                json!(["28:1", "28:2"])
            );
            for (sort, expected) in [("desc", [28, 44]), ("-desc", [44, 28])] {
                let rows = query("/api/", "URL_REQUEST_START_JOB", sort);
                assert_eq!(rows[0]["sourceId"], expected[0]);
                assert_eq!(rows[1]["sourceId"], expected[1]);
            }
        }
    }

    #[test]
    fn netlog_sort_uses_the_whole_filtered_set_and_leaves_unknown_spans_last() {
        let mut events = vec![event(99, "OTHER", "OTHER", "PHASE_NONE", 1, json!({}))];
        for id in 1..=55 {
            events.push(event(
                id,
                "SOCKET",
                "SOCKET_ALIVE",
                "PHASE_BEGIN",
                id,
                json!({}),
            ));
            if id > 1 {
                events.push(event(
                    id,
                    "SOCKET",
                    "SOCKET_ALIVE",
                    "PHASE_END",
                    id * 2,
                    json!({}),
                ));
            }
        }
        let evidence = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            1,
            "sort",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap()
        .netlog_evidence
        .unwrap();
        let mut query = NetlogEventQuery {
            group_sources: true,
            source_types: vec!["SOCKET".into()],
            source_sort: Some("-duration".into()),
            count_matches: true,
            ..Default::default()
        };
        let first = evidence.events(&query, |_| true);
        assert_eq!(first.matched, Some(55));
        assert_eq!(first.events[0].source_id, Some(55));
        let window = |start| {
            evidence.events(
                &NetlogEventQuery {
                    window: Some(crate::netlog_evidence::WindowRequest {
                        start,
                        ..Default::default()
                    }),
                    ..query.clone()
                },
                |_| true,
            )
        };
        let tail = window(50);
        assert_eq!(tail.matched, Some(55));
        assert_eq!(
            tail.events
                .iter()
                .map(|row| row.source_id.unwrap())
                .collect::<Vec<_>>(),
            [5, 4, 3, 2, 1]
        );
        query.after = first.next_cursor;
        let second = evidence.events(&query, |_| true);
        assert_eq!(second.events.len(), 5);
        assert_eq!(second.events[4].source_id, Some(1));
        query.after = None;
        query.before = second.previous_cursor;
        let previous = evidence.events(&query, |_| true);
        assert_eq!(previous.events[0].source_id, Some(55));
        query.before = None;
        query.source_sort = Some("duration".into());
        assert_eq!(
            evidence.events(&query, |_| true).events[0].source_id,
            Some(2)
        );
        query.source_sort = Some("-records".into());
        assert_eq!(
            evidence.events(&query, |_| true).events[0].source_id,
            Some(2)
        );
        query.source_sort = Some("start".into());
        assert_eq!(
            evidence.events(&query, |_| true).events[0].source_id,
            Some(1)
        );
    }

    #[test]
    fn netlog_zoom_does_not_extend_past_the_selected_interval() {
        let events: Vec<_> = [0, 65, 127, 128]
            .into_iter()
            .map(|tick| event(1, "SOCKET", "SOCKET_ALIVE", "PHASE_NONE", tick, json!({})))
            .collect();
        let imported = super::super::import_fixture(
            &json!({"constants":{},"events":events}),
            2,
            "zoom",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let evidence = imported.netlog_evidence.unwrap();
        let zoom = evidence
            .events(
                &NetlogEventQuery {
                    timeline_only: true,
                    start_ms: Some(64.0),
                    end_ms: Some(128.0),
                    ..Default::default()
                },
                |_| true,
            )
            .activity
            .unwrap();
        assert_eq!(zoom.width, 2);
        assert_eq!(zoom.bins.keys().copied().collect::<Vec<_>>(), [64, 126]);
    }

    #[test]
    fn netlog_origin_excludes_preexisting_requests_and_retains_signed_history() {
        for origin in [0u32, 72_000_000] {
            let events = [
                event(
                    1,
                    "URL_REQUEST",
                    "REQUEST_ALIVE",
                    "PHASE_BEGIN",
                    0,
                    json!({"load_state":1,"is_pending":true}),
                ),
                event(
                    2,
                    "SOCKET",
                    "SOCKET_ALIVE",
                    "PHASE_BEGIN",
                    u64::from(origin),
                    json!({}),
                ),
                event(
                    2,
                    "SOCKET",
                    "SOCKET_ALIVE",
                    "PHASE_END",
                    u64::from(origin + 3176),
                    json!({}),
                ),
                event(3, "SOCKET", "SOCKET_ALIVE", "PHASE_BEGIN", 0, json!({})),
            ];
            let imported = super::super::import_fixture(
                &json!({"constants":{},"events":events}),
                2,
                "origin",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap();
            let summary = &imported.context["netlog"];
            assert_eq!(summary["captureStartMs"].as_f64(), Some(f64::from(origin)));
            assert_eq!(
                summary["captureEndMs"].as_f64(),
                Some(f64::from(origin + 3176))
            );
            assert_eq!(
                summary["earlierEventCount"],
                if origin == 0 { 1 } else { 2 }
            );
            assert_eq!(summary["intervalMs"], 128);
            let evidence = imported.netlog_evidence.unwrap();
            let detail = evidence
                .events(
                    &NetlogEventQuery {
                        timeline_only: true,
                        start_ms: Some(f64::from(origin)),
                        end_ms: Some(f64::from(origin + 100)),
                        ..Default::default()
                    },
                    |_| true,
                )
                .activity
                .unwrap();
            assert_eq!(detail.width, 1);
            assert_eq!(detail.bins.len(), 1);
            let earlier = evidence.events(
                &NetlogEventQuery {
                    earlier_only: true,
                    ..Default::default()
                },
                |_| true,
            );
            assert_eq!(earlier.events.len(), if origin == 0 { 1 } else { 2 });
            let page = evidence.events(&NetlogEventQuery::default(), |_| true);
            assert!(page.events[0].already_active);
            assert_eq!(page.events[0].offset_ms, Some(-f64::from(origin)));
            assert_eq!(page.events[1].offset_ms, Some(0.0));
        }
    }

    #[test]
    fn netlog_complete_span_extends_observed_time_without_counting_a_second_record() {
        let imported = super::super::import_fixture(
            &json!({"traceEvents": [
                {"cat":"netlog","pid":5,"id":"0x10","name":"SSL_CONNECT","ph":"X",
                 "ts":12_500,"dur":250_000,"args":{"source_type":"SOCKET","params":{"net_error":0}}},
                {"cat":"netlog","pid":5,"id":"0x20","name":"DNS_TRANSACTION","ph":"X",
                 "ts":14_000,"dur":0,"args":{"source_type":"DNS_TRANSACTION","params":{"net_error":-105}}}
            ]}),
            2,
            "complete-timing",
            &AtomicBool::default(),
            &|_, _| {},
            true,
        ).unwrap();
        let summary = &imported.context["netlog"];
        assert_eq!(summary["captureStartMs"], 12.5);
        assert_eq!(summary["captureEndMs"], 262.5);
        assert_eq!(summary["eventCount"], 2);
        assert_eq!(summary["failedEventCount"], 1);
        let bins = summary["activity"].as_object().unwrap();
        assert_eq!(
            bins.values()
                .map(|bin| bin[6].as_u64().unwrap())
                .sum::<u64>(),
            2
        );
        let width = summary["intervalMs"].as_i64().unwrap();
        assert!(bins.contains_key(&(12 + 250 / width * width).to_string()));
        assert!(bins.len() <= 48);

        let page = imported.netlog_evidence.unwrap().events(
            &NetlogEventQuery {
                group_sources: true,
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(page.total, 2);
        let socket = page
            .events
            .iter()
            .find(|event| event.source_type == "SOCKET")
            .unwrap();
        assert_eq!(socket.duration_ms, Some(250.0));
        let info = serde_json::to_value(&socket.source_info).unwrap();
        assert_eq!(info["count"], 1);
        assert_eq!(info["startMs"], 12.5);
        assert_eq!(info["endMs"], 262.5);
        assert_eq!(info["outcome"], "Connected");
        let lookup = page.events.iter().find(|event| event.failed).unwrap();
        assert_eq!(lookup.duration_ms, Some(0.0));
        let info = serde_json::to_value(&lookup.source_info).unwrap();
        assert_eq!(info["startMs"], 14.0);
        assert_eq!(info["endMs"], 14.0);
        assert_eq!(info["outcome"], Value::Null);
    }

    #[test]
    fn netlog_diagnostics_index_one_original_record_for_a_complete_span() {
        let begin = json!({
            "cat": "netlog", "pid": 5, "id": "0x1", "name": "SSL_CONNECT",
            "ph": "X", "ts": 12500, "dur": 1000,
            "args": {"source_type": "SOCKET", "params": {"version": "TLS 1.3", "cipher_suite": 4865}}
        });
        let request = json!({
            "cat":"netlog", "pid":5,"id":"0x2","name":"URL_REQUEST_START_JOB","ph":"I","ts":12000,
            "args":{"source_type":"URL_REQUEST","params":{"url":"https://example.invalid/",
                    "source_dependency":{"id":"0x1","type":"SOCKET"}}}
        });
        let late_span = json!({
            "cat": "netlog", "pid": 5, "id": "0x1", "name": "SSL_CONNECT",
            "ph": "X", "ts": 13000, "dur": 20000,
            "args": {"source_type": "SOCKET", "params": {"net_error": -107}}
        });
        let response = json!({
            "cat": "netlog", "pid": 5, "id": "0x2", "name": "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
            "ph": "I", "ts": 15000,
            "args": {"source_type": "URL_REQUEST", "params": {"headers": ["HTTP/1.1 200 OK"]}}
        });
        let late_attempt = json!({
            "cat": "netlog", "pid": 5, "id": "0x1", "name": "TCP_CONNECT_ATTEMPT",
            "ph": "X", "ts": 14000, "dur": 20000,
            "args": {"source_type": "SOCKET", "params": {"os_error": 10060}}
        });
        let mut document =
            json!({"traceEvents":[{},{},{},begin,request,late_span,response,late_attempt]});
        let import = |document: &Value| {
            super::super::import_fixture(
                document,
                5,
                "complete-span",
                &AtomicBool::new(false),
                &|_, _| {},
                true,
            )
            .unwrap()
        };
        let imported = import(&document);
        assert_eq!(imported.context["netlog"]["eventCount"], 5);
        assert_eq!(imported.context["netlog"]["captureEndMs"], 34.0);
        let transport = &imported.sessions[0].performance.transports[0];
        assert_eq!(transport.tls_version.as_deref(), Some("TLS 1.3"));
        assert_eq!(transport.cipher.as_deref(), Some("4865"));
        assert_eq!(
            transport.outcome,
            transmog_core::performance::TransportOutcome::Connected
        );
        let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
        let evidence = imported.netlog_evidence.unwrap();
        let page = evidence.events(&NetlogEventQuery::default(), |_| true);
        assert_eq!(page.total, 5);
        assert_eq!(page.events[0].phase, "PHASE_COMPLETE");
        assert_eq!(page.events[0].source_original_id.as_deref(), Some("0x1"));
        assert_eq!(page.events[0].original_record_index, Some(3));
        let original: Value = serde_json::from_str(&evidence.raw_event(0).unwrap().json).unwrap();
        assert_eq!(original["dur"], 1000);
        assert!(evidence.raw_event(5).is_none());
        let context = evidence
            .request_context("2:1", &exchange, &AtomicBool::default())
            .unwrap();
        assert!(context.timings.iter().any(
            |finding| finding.records == [0] && finding.detail.contains("Shared setup 1.0 ms")
        ));
        assert!(context.timings.iter().any(|finding| {
            finding.records == [2]
                && finding.title == "TLS handshake"
                && !finding.detail.contains("setup")
                && !finding.detail.contains("Network error")
        }));
        assert!(
            context
                .connections
                .iter()
                .all(|finding| finding.records != [2])
        );
        assert_eq!(
            context.outcome.unwrap().title,
            "The browser received HTTP 200."
        );
        assert!(page.events[2].failed);
        assert!(page.events[4].failed);

        // The attempt begins before the request and times out while the request
        // waits for headers. Only its completion belongs in the outcome.
        document["traceEvents"][7]["ts"] = json!(11000);
        document["traceEvents"][7]["dur"] = json!(3000);
        let imported = import(&document);
        let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
        let context = imported
            .netlog_evidence
            .unwrap()
            .request_context("2:1", &exchange, &AtomicBool::default())
            .unwrap();
        let outcome = context.outcome.unwrap();
        assert_eq!(
            outcome.title,
            "A related connection attempt timed out. The browser received HTTP 200."
        );
        assert_eq!(outcome.records, [4, 3]);
    }

    #[test]
    fn netlog_complete_certificate_spans_apply_results_at_the_recorded_end() {
        let leaf = include_str!("../tests/fixtures/certificates/leaf.pem");
        let connection = json!({
            "cat": "netlog", "pid": 5, "id": "0x1", "name": "SSL_CONNECT",
            "ph": "X", "ts": 12000, "dur": 2000,
            "args": {"source_type": "SOCKET", "params": {
                "version": "TLS 1.3", "cipher_suite": 4865,
                "source_dependency": {"id": "0x3", "type": "CERT_VERIFIER_JOB"}
            }}
        });
        let request = json!({
            "cat": "netlog", "pid": 5, "id": "0x2", "name": "URL_REQUEST_START_JOB",
            "ph": "I", "ts": 11000, "args": {"source_type":"URL_REQUEST", "params": {
                "url": "https://example.invalid/",
                "source_dependency": {"id":"0x1","type":"SOCKET"}
            }}
        });
        let verified = json!({
            "cat": "netlog", "pid": 5, "id": "0x3", "name": "CERT_VERIFIER_JOB",
            "ph": "X", "ts": 12500, "dur": 1000,
            "args": {"source_type": "CERT_VERIFIER_JOB", "params": {
                "verified_cert": {"certificates": [leaf]}
            }}
        });
        let too_late = json!({
            "cat": "netlog", "pid": 5, "id": "0x3", "name": "CERT_VERIFIER_JOB",
            "ph": "X", "ts": 14500, "dur": 20000,
            "args": {"source_type": "CERT_VERIFIER_JOB", "params": {"net_error": -202}}
        });
        let response = json!({
            "cat": "netlog", "pid": 5, "id": "0x2", "name": "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
            "ph": "I", "ts": 15000,
            "args": {"source_type": "URL_REQUEST", "params": {"headers": ["HTTP/1.1 200 OK"]}}
        });
        let imported = super::super::import_fixture(
            &json!({"traceEvents": [connection, request, verified, too_late, response]}),
            5,
            "complete-verification",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
        let tls = imported.sessions[0].performance.transports[0]
            .tls
            .as_ref()
            .unwrap();
        assert_eq!(
            tls.verification,
            Some(transmog_core::VerificationResult::Verified)
        );
        assert_eq!(tls.server_chain.len(), 1);
        assert_eq!(tls.errors, [] as [String; 0]);

        let evidence = imported.netlog_evidence.unwrap();
        let context = evidence
            .request_context("2:1", &exchange, &AtomicBool::default())
            .unwrap();
        assert_eq!(context.certificates.len(), 1);
        assert_eq!(context.certificates[0].records, [2]);
        let page = evidence.events(&NetlogEventQuery::default(), |_| true);
        assert!(page.events[3].failed);
    }

    #[test]
    fn netlog_complete_start_job_failure_uses_the_span_end_as_the_outcome_time() {
        let failure = json!({
            "cat": "netlog", "pid": 5, "id": "0x1", "name": "URL_REQUEST_START_JOB",
            "ph": "X", "ts": 1000, "dur": 4000,
            "args": {"source_type": "URL_REQUEST", "params": {
                "url": "https://example.invalid/", "net_error": -105
            }}
        });
        let imported = super::super::import_fixture(
            &json!({"traceEvents": [failure]}),
            5,
            "complete-start-failure",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
        assert_eq!(
            imported.entries[&exchange].timings["NetLog elapsed (ms)"],
            "4"
        );
        let context = imported
            .netlog_evidence
            .unwrap()
            .request_context("1:1", &exchange, &AtomicBool::default())
            .unwrap();
        let outcome = context.outcome.unwrap();
        assert_eq!(outcome.title, "The browser recorded a request failure.");
        assert!(outcome.detail.contains("+4.0 ms from request start"));
        assert_eq!(outcome.records, [0]);
    }

    #[test]
    fn netlog_complete_request_lifetime_failure_keeps_partial_body_unavailable() {
        let imported = super::super::import_fixture(
            &json!({"traceEvents": [
                {"cat":"netlog","pid":5,"id":"0x1","name":"REQUEST_ALIVE","ph":"X",
                    "ts":0,"dur":6000,"args":{"source_type":"URL_REQUEST","params":{"net_error":-101}}},
                {"cat":"netlog","pid":5,"id":"0x1","name":"URL_REQUEST_START_JOB","ph":"I",
                    "ts":1000,"args":{"params":{"url":"https://example.invalid/"}}},
                {"cat":"netlog","pid":5,"id":"0x1","name":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","ph":"I",
                    "ts":2000,"args":{"params":{"headers":["HTTP/1.1 200 OK"]}}},
                {"cat":"netlog","pid":5,"id":"0x1","name":"URL_REQUEST_JOB_FILTERED_BYTES_READ","ph":"I",
                    "ts":3000,"args":{"params":{"byte_count":1,"bytes":"YQ=="}}}
            ]}),
            5,
            "complete-lifetime-failure",
            &AtomicBool::default(),
            &|_, _| {},
            false,
        )
        .unwrap();
        assert_eq!(imported.bodies[0].observed, 1);
        assert!(!imported.bodies[0].complete);
        let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
        let context = imported
            .netlog_evidence
            .unwrap()
            .request_context("1:1", &exchange, &AtomicBool::default())
            .unwrap();
        let outcome = context.outcome.unwrap();
        assert_eq!(outcome.title, "The browser recorded a request failure.");
        assert!(outcome.detail.contains("+5.0 ms from request start"));
        assert_eq!(outcome.records, [0]);
        assert_eq!(context.observations["outcome"]["status"], 200);
    }

    #[test]
    fn netlog_complete_tls_read_error_uses_its_end_within_the_socket_lease() {
        let mut log = json!({"traceEvents": [
            {"cat":"netlog","pid":5,"id":"0x1","name":"URL_REQUEST_START_JOB","ph":"I","ts":1000,
                "args":{"source_type":"URL_REQUEST","params":{"url":"https://example.invalid/"}}},
            {"cat":"netlog","pid":5,"id":"0x2","name":"SOCKET_POOL_BOUND_TO_SOCKET","ph":"I","ts":2000,
                "args":{"source_type":"HTTP_STREAM_JOB","params":{"source_dependency":{"id":"0x3","type":"SOCKET"}}}},
            {"cat":"netlog","pid":5,"id":"0x3","name":"SOCKET_IN_USE","ph":"X","ts":4100,"dur":3900,
                "args":{"source_type":"SOCKET","params":{"source_dependency":{"id":"0x2","type":"HTTP_STREAM_JOB"}}}},
            {"cat":"netlog","pid":5,"id":"0x1","name":"HTTP_STREAM_REQUEST_BOUND_TO_JOB","ph":"I","ts":4000,
                "args":{"params":{"source_dependency":{"id":"0x2","type":"HTTP_STREAM_JOB"}}}},
            {"cat":"netlog","pid":5,"id":"0x1","name":"HTTP_TRANSACTION_SEND_REQUEST_HEADERS","ph":"I","ts":4100,
                "args":{"params":{"line":"GET / HTTP/1.1","headers":[]}}},
            {"cat":"netlog","pid":5,"id":"0x1","name":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","ph":"I","ts":5000,
                "args":{"params":{"headers":["HTTP/1.1 200 OK"]}}},
            {"cat":"netlog","pid":5,"id":"0x3","name":"SSL_READ_ERROR","ph":"X","ts":5500,
                "args":{"params":{"net_error":-107,"ssl_lib_error":10}}},
            {"cat":"netlog","pid":5,"id":"0x1","name":"FAILED","ph":"I","ts":7000,
                "args":{"params":{"net_error":-107}}},
            {"cat":"netlog","pid":5,"id":"0x4","name":"SOCKET_POOL_BOUND_TO_SOCKET","ph":"I","ts":2700,
                "args":{"source_type":"HTTP_STREAM_JOB","params":{"source_dependency":{"id":"0x3","type":"SOCKET"}}}},
            {"cat":"netlog","pid":5,"id":"0x3","name":"SOCKET_IN_USE","ph":"X","ts":2800,"dur":1200,
                "args":{"params":{"source_dependency":{"id":"0x4","type":"HTTP_STREAM_JOB"}}}},
            {"cat":"netlog","pid":5,"id":"0x3","name":"TCP_CONNECT","ph":"I","ts":1100,
                "args":{"source_type":"SOCKET","params":{}}}
        ]});
        for (start, duration, in_lease, response_headers) in [
            (5500, 1000, true, true),
            (5500, 4500, false, true),
            (3500, 3000, false, true),
            (5500, 1000, true, false),
        ] {
            log["traceEvents"][6]["ts"] = json!(start);
            log["traceEvents"][6]["dur"] = json!(duration);
            let error_record = if response_headers {
                6
            } else {
                // The browser releases the socket after the read failure and
                // before reporting the error on the request.
                log["traceEvents"][2]["dur"] = json!(2500);
                log["traceEvents"].as_array_mut().unwrap().remove(5);
                5
            };
            let imported = super::super::import_fixture(
                &log,
                5,
                "complete-read-error",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap();
            let exchange = format!("{:032x}", imported.sessions[0].exchange_id.0);
            let evidence = imported.netlog_evidence.unwrap();
            let context = evidence
                .request_context("1:1", &exchange, &AtomicBool::default())
                .unwrap();
            let failure = context
                .connections
                .iter()
                .find(|finding| finding.records == [error_record]);
            assert_eq!(failure.is_some(), in_lease, "{start}, {duration}");
            if let Some(failure) = failure {
                assert_eq!(failure.title, "TLS response read failed");
                assert!(failure.detail.contains("+5.5 ms from request start"));
            }
            let page = evidence.events(
                &NetlogEventQuery {
                    original_request_id: Some("1:1".into()),
                    records: vec![error_record],
                    ..NetlogEventQuery::default()
                },
                |_| true,
            );
            assert_eq!(page.events.len(), usize::from(in_lease));
            if in_lease {
                // A socket can contribute both shared setup and a later
                // response failure directly owned by this request.
                let query = |grouped| {
                    let filters = json!({
                        "originalRequestId": "1:1",
                        "window": {"direct": true},
                        "chronological": true,
                        "groupSources": grouped,
                        "sourceTypes": ["SOCKET"]
                    });
                    evidence.events(&serde_json::from_value(filters).unwrap(), |_| true)
                };
                let direct = query(false);
                assert!(direct.events.iter().any(|e| e.index == error_record));
                let grouped = query(true);
                assert_eq!(
                    grouped.events.first().map(|e| e.index),
                    Some(direct.events[0].index)
                );
            }
        }
    }

    #[test]
    fn netlog_complete_request_lifetime_links_both_redirect_hops() {
        let mut log = json!({"traceEvents": [
                {"cat":"netlog","pid":5,"id":"0x1","name":"REQUEST_ALIVE","ph":"X",
                    "ts":0,"dur":10000,"args":{"source_type":"URL_REQUEST","params":{"net_error":-101}}},
                {"cat":"netlog","pid":5,"id":"0x1","name":"URL_REQUEST_START_JOB","ph":"I",
                    "ts":1000,"args":{"params":{"url":"https://example.invalid/first"}}},
                {"cat":"netlog","pid":5,"id":"0x1","name":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","ph":"I",
                    "ts":2000,"args":{"params":{"headers":["HTTP/1.1 301 Moved Permanently","Location: https://example.invalid/second"]}}},
                {"cat":"netlog","pid":5,"id":"0x1","name":"URL_REQUEST_REDIRECTED","ph":"I",
                    "ts":3000,"args":{"params":{"location":"https://example.invalid/second"}}},
                {"cat":"netlog","pid":5,"id":"0x1","name":"URL_REQUEST_START_JOB","ph":"I",
                    "ts":5000,"args":{"params":{"url":"https://example.invalid/second"}}}
        ]});
        for failed in [true, false] {
            if !failed {
                log["traceEvents"][0]["args"]["params"] = json!({});
                log["traceEvents"].as_array_mut().unwrap().push(json!({
                    "cat":"netlog","pid":5,"id":"0x1","name":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                    "ph":"I","ts":8000,"args":{"params":{"headers":["HTTP/1.1 204 No Content"]}}
                }));
            }
            let imported = super::super::import_fixture(
                &log,
                5,
                "complete-lifetime-redirect",
                &AtomicBool::default(),
                &|_, _| {},
                false,
            )
            .unwrap();
            assert_eq!(imported.sessions.len(), 2);
            let exchange = format!("{:032x}", imported.sessions[1].exchange_id.0);
            let evidence = imported.netlog_evidence.unwrap();
            let context = evidence
                .request_context("1:2", &exchange, &AtomicBool::default())
                .unwrap();
            let outcome = context.outcome.unwrap();
            assert_eq!(outcome.records, [if failed { 0 } else { 5 }]);
            for query in [
                NetlogEventQuery {
                    original_request_id: Some("1:2".into()),
                    ..NetlogEventQuery::default()
                },
                NetlogEventQuery {
                    search: Some("1:2".into()),
                    ..NetlogEventQuery::default()
                },
            ] {
                let page = evidence.events(&query, |_| true);
                let original = page.events.iter().find(|event| event.index == 0).unwrap();
                let ids: Vec<_> = original
                    .requests
                    .iter()
                    .map(|link| link.original_id.as_str())
                    .collect();
                assert_eq!(ids, ["1:1", "1:2"]);
            }
        }
    }
}
