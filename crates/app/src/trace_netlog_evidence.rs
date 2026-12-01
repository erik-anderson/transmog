//! Interpret recorded browser events independently of retained HTTP heads and bodies.

use super::{
    DependencyDirection, IndexedEvent, Names, dependency_direction, header_lines, integer, number,
    recorded_status, redirect_status, source_id, synthetic_end,
};
use crate::AppError;
use crate::netlog_evidence::{
    NetlogCookieExclusion, NetlogDependency, NetlogEarlyHint, NetlogEvent, NetlogEvidence,
    NetlogField, NetlogRawEvent, NetlogRedirect, NetlogRequestEvidence, NetlogRequestRef,
    NetlogSummary, NetlogSummarySource,
};
use crate::traces::{invalid, unavailable};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_INDEXED_EVENTS: usize = 100_000;
const MAX_RAW_BYTES: usize = 16 * 1024 * 1024;
const MAX_RAW_EVENT_BYTES: usize = 32 * 1024;
const MAX_SUMMARY_SOURCES: usize = 128;
const MAX_SUMMARY_FIELDS: usize = 16;
const MAX_LINKED_REQUESTS: usize = 32;
const MAX_DEPENDENCIES_PER_REQUEST: usize = 128;
const MAX_REQUEST_EVIDENCE_BYTES: usize = 512 * 1024;
const MAX_HOP_OBSERVATIONS: usize = 32;

pub(super) struct Builder {
    evidence: NetlogEvidence,
    summary: NetlogSummary,
    request_dependencies: Vec<Vec<u64>>,
    request_evidence_bytes: usize,
}

impl Builder {
    pub(super) fn new(event_count: usize) -> Self {
        let retained_count = event_count.min(MAX_INDEXED_EVENTS);
        Self {
            evidence: NetlogEvidence {
                events: Vec::with_capacity(retained_count),
                raw: Vec::with_capacity(retained_count),
                exact_requests: vec![None; retained_count],
                source_requests: HashMap::new(),
                request_refs: Vec::new(),
                index_bytes: retained_count
                    * (size_of::<NetlogEvent>()
                        + size_of::<Option<NetlogRawEvent>>()
                        + size_of::<Option<usize>>()),
            },
            summary: NetlogSummary {
                event_count,
                ..NetlogSummary::default()
            },
            request_dependencies: Vec::new(),
            request_evidence_bytes: 0,
        }
    }

    pub(super) fn request<'a>(
        &mut self,
        names: &Names<'a>,
        exchange_id: &str,
        original_id: &str,
        hop: usize,
        events: &[IndexedEvent<'a>],
        next_url: Option<&str>,
    ) -> Result<(), AppError> {
        let request = self.evidence.request_refs.len();
        self.evidence.request_refs.push(NetlogRequestRef {
            id: exchange_id.into(),
            original_id: original_id.into(),
        });
        self.evidence.index_bytes +=
            size_of::<NetlogRequestRef>() + exchange_id.len() + original_id.len();
        let mut dependencies = Vec::new();
        for event in events {
            let Some(index) = event.index else { continue };
            if let Some(slot) = self.evidence.exact_requests.get_mut(index) {
                *slot = Some(request);
            }
            if dependency_direction(names.event(event)) == DependencyDirection::Forward
                && let Some(dependency) = source_id(&event["params"]["source_dependency"])
                && dependencies.len() < MAX_DEPENDENCIES_PER_REQUEST
                && !dependencies.contains(&dependency)
            {
                dependencies.push(dependency);
            }
        }
        self.request_dependencies.push(dependencies);
        if self.request_evidence_bytes >= MAX_REQUEST_EVIDENCE_BYTES {
            self.summary.request_evidence_limited = true;
            return Ok(());
        }
        let (row, limited) = request_evidence(names, hop, events, next_url);
        self.summary.request_evidence_limited |= limited;
        if !row.cookies.is_empty() || !row.redirects.is_empty() || !row.early_hints.is_empty() {
            let bytes = serde_json::to_vec(&row)
                .map_err(|_| invalid("The NetLog request evidence is invalid"))?
                .len()
                + original_id.len()
                + 4;
            self.request_evidence_bytes += bytes;
            if self.request_evidence_bytes <= MAX_REQUEST_EVIDENCE_BYTES {
                self.summary.requests.insert(original_id.into(), row);
            } else {
                self.summary.request_evidence_limited = true;
            }
        }
        Ok(())
    }

    pub(super) fn finish<'a>(
        mut self,
        events: &'a [Value],
        document: &Value,
        names: &Names<'a>,
        canceled: &AtomicBool,
        trace_events: bool,
    ) -> Result<(NetlogEvidence, NetlogSummary), AppError> {
        let mut scan = CaptureScan::default();
        let mut raw_remaining = MAX_RAW_BYTES;
        let recorded = events
            .iter()
            .filter(|event| !synthetic_end(event, trace_events));
        for (index, event) in recorded.enumerate() {
            if canceled.load(Ordering::Acquire) {
                return Err(unavailable("Trace import canceled"));
            }
            let kind = names.event(event);
            let source_type = names.source(&event["source"]);
            let phase = names.phase(event);
            let id = source_id(&event["source"]);
            let category = category(kind, source_type);
            let failed = failed(kind, &event["params"]);
            scan.count(kind, source_type, phase, id, category, failed);
            if index >= MAX_INDEXED_EVENTS {
                continue;
            }
            let original = if trace_events {
                event.get("_transmogOriginalEvent").unwrap_or(event)
            } else {
                event
            };
            let raw = raw_event(original, raw_remaining);
            if let Some(raw) = &raw {
                raw_remaining -= raw.json.len();
                self.evidence.index_bytes += raw.json.capacity();
            }
            let mut row = event_projection(names, index, event, category, failed, raw.is_some());
            if trace_events {
                row.source_original_id = event["source"]["originalId"]
                    .as_str()
                    .and_then(|value| bounded_text(value, 128));
                row.source_scope = event["source"]["scope"]
                    .as_str()
                    .and_then(|value| bounded_text(value, 128));
                row.original_record_index = event["_transmogOriginalIndex"]
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok());
                if original["ph"].as_str() == Some("X") {
                    row.phase = "PHASE_COMPLETE".into();
                }
            }
            self.evidence.index_bytes += event_heap_bytes(&row);
            scan.graph.observe(&row);
            self.evidence.events.push(row);
            self.evidence.raw.push(raw);
        }
        scan.graph
            .link(&mut self.evidence, &self.request_dependencies, canceled)?;
        self.summary.indexed_event_count = self.evidence.events.len();
        self.summary.request_count = self.evidence.request_refs.len();
        self.summary.dns_lookups = if scan.resolver_requests > 0 {
            scan.resolver_requests
        } else {
            scan.dns_transactions
        };
        self.summary.dns_failures = scan.dns_failures;
        self.summary.socket_count = scan.socket_ids.len();
        self.summary.tls_handshakes = scan.tls_handshakes;
        self.summary.tls_failures = scan.tls_failures;
        self.summary.browser = browser_fields(document);
        self.summary.extensions = extension_fields(document);
        self.summary.dns = summarize_sources(&self.evidence, true);
        self.summary.connections = summarize_sources(&self.evidence, false);
        Ok((self.evidence, self.summary))
    }
}

pub(super) fn request_source(source: &str) -> bool {
    matches!(source, "URL_REQUEST" | "DOH_URL_REQUEST")
}

fn socket_source(source: &str) -> bool {
    matches!(source, "SOCKET" | "UDP_SOCKET" | "BROKERED_SOCKET")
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

fn failed(kind: &str, params: &Value) -> bool {
    integer(&params["net_error"]).is_some_and(|code| code < -1)
        || kind == "DNS_TRANSACTION_RESPONSE"
            && integer(&params["rcode"]).is_some_and(|code| code > 0)
        || matches!(
            kind,
            "SSL_HANDSHAKE_ERROR"
                | "SSL_READ_ERROR"
                | "SSL_WRITE_ERROR"
                | "HOST_RESOLVER_DNS_TASK_EXTRACTION_FAILURE"
                | "HOST_RESOLVER_DNS_TASK_TIMEOUT"
        )
}

#[derive(Default)]
struct CaptureScan {
    graph: SourceGraph,
    socket_ids: HashSet<u64>,
    resolver_requests: usize,
    dns_transactions: usize,
    dns_failures: usize,
    tls_handshakes: usize,
    tls_failures: usize,
}

impl CaptureScan {
    fn count(
        &mut self,
        kind: &str,
        source: &str,
        phase: &str,
        id: Option<u64>,
        category: &str,
        failed: bool,
    ) {
        if let Some(id) = id.filter(|_| socket_source(source) || kind == "SOCKET_ALIVE") {
            self.socket_ids.insert(id);
        }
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

#[derive(Default)]
struct SourceGraph {
    edges: HashMap<u64, Vec<u64>>,
    seen: HashSet<(u64, u64)>,
    request_sources: HashSet<u64>,
}

impl SourceGraph {
    fn edge(&mut self, from: u64, to: u64) {
        if from != to && self.seen.insert((from, to)) {
            self.edges.entry(from).or_default().push(to);
        }
    }

    fn observe(&mut self, row: &NetlogEvent) {
        let Some(source) = row.source_id else { return };
        if request_source(&row.source_type) {
            self.request_sources.insert(source);
        }
        for dependency in &row.dependencies {
            if request_source(&dependency.source_type) {
                self.request_sources.insert(dependency.source_id);
            }
            match dependency_direction(&row.event_type) {
                DependencyDirection::Ignore => {}
                DependencyDirection::Reverse => {
                    self.edge(dependency.source_id, source);
                }
                DependencyDirection::Forward => self.edge(source, dependency.source_id),
            }
        }
    }

    fn link(
        &self,
        evidence: &mut NetlogEvidence,
        request_dependencies: &[Vec<u64>],
        canceled: &AtomicBool,
    ) -> Result<(), AppError> {
        for (index, dependencies) in request_dependencies.iter().enumerate() {
            if canceled.load(Ordering::Acquire) {
                return Err(unavailable("Trace import canceled"));
            }
            if dependencies.is_empty() {
                continue;
            }
            let mut visited = HashSet::new();
            let mut pending = dependencies.clone();
            while let Some(source) = pending.pop() {
                if visited.len() == MAX_DEPENDENCIES_PER_REQUEST {
                    break;
                }
                if self.request_sources.contains(&source) || !visited.insert(source) {
                    continue;
                }
                let links = evidence.source_requests.entry(source).or_default();
                if links.entries.len() < MAX_LINKED_REQUESTS {
                    links.entries.push(index);
                    evidence.index_bytes += size_of::<usize>();
                } else {
                    links.limited = true;
                }
                if let Some(dependencies) = self.edges.get(&source) {
                    pending.extend(
                        dependencies
                            .iter()
                            .take(MAX_DEPENDENCIES_PER_REQUEST.saturating_sub(pending.len())),
                    );
                }
            }
        }
        Ok(())
    }
}

struct JsonPrefix {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for JsonPrefix {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let accepted = bytes.len().min(self.limit - self.bytes.len());
        self.bytes.extend_from_slice(&bytes[..accepted]);
        if accepted < bytes.len() {
            return Err(io::Error::other("NetLog raw event size limit"));
        }
        Ok(accepted)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn raw_event(event: &Value, remaining: usize) -> Option<NetlogRawEvent> {
    let limit = remaining.min(MAX_RAW_EVENT_BYTES);
    if limit < 16 {
        return None;
    }
    let mut writer = JsonPrefix {
        bytes: Vec::new(),
        limit,
    };
    let truncated = serde_json::to_writer_pretty(&mut writer, event).is_err();
    if let Err(error) = std::str::from_utf8(&writer.bytes) {
        writer.bytes.truncate(error.valid_up_to());
    }
    Some(NetlogRawEvent {
        json: String::from_utf8(writer.bytes).ok()?,
        truncated,
    })
}

fn bounded_text(value: &str, maximum: usize) -> Option<String> {
    if value.is_empty()
        || value.chars().take(maximum + 1).count() > maximum
        || value.chars().any(char::is_control)
    {
        return None;
    }
    Some(value.into())
}

fn symbol(value: &str, maximum: usize) -> Option<String> {
    if value.is_empty()
        || value.len() > maximum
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
        Value::String(text) => symbol(text, 80),
        _ => None,
    }
}

fn decoded_name(decoded: &str, value: &Value) -> String {
    symbol(decoded, 96)
        .or_else(|| scalar(value))
        .unwrap_or_else(|| "Unknown".into())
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
    let dependency = &params["source_dependency"];
    let dependencies = source_id(dependency)
        .map(|source_id| NetlogDependency {
            source_id,
            source_type: decoded_name(names.source(dependency), &dependency["type"]),
        })
        .into_iter()
        .collect();
    let kind = names.event(event);
    NetlogEvent {
        index,
        event_type: decoded_name(kind, &event["type"]),
        source_type: decoded_name(names.source(source), &source["type"]),
        source_id: source_id(source),
        source_original_id: None,
        source_scope: None,
        original_record_index: None,
        timestamp_ms: number(&event["time"]),
        phase: decoded_name(names.phase(event), &event["phase"]),
        category,
        failed,
        fields: event_fields(names, kind, category, params),
        dependencies,
        requests: Vec::new(),
        requests_limited: false,
        raw_available,
    }
}

fn event_heap_bytes(row: &NetlogEvent) -> usize {
    row.event_type.capacity()
        + row.source_type.capacity()
        + row.phase.capacity()
        + row.source_original_id.as_ref().map_or(0, String::capacity)
        + row.source_scope.as_ref().map_or(0, String::capacity)
        + row.fields.capacity() * size_of::<NetlogField>()
        + row
            .fields
            .iter()
            .map(|field| field.value.capacity())
            .sum::<usize>()
        + row.dependencies.capacity() * size_of::<NetlogDependency>()
        + row
            .dependencies
            .iter()
            .map(|dependency| dependency.source_type.capacity())
            .sum::<usize>()
}

fn push_field(fields: &mut Vec<NetlogField>, label: &'static str, value: Option<String>) {
    if let Some(value) = value {
        let field = NetlogField { label, value };
        if fields.len() < MAX_SUMMARY_FIELDS && !fields.contains(&field) {
            fields.push(field);
        }
    }
}

fn host(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text.len() > 320 || text.chars().any(char::is_control) {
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
            for item in items.iter().take(8) {
                push_field(fields, "Address", address(item));
                if depth > 0 && item.is_object() {
                    projected_addresses(fields, item, depth - 1);
                }
            }
        }
    }
    if depth > 0 {
        if let Some(results) = params["results"].as_array() {
            for item in results.iter().take(8) {
                projected_addresses(fields, item, depth - 1);
            }
        } else if params["results"].is_object() {
            projected_addresses(fields, &params["results"], depth - 1);
        }
    }
}

fn event_fields(names: &Names<'_>, kind: &str, category: &str, params: &Value) -> Vec<NetlogField> {
    let mut fields = Vec::new();
    if let Some(code) = integer(&params["net_error"]) {
        let value = names
            .errors
            .get(&code)
            .and_then(|name| symbol(name, 80))
            .map_or_else(|| code.to_string(), |name| format!("{name} ({code})"));
        push_field(&mut fields, "Network error", Some(value));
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
    if let Some(byte_count) = params["byte_count"].as_u64() {
        push_field(&mut fields, "Bytes", Some(byte_count.to_string()));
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
    if let Some((operation, reasons)) = cookie_exclusion(kind, params) {
        push_field(fields, "Cookie operation", Some(operation.into()));
        for reason in reasons {
            push_field(fields, "Cookie exclusion", Some(reason));
        }
    }
    if kind == "URL_REQUEST_REDIRECT_JOB" {
        push_field(
            fields,
            "Browser redirect reason",
            redirect_reason(params["reason"].as_str()).map(str::to_owned),
        );
    }
}

fn summarize_sources(evidence: &NetlogEvidence, dns: bool) -> Vec<NetlogSummarySource> {
    let mut rows = Vec::<NetlogSummarySource>::new();
    let mut lookup = HashMap::new();
    for event in &evidence.events {
        let Some(id) = event.source_id else { continue };
        let selected = if dns {
            event.category == "dns"
        } else {
            matches!(event.category, "socket" | "tls")
        };
        if !selected || event.fields.is_empty() && !socket_source(&event.source_type) {
            continue;
        }
        let row = if let Some(&index) = lookup.get(&id) {
            &mut rows[index]
        } else if rows.len() < MAX_SUMMARY_SOURCES {
            lookup.insert(id, rows.len());
            rows.push(NetlogSummarySource {
                source_id: id,
                source_type: event.source_type.clone(),
                event_index: event.index,
                fields: Vec::new(),
                original_request_ids: Vec::new(),
            });
            rows.last_mut().expect("row just added")
        } else {
            continue;
        };
        for field in &event.fields {
            if field.label != "Bytes" {
                push_field(&mut row.fields, field.label, Some(field.value.clone()));
            }
        }
        let (requests, _) = evidence.requests_for(event);
        for &index in requests {
            let id = &evidence.request_refs[index].original_id;
            if row.original_request_ids.len() < MAX_LINKED_REQUESTS
                && !row.original_request_ids.contains(id)
            {
                row.original_request_ids.push(id.clone());
            }
        }
    }
    rows
}

fn browser_fields(document: &Value) -> Vec<NetlogField> {
    let info = document["constants"]
        .get("clientInfo")
        .or_else(|| document.get("clientInfo"));
    let Some(info) = info else { return Vec::new() };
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
    .filter_map(|(key, label)| {
        Some(NetlogField {
            label,
            value: match &info[key] {
                Value::String(text) => bounded_text(text, 128)?,
                value => scalar(value)?,
            },
        })
    })
    .collect()
}

fn extension_fields(document: &Value) -> Vec<NetlogField> {
    let polled = &document["polledData"];
    let client = &document["constants"]["clientInfo"];
    [
        &polled["extensionInfo"],
        &polled["extensions"],
        &client["extensions"],
        &document["extensionInfo"],
        &document["extensions"],
    ]
    .into_iter()
    .find_map(Value::as_array)
    .into_iter()
    .flatten()
    .take(64)
    .filter_map(|entry| {
        let name = entry["name"]
            .as_str()
            .and_then(|value| bounded_text(value, 128));
        let id = entry["id"].as_str().and_then(|value| symbol(value, 64));
        let version = scalar(&entry["version"]);
        let value = match (name, id, version) {
            (Some(name), Some(id), Some(version)) => format!("{name} {version} ({id})"),
            (Some(name), Some(id), None) => format!("{name} ({id})"),
            (Some(name), None, Some(version)) => format!("{name} {version}"),
            (Some(value), None, None) | (None, Some(value), _) => value,
            (None, None, _) => return None,
        };
        Some(NetlogField {
            label: "Extension",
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

fn cookie_exclusion(kind: &str, params: &Value) -> Option<(&'static str, Vec<String>)> {
    match kind {
        "COOKIE_GET_BLOCKED_BY_NETWORK_DELEGATE" => {
            Some(("send", vec!["Blocked by network delegate".into()]))
        }
        "COOKIE_SET_BLOCKED_BY_NETWORK_DELEGATE" => {
            Some(("store", vec!["Blocked by network delegate".into()]))
        }
        "COOKIE_INCLUSION_STATUS" => {
            let operation = match params["operation"].as_str() {
                Some("send") => "send",
                Some("store") => "store",
                Some("expire") => "expire",
                _ => "unknown",
            };
            let status = &params["status"];
            let mut reasons = Vec::new();
            for reason in status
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
                .filter_map(|flag| cookie_exclusion_flag(flag.trim()))
            {
                if reasons.len() == 16 {
                    break;
                }
                if !reasons.contains(&reason) {
                    reasons.push(reason);
                }
            }
            (!reasons.is_empty())
                .then(|| (operation, reasons.into_iter().map(str::to_owned).collect()))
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

fn header_value<'a>(headers: &'a Value, name: &str) -> Option<&'a str> {
    header_lines(headers).find_map(|line| {
        let (label, value) = line.split_once(':')?;
        label.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

#[derive(Default)]
struct Redirect<'a> {
    job: Option<usize>,
    synthetic: Option<usize>,
    followed: Option<usize>,
    network_status: Option<(usize, u16)>,
    browser_status: Option<u16>,
    reason: Option<&'static str>,
    destination: Option<&'a str>,
}

impl<'a> Redirect<'a> {
    fn observe(&mut self, event: &IndexedEvent<'a>, kind: &str, index: usize) {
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
                self.reason = self
                    .reason
                    .or_else(|| redirect_reason(header_value(headers, "Non-Authoritative-Reason")));
                self.destination = header_value(headers, "Location");
            }
            "URL_REQUEST_REDIRECTED" => {
                self.followed = Some(index);
                self.destination = params["location"].as_str().or(self.destination);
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
            let destination = self.destination.or(next_url);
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
    let mut header_names = Vec::new();
    for name in header_lines(headers).filter_map(|line| {
        let name = line.split_once(':')?.0.trim();
        if name.len() > 64 {
            return None;
        }
        http::HeaderName::from_bytes(name.as_bytes()).ok()
    }) {
        if header_names.len() == MAX_SUMMARY_FIELDS {
            break;
        }
        if !header_names
            .iter()
            .any(|existing| existing == name.as_str())
        {
            header_names.push(name.as_str().to_owned());
        }
    }
    Some(NetlogEarlyHint {
        event_index,
        status,
        header_names,
    })
}

fn request_evidence<'a>(
    names: &Names<'a>,
    hop: usize,
    events: &[IndexedEvent<'a>],
    next_url: Option<&str>,
) -> (NetlogRequestEvidence, bool) {
    let mut row = NetlogRequestEvidence {
        hop,
        cookies: Vec::new(),
        redirects: Vec::new(),
        early_hints: Vec::new(),
    };
    let mut limited = false;
    let mut redirect = Redirect::default();
    for event in events {
        let Some(index) = event.index else { continue };
        let kind = names.event(event.value);
        redirect.observe(event, kind, index);
        if let Some((operation, reasons)) = cookie_exclusion(kind, &event["params"]) {
            if row.cookies.len() < MAX_HOP_OBSERVATIONS {
                row.cookies.push(NetlogCookieExclusion {
                    event_index: index,
                    operation,
                    reasons,
                });
            } else {
                limited = true;
            }
        }
        if let Some(hint) = early_hints(kind, event, index) {
            if row.early_hints.len() < MAX_HOP_OBSERVATIONS {
                row.early_hints.push(hint);
            } else {
                limited = true;
            }
        }
    }
    if let Some(redirect) = redirect.evidence(
        events
            .first()
            .and_then(|event| event["params"]["url"].as_str()),
        next_url,
    ) {
        row.redirects.push(redirect);
    }
    (row, limited)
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
        let mut imported = super::super::import(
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
                json!({"headers":["HTTP/1.1 103 Early Hints","Link: </private-script>; rel=preload"]}),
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
            super::super::import(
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
        assert_eq!(second["cookies"], json!([]));
        assert_eq!(second["earlyHints"][0]["status"], 103);
        assert_eq!(second["earlyHints"][0]["headerNames"], json!(["link"]));
        for secret in [
            "private-cookie",
            "private-value",
            "private-script",
            "EXCLUDE_PRIVATE_TOKEN",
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
        let imported = super::super::import(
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
    fn netlog_diagnostics_index_one_original_record_for_a_complete_span() {
        let begin = json!({
            "source":{"id":1,"type":"SOCKET","originalId":"0x1","scope":"netlog, PID 5"},
            "type":"SSL_CONNECT", "phase":"PHASE_BEGIN", "time":12.5,
            "params":{"version":"TLS 1.3"},
            "_transmogOriginalIndex":3,
            "_transmogOriginalEvent":{"ph":"X","ts":12500,"dur":1000}
        });
        let synthetic = json!({
            "source":{"id":1,"type":"SOCKET"},"type":"SSL_CONNECT",
            "phase":"PHASE_END","time":13.5,"_transmogSyntheticEnd":true
        });
        let document = json!({"constants":{}, "events":[begin, synthetic]});
        let imported = super::super::import(
            &document,
            5,
            "complete-span",
            &AtomicBool::new(false),
            &|_, _| {},
            true,
        )
        .unwrap();
        assert_eq!(imported.context["netlog"]["eventCount"], 1);
        let evidence = imported.netlog_evidence.unwrap();
        let page = evidence.events(&NetlogEventQuery::default(), |_| true);
        assert_eq!(page.total, 1);
        assert_eq!(page.events[0].phase, "PHASE_COMPLETE");
        assert_eq!(page.events[0].source_original_id.as_deref(), Some("0x1"));
        assert_eq!(page.events[0].original_record_index, Some(3));
        let original: Value = serde_json::from_str(&evidence.raw_event(0).unwrap().json).unwrap();
        assert_eq!(original["dur"], 1000);
        assert!(evidence.raw_event(1).is_none());
    }
}
