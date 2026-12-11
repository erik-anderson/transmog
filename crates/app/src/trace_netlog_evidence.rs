//! Interpret recorded browser events independently of retained HTTP heads and bodies.

use super::{
    DependencyDirection, IndexedEvent, Names, dependency_direction, header_lines, integer, number,
    recorded_status, redirect_status, shared_caller_reference, source_id,
};
use crate::AppError;
use crate::netlog_evidence::{
    MAX_LINKS, NetlogCookieDecision, NetlogDependency, NetlogEarlyHint, NetlogEvent,
    NetlogEvidence, NetlogField, NetlogRedirect, NetlogRequestEvidence, NetlogSummary,
    NetlogSummarySource, RequestEvidenceBudget, SharedAttribution, links_for,
};
use crate::traces::json::netlog_store::{self as disk, EventWriter, Index, Range, Requests};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::AtomicBool;

const MAX_SUMMARY_SOURCES: usize = 128;
const MAX_SUMMARY_FIELDS: usize = 16;
const MAX_HOP_OBSERVATIONS: usize = 32;
#[cfg(test)]
const MAX_RAW_EVENT_BYTES: usize = disk::MAX_PREVIEW_BYTES;

#[derive(Default)]
pub(super) struct Builder {
    summary: NetlogSummary,
    scan: CaptureScan,
    dns_sources: HashMap<u64, usize>,
    connection_sources: HashMap<u64, usize>,
    request_evidence_budget: RequestEvidenceBudget,
}

impl Builder {
    pub(super) fn request(
        &mut self,
        id: &str,
        row: NetlogRequestEvidence,
        limited: bool,
        bytes: usize,
    ) {
        self.summary.request_count += 1;
        self.request_evidence_budget.limited |= limited;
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
        complete: bool,
    ) -> Result<(), AppError> {
        let kind = names.event(event);
        let source_type = names.source(&event["source"]);
        let category = category(kind, source_type);
        let failed = failed(kind, &event["params"]);
        let mut row = project_record(names, record, original, event);
        if complete {
            row.phase = "PHASE_COMPLETE".into();
        }
        let url = event["params"]["url"].is_string();
        let job = kind == "URL_REQUEST_START_JOB" && names.phase(event) != "PHASE_END";
        let transport = transport_event(kind, &event["params"]);
        let mut flags = disk::event_flags(category, failed);
        for (present, flag) in [
            (url, disk::HAS_URL),
            (job, disk::IS_JOB),
            (transport, disk::IS_TRANSPORT),
            (
                crate::netlog_evidence::has_context_event(&row),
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
        writer.event(record, range, &row, synthetic, flags)?;
        if synthetic {
            return Ok(());
        }
        self.summary.event_count += 1;
        self.summary.failed_event_count += usize::from(failed);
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
            if category == "dns" {
                summarize_source(&mut self.summary.dns, &mut self.dns_sources, id, &row);
            } else if matches!(category, "socket" | "tls") {
                summarize_source(
                    &mut self.summary.connections,
                    &mut self.connection_sources,
                    id,
                    &row,
                );
            }
        }
        Ok(())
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
            for row in self
                .summary
                .dns
                .iter_mut()
                .chain(&mut self.summary.connections)
            {
                let mut ids = BTreeSet::new();
                for &record in &row.supporting_records {
                    reader.check()?;
                    let meta = reader.meta(record)?;
                    let event = reader.projection(record, meta)?;
                    let (links, _) = links_for(&requests, &event, meta, &|_| true);
                    for link in links {
                        ids.insert(link.original_id);
                        if ids.len() > MAX_LINKS {
                            ids.pop_last();
                        }
                    }
                }
                row.original_request_ids = ids.into_iter().collect();
            }
        }
        Ok((
            NetlogEvidence::new(
                index.seal(&document["constants"], requests)?,
                body_memory_bytes,
            ),
            self.summary,
        ))
    }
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
        || kind == "TCP_CONNECT_ATTEMPT"
            && integer(&params["os_error"]).is_some_and(|code| code != 0)
        || kind == "DNS_TRANSACTION_RESPONSE"
            && integer(&params["rcode"]).is_some_and(|code| code > 0)
        || matches!(
            kind,
            "SSL_HANDSHAKE_ERROR"
                | "SSL_READ_ERROR"
                | "SSL_WRITE_ERROR"
                | "QUIC_SESSION_CERTIFICATE_VERIFY_FAILED"
                | "HOST_RESOLVER_DNS_TASK_EXTRACTION_FAILURE"
                | "HOST_RESOLVER_DNS_TASK_TIMEOUT"
        )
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
            .and_then(|value| bounded_text(value, 128));
        row.source_scope = value["source"]["scope"]
            .as_str()
            .and_then(|value| bounded_text(value, 128));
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
    let unattributed_shared = shared_caller_reference(kind)
        || kind == "SSL_READ_ERROR"
        || match source_type {
            "HTTP2_SESSION" => integer(&params["stream_id"]).is_some_and(|id| id > 0),
            "QUIC_SESSION" => integer(&params["stream_id"]).is_some_and(|id| id >= 0),
            _ => false,
        };
    let dependency = &params["source_dependency"];
    let dependencies = source_id(dependency)
        .map(|source_id| NetlogDependency {
            source_id,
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
        phase: decoded_name(names.phase(event), &event["phase"]),
        category: category.into(),
        failed,
        shared_attribution: if unattributed_shared {
            SharedAttribution::Unattributed
        } else {
            SharedAttribution::Source
        },
        fields: event_fields(names, kind, category, params),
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

fn proxy_choice(value: &Value) -> Option<String> {
    // PAC results can contain multiple host:port entries. Skip values carrying
    // URL user information, query parameters, or fragments.
    let text = value.as_str()?.trim();
    if text.contains(['@', '?', '#']) {
        return None;
    }
    bounded_text(text, 160)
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
    if kind.contains("PROXY") {
        for key in [
            "proxy_chain",
            "proxy_server",
            "proxy_info",
            "pac_string",
            "proxy_list",
            "bad_proxy",
        ] {
            let value = &params[key];
            push_field(&mut fields, "Proxy", proxy_choice(value));
            for proxy in value.as_array().into_iter().flatten().take(4) {
                push_field(&mut fields, "Proxy", proxy_choice(proxy));
            }
        }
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
    if kind == "URL_REQUEST_REDIRECT_JOB" {
        push_field(
            fields,
            "Browser redirect reason",
            redirect_reason(params["reason"].as_str()).map(str::to_owned),
        );
    }
}

fn summarize_source(
    rows: &mut Vec<NetlogSummarySource>,
    lookup: &mut HashMap<u64, usize>,
    id: u64,
    event: &NetlogEvent,
) {
    if event.fields.is_empty() && !socket_source(&event.source_type) {
        return;
    }
    let row = if let Some(&index) = lookup.get(&id) {
        &mut rows[index]
    } else if rows.len() < MAX_SUMMARY_SOURCES {
        lookup.insert(id, rows.len());
        rows.push(NetlogSummarySource {
            source_id: id,
            source_type: event.source_type.clone(),
            event_index: event.index,
            supporting_records: vec![event.index],
            fields: Vec::new(),
            original_request_ids: Vec::new(),
        });
        rows.last_mut().expect("summary row just added")
    } else {
        return;
    };
    for field in &event.fields {
        if field.label != "Bytes"
            && row.fields.len() < MAX_SUMMARY_FIELDS
            && !row.fields.contains(field)
        {
            row.fields.push(field.clone());
            if row.supporting_records.last() != Some(&event.index) {
                row.supporting_records.push(event.index);
            }
        }
    }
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
            label: label.into(),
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
        &document["clientInfo"]["extensions"],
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
                if let Some(reason) = cookie_exclusion_flag(flag) {
                    if reasons.len() == 16 {
                        break;
                    }
                    if !reasons.contains(&reason) {
                        reasons.push(reason);
                    }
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

fn header_value<'a>(headers: &'a Value, name: &str) -> Option<&'a str> {
    header_lines(headers).find_map(|line| {
        let (label, value) = line.split_once(':')?;
        label.eq_ignore_ascii_case(name).then(|| value.trim())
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
                self.reason = self
                    .reason
                    .or_else(|| redirect_reason(header_value(headers, "Non-Authoritative-Reason")));
                self.destination =
                    header_value(headers, "Location").and_then(|url| bounded_text(url, 1024));
            }
            "URL_REQUEST_REDIRECTED" => {
                self.followed = Some(index);
                if let Some(location) = params["location"]
                    .as_str()
                    .and_then(|url| bounded_text(url, 1024))
                {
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

pub(super) struct RequestObservations {
    row: NetlogRequestEvidence,
    redirect: Redirect,
    limited: bool,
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
            limited: false,
        }
    }

    pub(super) fn observe(&mut self, kind: &str, event: &IndexedEvent<'_>) {
        let Some(index) = event.index else { return };
        self.redirect.observe(event, kind, index);
        if let Some((operation, decision)) = cookie_decision(kind, &event["params"]) {
            self.observe_cookie(index, operation, decision);
        }
        if let Some(hint) = early_hints(kind, event, index) {
            if self.row.early_hints.len() < MAX_HOP_OBSERVATIONS {
                self.row.early_hints.push(hint);
            } else {
                self.limited = true;
            }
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
        if self.row.cookies.len() == MAX_HOP_OBSERVATIONS {
            self.limited = true;
            if included {
                return;
            }
            let Some(allowed) = self.row.cookies.iter().rposition(|row| row.included) else {
                return;
            };
            self.row.cookies.remove(allowed);
        }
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
    ) -> (NetlogRequestEvidence, bool) {
        if let Some(redirect) = self.redirect.evidence(request_url, next_url) {
            self.row.redirects.push(redirect);
        }
        (self.row, self.limited)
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
    fn netlog_bodyless_responses_ignore_unexpected_filtered_chunks() {
        for (method, status) in [("HEAD", 200), ("GET", 204), ("GET", 304)] {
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
                request("REQUEST_ALIVE", "PHASE_END", 5, Value::Null),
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
        let (saved, limited) = evidence
            .saved_observations(&["1:1".to_owned()].into())
            .unwrap();
        assert!(!limited);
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
        let (rows, limited) = imported
            .netlog_evidence
            .unwrap()
            .saved_observations(&included)
            .unwrap();
        assert!(limited);
        assert_eq!(&rows["5999:1"], included_cookie);
        assert_eq!(&rows["6000:1"], late);
        assert_eq!(rows["1:1"]["outcome"]["status"], 200);
        assert!(!rows.contains_key("5998:1"));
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
        assert_eq!(second["earlyHints"][0]["headerNames"], json!(["link"]));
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
                assert!(lifetime.detail.starts_with("10.0 ms ·"));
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

    #[test]
    fn netlog_summary_links_match_their_supporting_records() {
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
            start(2, 7, "https://example.invalid/second"),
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
        let rows = imported.context["netlog"]["connections"]
            .as_array()
            .unwrap();
        let evidence = imported.netlog_evidence.unwrap();
        for (row, (record, expected)) in
            rows.iter().zip([(1, vec!["1:1", "2:1"]), (5, vec!["2:1"])])
        {
            assert_eq!(row["supportingRecords"], json!([record]));
            assert_eq!(row["originalRequestIds"], json!(expected));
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
        assert!(startup.detail.contains("Started at 10.0 ms"));
        assert!(startup.detail.contains("Recorded at 20.0 ms"));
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
    fn netlog_shared_record_search_matches_requests_beyond_the_link_display_limit() {
        let mut events = vec![event(
            100,
            "HTTP2_SESSION",
            "HTTP2_SESSION",
            "PHASE_BEGIN",
            0,
            json!({}),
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
        let page = imported.netlog_evidence.unwrap().events(
            &NetlogEventQuery {
                search: Some("9:1".into()),
                ..NetlogEventQuery::default()
            },
            |_| true,
        );
        assert_eq!(page.events[0].index, 0);
        assert_eq!(page.events[0].requests.len(), 32);
        assert!(page.events[0].requests_limited);
        assert!(!page.events.iter().any(|event| event.index == late));
        assert!(
            !page.events[0]
                .requests
                .iter()
                .any(|request| request.original_id == "9:1")
        );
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
        assert!(outcome.detail.contains("Recorded at 5.0 ms"));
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
        assert!(outcome.detail.contains("Recorded at 6.0 ms"));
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
                "args":{"params":{"source_dependency":{"id":"0x4","type":"HTTP_STREAM_JOB"}}}}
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
                assert!(failure.detail.contains("Recorded at 6.5 ms"));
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
