//! Interpret named `NetLog` constants rather than hard-coding Chromium event IDs.
use super::{
    AppError, AtomicBool, BTreeMap, BodySnapshot, ClientIdentity, Duration, ExchangeBoundary,
    ExchangeId, HashMap, HeaderBlock, HeaderField, ImportData, ResponseHead, SessionTerminal,
    SystemTime, TraceEntry, TransportObservation, Value, archive_request, charge, empty,
    empty_snapshot, invalid, metadata, protocol, string, version,
};
use super::{
    BodySpool, STANDARD,
    netlog_lines::{Document, Stream},
    netlog_store::{self as disk, Index, Records, Requests},
};
use crate::traces::{RequestHeadGaps, saved_failure};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Read;
use std::ops::{ControlFlow, Deref};
use std::sync::Arc;
use transmog_core::performance::TransportOutcome;
use transmog_core::{PublicCertificate, TlsEvidence, VerificationResult};

#[path = "trace_netlog_evidence.rs"]
mod evidence;
pub(super) use evidence::project_record;

#[derive(Clone, Copy)]
struct IndexedEvent<'a> {
    index: Option<usize>,
    value: &'a Value,
}

impl Deref for IndexedEvent<'_> {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        self.value
    }
}

// Chromium's public NetLog schema records PEM arrays for received and verified
// paths: net/log/net_log_event_type_list.h, SSL_CERTIFICATES_RECEIVED and
// CERT_VERIFY_PROC. Client-certificate events expose a count, not DER.
fn certificate_chain(
    value: &Value,
    cache: &mut HashMap<String, Arc<[u8]>>,
    result: &mut ImportData,
    canceled: &AtomicBool,
) -> Result<Vec<PublicCertificate>, AppError> {
    let Some(values) = value
        .as_array()
        .or_else(|| value["certificates"].as_array())
    else {
        return Ok(Vec::new());
    };
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        disk::check(canceled)?;
        let Some(pem) = value.as_str() else {
            return Err(invalid("Invalid NetLog certificate"));
        };
        let parsed = boring::x509::X509::from_pem(pem.as_bytes())
            .map_err(|_| invalid("Invalid NetLog public certificate"))?;
        let der = parsed
            .to_der()
            .map_err(|_| invalid("Invalid NetLog public certificate"))?;
        let digest: [u8; 32] = Sha256::digest(&der).into();
        if !seen.insert(digest) {
            continue;
        }
        let digest = hex::encode(digest);
        if !cache.contains_key(&digest) {
            result.index_bytes = result.index_bytes.saturating_add(der.len());
        }
        let der = cache
            .entry(digest.clone())
            .or_insert_with(|| der.into())
            .clone();
        chain.push(PublicCertificate {
            sha256: digest,
            der,
            ..Default::default()
        });
    }
    Ok(chain)
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|&n| crate::netlog_evidence::usable_tick(n))
}
type NameTable<'a> = HashMap<i64, &'a str>;
const NAME_TABLE_KEYS: [&str; 4] = [
    "logEventTypes",
    "logSourceType",
    "logEventPhase",
    "netError",
];

pub(super) struct Names<'a> {
    events: NameTable<'a>,
    sources: NameTable<'a>,
    phases: NameTable<'a>,
    errors: NameTable<'a>,
}

fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

pub(super) fn source_id(value: &Value) -> Option<u64> {
    value["id"]
        .as_u64()
        .or_else(|| value["id"].as_str()?.parse().ok())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DependencyDirection {
    Forward,
    Reverse,
    Ignore,
}

fn shared_caller_reference(event: &str) -> bool {
    matches!(
        event,
        "HTTP2_SESSION_SEND_HEADERS"
            | "SOCKET_IN_USE"
            | "QUIC_SESSION_POOL_ATTACH_HTTP_STREAM_JOB_TO_EXISTING_SESSION"
            | "QUIC_SESSION_POOL_JOB_BOUND_TO"
            | "QUIC_STREAM_FACTORY_JOB_BOUND_TO_HTTP_STREAM_JOB"
    )
}

fn dependency_direction(event: &str) -> DependencyDirection {
    // A shared resource can report back to the job or request that owns it.
    match event {
        "HTTP_STREAM_JOB_BOUND_TO_REQUEST"
        | "HTTP_STREAM_POOL_ATTEMPT_MANAGER_ALIVE"
        | "HTTP_STREAM_POOL_ATTEMPT_MANAGER_REQUEST_STREAM"
        | "HTTP_STREAM_POOL_JOB_ALIVE"
        | "HOST_RESOLVER_MANAGER_JOB_REQUEST_DETACH" => DependencyDirection::Ignore,
        // The caller records its own forward link. Walking the reciprocal
        // link from the pool would associate unrelated jobs with this request.
        event if shared_caller_reference(event) => DependencyDirection::Ignore,
        // Pool group events record inventory and handoffs across all jobs.
        // A group's links cannot establish which socket served a request.
        event if event.starts_with("HTTP_STREAM_POOL_GROUP_") => DependencyDirection::Ignore,
        "HOST_RESOLVER_MANAGER_JOB_REQUEST_ATTACH" => DependencyDirection::Reverse,
        _ => DependencyDirection::Forward,
    }
}

impl<'a> Names<'a> {
    pub(super) fn new(constants: &'a Value) -> Self {
        let table = |key: &str| {
            constants[key]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(name, id)| Some((integer(id)?, name.as_str())))
                .collect()
        };
        let [events, sources, phases, errors] = NAME_TABLE_KEYS.map(table);
        Self {
            events,
            sources,
            phases,
            errors,
        }
    }

    pub(super) fn event_constants(constants: &Value) -> Value {
        Value::Object(
            NAME_TABLE_KEYS
                .into_iter()
                .filter_map(|key| {
                    let names = constants[key]
                        .as_object()?
                        .iter()
                        .filter_map(|(name, id)| Some((name.clone(), integer(id)?.into())))
                        .collect::<serde_json::Map<_, _>>();
                    (!names.is_empty()).then(|| (key.to_owned(), Value::Object(names)))
                })
                .collect(),
        )
    }

    fn lookup<'b>(table: &NameTable<'b>, value: &'b Value) -> &'b str {
        match integer(value) {
            Some(code) => table.get(&code).copied().unwrap_or_default(),
            None => value.as_str().unwrap_or_default(),
        }
    }

    fn event<'b>(&'b self, event: &'b Value) -> &'b str {
        Self::lookup(&self.events, &event["type"])
    }

    fn source<'b>(&'b self, source: &'b Value) -> &'b str {
        Self::lookup(&self.sources, &source["type"])
    }

    fn phase<'b>(&'b self, event: &'b Value) -> &'b str {
        Self::lookup(&self.phases, &event["phase"])
    }
}

type StatusLine = (u16, String, String);

// Chromium's NetLogStringValue tags whole lines, including the field name.
// Only tagged data is escaped. A field value can contain arbitrary obs-text.
fn http_line(line: &str) -> Cow<'_, [u8]> {
    match line.strip_prefix("%ESCAPED:\u{200b} ") {
        Some(encoded) => percent_encoding::percent_decode_str(encoded).into(),
        None => Cow::Borrowed(line.as_bytes()),
    }
}

fn header_lines(value: &Value) -> impl Iterator<Item = Cow<'_, [u8]>> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(value.as_str())
        .flat_map(str::lines)
        .map(http_line)
}

fn request_method(params: &Value) -> Option<String> {
    let method = |bytes: &[u8]| http::Method::from_bytes(bytes).ok().map(|m| m.to_string());
    // Only the method has to be ASCII. A tagged request target can contain
    // bytes which aren't valid UTF-8.
    if let Some(line) = params["line"].as_str()
        && let Some(token) = http_line(line)
            .trim_ascii_start()
            .split(u8::is_ascii_whitespace)
            .next()
        && let Some(value) = method(token)
    {
        return Some(value);
    }
    header_lines(&params["headers"])
        .find_map(|line| method(line.strip_prefix(b":method:")?.trim_ascii()))
}

fn recorded_status(value: &Value) -> Option<u16> {
    header_lines(value).find_map(|line| {
        let line = String::from_utf8_lossy(&line);
        if line.starts_with("HTTP/") {
            line.split_whitespace().nth(1)?.parse().ok()
        } else {
            let (label, value) = line.strip_prefix(':')?.split_once(':')?;
            label
                .eq_ignore_ascii_case("status")
                .then(|| value.trim().parse().ok())?
        }
    })
}

fn stripped_header_size(name: &str, value: &str) -> Option<usize> {
    let (prefix, byte_count) = value
        .strip_suffix(" bytes were stripped]")?
        .rsplit_once('[')?;
    let bytes = byte_count
        .parse::<usize>()
        .ok()
        .filter(|bytes| *bytes > 0)?;
    if !byte_count.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    match name.to_ascii_lowercase().as_str() {
        "cookie" | "set-cookie" | "set-cookie2" | "authorization" | "proxy-authorization"
            if prefix.is_empty() =>
        {
            Some(bytes)
        }
        "www-authenticate" | "proxy-authenticate" => {
            let (scheme, spacing) = prefix.split_once(|ch: char| ch.is_ascii_whitespace())?;
            // Authentication challenges keep their scheme and replace the parameters.
            (!scheme.is_empty()
                && !scheme.contains(',')
                && !scheme.eq_ignore_ascii_case("basic")
                && !scheme.eq_ignore_ascii_case("digest")
                && spacing.trim_ascii().is_empty())
            .then_some(bytes.checked_add(prefix.len())?)
        }
        _ => None,
    }
}

fn fields(
    value: &Value,
    headers_may_be_redacted: bool,
) -> Result<(HeaderBlock, Option<StatusLine>), AppError> {
    let mut headers = HeaderBlock::default();
    let mut status = None;
    for line in header_lines(value) {
        if line.contains(&b'\r') || line.contains(&b'\n') {
            return Err(invalid(
                "NetLog contains a line break inside an HTTP header",
            ));
        }
        if line.starts_with(b"HTTP/") {
            let line = String::from_utf8_lossy(&line);
            let mut parts = line.splitn(3, ' ');
            let protocol = parts.next().unwrap_or_default().into();
            if let Some(code) = parts.next().and_then(|s| s.parse().ok()) {
                status = Some((code, protocol, parts.next().unwrap_or_default().into()));
            }
        } else if let Some(rest) = line.strip_prefix(b":status:") {
            if let Ok(code) = String::from_utf8_lossy(rest).trim().parse() {
                status = Some((code, "HTTP/2".into(), String::new()));
            }
        } else if !line.starts_with(b":")
            && let Some(colon) = line.iter().position(|&byte| byte == b':')
        {
            let name = str::from_utf8(&line[..colon])
                .map_err(|_| invalid("NetLog contains an invalid HTTP header name"))?
                .trim_ascii();
            let value = line[colon + 1..].trim_ascii();
            let field = if headers_may_be_redacted
                && let Ok(text) = str::from_utf8(value)
                && let Some(bytes) = stripped_header_size(name, text)
            {
                HeaderField::from_redacted(name, Some(bytes))
            } else {
                HeaderField::from_recorded(name, value)
            };
            headers.push(field.map_err(|_| invalid("NetLog contains an invalid HTTP header"))?);
        }
    }
    Ok((headers, status))
}

#[cfg(test)]
#[test]
fn netlog_decodes_only_tagged_http_lines_once_and_preserves_header_bytes() {
    use serde_json::json;
    let headers = json!([
        "%ESCAPED:\u{200b} HTTP/1.1 200 Cr%C3%A8me",
        "%ESCAPED:\u{200b} X-Example: caf%C3%A9 25%25 %2520",
        "%ESCAPED:\u{200b} X-Raw: %FF",
        "X-Literal: %25 %C3%A9",
        "%ESCAPED: ordinary header",
        "%ESCAPED:\u{200b} X-Malformed: %ZZ"
    ]);
    assert_eq!(recorded_status(&headers), Some(200));
    let (block, status) = fields(&headers, false).unwrap();
    assert_eq!(status, Some((200, "HTTP/1.1".into(), "Crème".into())));
    let mut fields_iter = block.iter();
    let first = fields_iter.next().unwrap();
    assert_eq!(first.name(), b"X-Example");
    assert_eq!(first.value(), "café 25% %20".as_bytes());
    assert_eq!(fields_iter.next().unwrap().value(), &[255]);
    assert_eq!(fields_iter.next().unwrap().value(), b"%25 %C3%A9");
    assert_eq!(fields_iter.next().unwrap().name(), b"%ESCAPED");
    assert_eq!(fields_iter.next().unwrap().value(), b"%ZZ");
    assert_eq!(
        request_method(&json!({"line":"%ESCAPED:\u{200b} HEAD /%FF HTTP/1.1\r\n"})).as_deref(),
        Some("HEAD")
    );
    assert!(fields(&json!(["%ESCAPED:\u{200b} X: %0D%0AX: injected"]), false).is_err());
}

fn wall(ticks: Option<f64>, offset: Option<f64>) -> Option<SystemTime> {
    let millis = ticks? + offset?;
    // Converting the full epoch time to floating-point seconds can move a
    // recorded whole millisecond across the native save format's boundary.
    let subsecond_millis = millis % 1000.0;
    let whole_seconds = Duration::try_from_secs_f64((millis - subsecond_millis) / 1000.0).ok()?;
    let subsecond = Duration::try_from_secs_f64(subsecond_millis / 1000.0).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(whole_seconds.checked_add(subsecond)?)
}

fn display_time(value: Option<f64>) -> String {
    value.map_or_else(|| "Unavailable".into(), |value| value.to_string())
}

fn redirect_status(status: u16) -> bool {
    matches!(status, 300..=303 | 305 | 307 | 308)
}

const CONNECTION_FLAGS: u16 = disk::IS_CONNECTION | disk::IS_SOCKET;

fn certificate_connections(
    sources: &HashMap<u64, (disk::Source, Vec<u64>)>,
) -> HashMap<u64, Option<u64>> {
    let mut owners = HashMap::new();
    for (connection, (source, dependencies)) in sources {
        if source.flags & CONNECTION_FLAGS == 0 || dependencies.is_empty() {
            continue;
        }
        let mut visited = HashSet::new();
        let mut pending = dependencies.clone();
        while let Some(id) = pending.pop() {
            let Some((source, dependencies)) = sources.get(&id) else {
                continue;
            };
            // A layered connection (for example, a proxy tunnel) owns its own
            // verification. Only traverse its dependencies from that connection.
            if source.flags & CONNECTION_FLAGS != 0 || !visited.insert(id) {
                continue;
            }
            owners
                .entry(id)
                .and_modify(|owner| *owner = None)
                .or_insert(Some(*connection));
            pending.extend(dependencies);
        }
    }
    owners
}

// The socket, verifier job and nested verification procedure are visited by
// source, not in event order. A later rejection can omit the certificate path.
#[derive(Default)]
struct VerificationOrder {
    path: Option<disk::Position>,
    verdict: Option<disk::Position>,
    peer: Option<(disk::Position, Vec<PublicCertificate>)>,
    pending_start: Option<disk::Position>,
    current_start: Option<disk::Position>,
    current_end: Option<disk::Position>,
}

impl VerificationOrder {
    const ROOT: &str = "Chromium is_issued_by_known_root";

    // A socket may negotiate again. Advance the boundary only on a completed
    // attempt, using the preceding end when the new begin was not logged.
    fn handshake(&mut self, position: disk::Position, phase: &str, completed: bool) {
        if completed {
            self.current_start = self.pending_start.take().or(self.current_end);
            self.current_end = Some(position);
        } else if phase == "PHASE_BEGIN" {
            self.pending_start = Some(position);
        }
    }

    fn current(&self, position: disk::Position) -> bool {
        self.current_start.is_none_or(|start| position > start)
            && (self.current_end.is_none() || self.pending_start.is_none_or(|next| position < next))
    }

    // Verifier jobs can be visited after all the socket events. Resolve their
    // evidence against the selected negotiation once every source is known.
    fn finish(mut self, tls: &mut TlsEvidence) {
        if self.verdict.is_some_and(|position| !self.current(position)) {
            tls.verification = None;
            tls.details.remove("Chromium cert_status");
        }
        if self.path.is_some_and(|position| self.current(position)) {
            return;
        }
        tls.details.remove(Self::ROOT);
        tls.server_chain.clear();
        tls.chain_source = None;
        if let Some((position, chain)) = self.peer.take()
            && self.current(position)
        {
            tls.server_chain = chain;
            tls.chain_source = Some("peer-presented".into());
        }
    }

    fn record(
        &mut self,
        tls: &mut TlsEvidence,
        position: disk::Position,
        params: &Value,
        chain: Vec<PublicCertificate>,
        verdict: Option<VerificationResult>,
    ) {
        if !chain.is_empty() {
            if self.path.is_some_and(|previous| previous >= position) {
                return;
            }
            self.path = Some(position);
            tls.server_chain = chain;
            tls.chain_source = Some("verified-path".into());
            tls.details.remove(Self::ROOT);
            if let Some(value) = params["is_issued_by_known_root"].as_bool() {
                tls.details.insert(Self::ROOT.into(), value.to_string());
            }
        } else if verdict == Some(VerificationResult::Verified) {
            // A status-only success (including a QUIC exception) cannot
            // establish trust in any independently reported path.
            if self.verdict.is_none() {
                tls.verification = verdict;
            }
            return;
        }
        if self.verdict.is_none_or(|previous| position > previous) {
            self.verdict = Some(position);
            tls.verification = verdict;
            tls.details.remove("Chromium cert_status");
            if let Some(status) = params.get("cert_status") {
                tls.details
                    .insert("Chromium cert_status".into(), status.to_string());
            }
        }
    }

    fn verifier_result(
        &mut self,
        tls: &mut TlsEvidence,
        position: disk::Position,
        params: &Value,
        phase: &str,
        chain: Vec<PublicCertificate>,
    ) {
        let error = match params.get("net_error") {
            Some(value) => integer(value),
            None if !chain.is_empty() && phase == "PHASE_END" => Some(0),
            None if chain.is_empty() && params.get("verified_cert").is_none() => return,
            None => None,
        };
        let verdict = error.map(|error| match error {
            0 => VerificationResult::Verified,
            error => VerificationResult::Rejected {
                error_code: i32::try_from(error).unwrap_or(i32::MIN),
                depth: None,
            },
        });
        self.record(tls, position, params, chain, verdict);
    }
}

fn ssl_connect_outcome(phase: &str, params: &Value) -> Option<TransportOutcome> {
    if phase != "PHASE_END" {
        return None;
    }
    match integer(&params["net_error"]) {
        Some(0) => Some(TransportOutcome::Connected),
        Some(_) => Some(TransportOutcome::TlsFailed),
        // Chromium can omit the network error on success.
        None if params.get("net_error").is_none()
            && params["version"].is_string()
            && integer(&params["cipher_suite"]).is_some() =>
        {
            Some(TransportOutcome::Connected)
        }
        None => None,
    }
}

fn clear_netlog_algorithms(tls: &mut TlsEvidence) {
    // One socket can carry more than one SSL_CONNECT. Do not combine a group
    // or signature from an earlier negotiation with a later successful one.
    for key in [
        "Negotiated group",
        "Negotiated group ID",
        "Key exchange",
        "Original session group",
        "Original session group ID",
        "Peer handshake signature",
        "Original peer handshake signature",
    ] {
        tls.details.remove(key);
    }
}

// NetLog's SSL_CONNECT stores TLS registry numbers. Only a completed connection
// supplies current handshake facts. Resumption can report session history.
fn record_netlog_algorithms(tls: &mut TlsEvidence, params: &Value) {
    clear_netlog_algorithms(tls);
    let code = |key: &str| {
        let value = &params[key];
        value
            .as_u64()
            .and_then(|id| u16::try_from(id).ok())
            .or_else(|| crate::tls_negotiation::code(value.as_str()?))
            .filter(|&id| id != 0)
    };
    let resumed = match params.get("is_resumed") {
        Some(Value::Bool(value)) => *value,
        None => false,
        Some(_) => return,
    };
    let version = params["version"]
        .as_str()
        .and_then(crate::tls_negotiation::protocol);
    let abbreviated = resumed && version != Some(crate::tls_negotiation::Protocol::Tls13);
    if let Some(group) = code("key_exchange_group") {
        let label = if abbreviated {
            "Original session group"
        } else {
            "Negotiated group"
        };
        tls.details
            .insert(format!("{label} ID"), format!("0x{group:04x}"));
        if let Some((name, kind)) = crate::tls_negotiation::describe_group(group, version) {
            tls.details.insert(label.into(), name.into());
            if !abbreviated {
                tls.details.insert("Key exchange".into(), kind.into());
            }
        }
    }
    if resumed && matches!(params["version"].as_str(), Some("TLS 1.2" | "TLSv1.2")) {
        tls.details.insert(
            "Key exchange".into(),
            "Not performed (TLS 1.2 session resumed)".into(),
        );
    }
    if let Some(scheme) = code("peer_signature_algorithm") {
        let label = if resumed {
            "Original peer handshake signature"
        } else {
            "Peer handshake signature"
        };
        tls.details.insert(label.into(), format!("0x{scheme:04x}"));
    }
}

#[test]
fn verifier_results_do_not_share_success_or_root_membership() {
    use serde_json::json;
    let mut tls = TlsEvidence::default();
    let mut order = VerificationOrder::default();
    let chain = || vec![PublicCertificate::default()];
    order.verifier_result(
        &mut tls,
        (1.0, 0),
        &json!({"is_issued_by_known_root": true}),
        "PHASE_END",
        chain(),
    );
    assert_eq!(tls.known_public_root(), Some(true));
    assert_eq!(tls.verification, Some(VerificationResult::Verified));
    order.verifier_result(
        &mut tls,
        (2.0, 1),
        &json!({"net_error": "invalid"}),
        "PHASE_END",
        chain(),
    );
    assert_eq!(tls.known_public_root(), None);
    assert_eq!(tls.verification, None);
    order.verifier_result(
        &mut tls,
        (3.0, 2),
        &json!({"net_error": -202}),
        "PHASE_END",
        chain(),
    );
    order.verifier_result(
        &mut tls,
        (4.0, 3),
        &json!({"net_error": 0}),
        "PHASE_END",
        vec![],
    );
    assert!(matches!(
        tls.verification,
        Some(VerificationResult::Rejected { .. })
    ));
    order.verifier_result(
        &mut tls,
        (5.0, 4),
        &json!({"verified_cert": {}}),
        "PHASE_END",
        vec![],
    );
    assert_ne!(tls.verification, Some(VerificationResult::Verified));
}

#[test]
fn verifier_status_and_path_follow_event_order_across_sources() {
    use serde_json::json;
    for reversed in [false, true] {
        let mut tls = TlsEvidence::default();
        let mut order = VerificationOrder::default();
        let mut events = [
            (
                (1.0, 0),
                json!({"is_issued_by_known_root": true, "cert_status": 0}),
                vec![PublicCertificate::default()],
            ),
            (
                (1.0, 1),
                json!({"net_error": -202, "cert_status": 4}),
                vec![],
            ),
        ];
        if reversed {
            events.reverse();
        }
        for (position, params, chain) in events {
            order.verifier_result(&mut tls, position, &params, "PHASE_END", chain);
        }
        assert_eq!(tls.server_chain.len(), 1);
        assert_eq!(tls.details["Chromium cert_status"], "4");
        assert!(matches!(
            tls.verification,
            Some(VerificationResult::Rejected {
                error_code: -202,
                ..
            })
        ));
        order.verifier_result(
            &mut tls,
            (2.0, 2),
            &json!({}),
            "PHASE_END",
            vec![PublicCertificate::default()],
        );
        assert_eq!(tls.verification, Some(VerificationResult::Verified));
        assert_eq!(tls.known_public_root(), None);
        assert!(!tls.details.contains_key("Chromium cert_status"));
    }
}

#[test]
fn netlog_only_carries_current_groups_across_resumption() {
    use serde_json::json;
    let mut tls = TlsEvidence::default();
    for version in ["TLS 1.3", "TLS 1.2"] {
        record_netlog_algorithms(
            &mut tls,
            &json!({
                "version": version, "is_resumed": true,
                "key_exchange_group": 4588, "peer_signature_algorithm": 2309
            }),
        );
        assert_eq!(tls.details["Original peer handshake signature"], "0x0905");
        assert!(!tls.details.contains_key("Peer handshake signature"));
        assert_eq!(
            tls.details.contains_key("Negotiated group ID"),
            version == "TLS 1.3"
        );
        assert_eq!(
            tls.details.contains_key("Original session group ID"),
            version == "TLS 1.2"
        );
    }
    record_netlog_algorithms(
        &mut tls,
        &json!({"version": "TLS 1.2", "is_resumed": "true", "key_exchange_group": 29}),
    );
    assert!(tls.details.is_empty());
    record_netlog_algorithms(
        &mut tls,
        &json!({"version": "TLS 1.3", "key_exchange_group": 0}),
    );
    assert!(tls.details.is_empty());
}

fn new_transport(id: u64) -> (TransportObservation, TlsEvidence) {
    (
        TransportObservation {
            leg: "upstream".into(),
            connection_id: id.to_string(),
            ..TransportObservation::default()
        },
        TlsEvidence {
            trust_source: Some("Chromium NetLog (original browser verification)".into()),
            ..TlsEvidence::default()
        },
    )
}

struct ResponseReadFailure {
    start: disk::Setup,
    failure: disk::Setup,
    error: i64,
}

fn record_tls_failure(
    tls: &mut TlsEvidence,
    transport: &mut TransportObservation,
    event_name: &str,
    error: Option<i64>,
) {
    let message = error.map_or_else(
        || format!("Chromium {event_name}"),
        |error| format!("Chromium {event_name}: network error {error}"),
    );
    if !tls.errors.contains(&message) {
        tls.errors.push(message);
    }
    // A read can fail after the handshake succeeded. Retain that connection's
    // negotiated facts alongside the request failure and the TLS diagnostic.
    if event_name != "SSL_READ_ERROR" || transport.outcome != TransportOutcome::Connected {
        transport.outcome = TransportOutcome::TlsFailed;
    }
}

#[derive(Clone, Copy)]
struct Start {
    moment: f64,
    record: usize,
    range: disk::Range,
}

fn start(
    index: &Index,
    reader: &disk::Reader<'_>,
    source: disk::Source,
    job: bool,
    after: Option<Start>,
) -> Result<Option<Start>, AppError> {
    index
        .start(source, reader, job, after.map(Start::position))
        .map(|start| {
            start.map(|((moment, record), range)| Start {
                moment,
                record,
                range,
            })
        })
}

impl Start {
    fn position(self) -> disk::Position {
        (self.moment, self.record)
    }
}

fn restart_marker(kind: &str, phase: &str, synthetic: bool) -> bool {
    (kind == "URL_REQUEST_START_JOB" && phase == "PHASE_END")
        || (!synthetic
            && matches!(
                kind,
                "URL_REQUEST_REDIRECTED" | "URL_REQUEST_RETRY_WITH_STORAGE_ACCESS"
            ))
}

fn pre_job_marker(kind: &str) -> bool {
    matches!(
        kind,
        "NETWORK_DELEGATE_BEFORE_URL_REQUEST" | "TRANSPORT_SECURITY_STATE_SHOULD_UPGRADE_TO_SSL"
    )
}

fn first_job_evidence_start(
    index: &Index,
    reader: &mut disk::Reader<'_>,
    names: &Names<'_>,
    source: disk::Source,
    job: Start,
) -> Result<Option<disk::Position>, AppError> {
    let job = job.position();
    let mut start = None;
    index.visit(
        reader,
        source,
        &disk::VisitScope::Request(None..Some(job)),
        |event| {
            let kind = names.event(&event.value);
            let phase = names.phase(&event.value);
            if restart_marker(kind, phase, event.synthetic) {
                // The previous job was already running when this capture began.
                start = Some(job);
            } else if start == Some(job) && !event.synthetic && pre_job_marker(kind) {
                start = Some(event.position);
            }
            Ok(ControlFlow::Continue(()))
        },
    )?;
    Ok(start)
}

fn decode_chunk(
    params: &Value,
    canceled: &AtomicBool,
    mut write: impl FnMut(&[u8]) -> Result<(), AppError>,
) -> Result<Option<u64>, AppError> {
    let (Some(text), Some(expected)) = (params["bytes"].as_str(), params["byte_count"].as_u64())
    else {
        return Ok(None);
    };
    let mut decoder = base64::read::DecoderReader::new(text.as_bytes(), &STANDARD);
    let mut buffer = [0; 16 * 1024];
    let mut written = 0;
    loop {
        disk::check(canceled)?;
        match decoder.read(&mut buffer) {
            Ok(0) if written == expected => return Ok(Some(written)),
            Ok(0) | Err(_) => break,
            Ok(count) => {
                written += count as u64;
                if written > expected {
                    break;
                }
                write(&buffer[..count])?;
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
#[test]
fn netlog_body_chunk_honors_cancellation_between_decoded_blocks() {
    use base64::Engine as _;

    let canceled = AtomicBool::default();
    let count = 48 * 1024;
    let params = serde_json::json!({"bytes": STANDARD.encode(vec![1; count]), "byte_count": count});
    let mut writes = 0;
    let error = decode_chunk(&params, &canceled, |_| {
        writes += 1;
        canceled.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    })
    .unwrap_err();
    assert_eq!(writes, 1);
    assert_eq!(error.message, "Trace import canceled");
}

#[allow(clippy::too_many_lines)]
pub(super) fn import(
    records: Records,
    input: &Document,
    prefix: u64,
    trace_id: &str,
    canceled: &AtomicBool,
    progress: &dyn Fn(u64, u64),
) -> Result<ImportData, AppError> {
    let document = &input.fields;
    let constants = &document["constants"];
    let mut index = records.finish(canceled)?;
    let names = Names::new(constants);
    let mut evidence = evidence::Builder::default();
    let mut writer = index.builder()?;
    let trace = if input.stream == Stream::Trace {
        Some(super::netlog_events::normalize(
            &index,
            canceled,
            |record, original, range, value, synthetic, complete_end| {
                evidence.record(
                    &mut writer,
                    &names,
                    record,
                    Some(original),
                    range,
                    &value,
                    synthetic,
                    complete_end,
                )
            },
        )?)
    } else {
        index
            .scan()?
            .records(Stream::Netlog, canceled, |record, range, value| {
                evidence.record(
                    &mut writer,
                    &names,
                    record,
                    None,
                    range,
                    &value,
                    false,
                    None,
                )
            })?;
        None
    };
    index.finish_events(writer, trace, canceled)?;
    let headers_may_be_redacted = !matches!(
        constants["logCaptureMode"].as_str(),
        Some("IncludeSensitive" | "Everything")
    );
    let mut result = empty(
        "netlog",
        serde_json::json!({"constants":constants,"polledData":document["polledData"],"userComments":document["userComments"],"fileFormat":document["fileFormat"]}),
    );
    let offset = number(&constants["timeTickOffset"]);
    let mut position = 0_u64;
    let mut spool = BodySpool::in_capture(index.directory().cloned())?;
    let mut certificates = HashMap::new();
    let mut request_order = HashMap::new();
    let mut requests = Requests::default();
    let mut total_sources = 0;
    let mut sockets = 0;
    {
        let mut sources = index.sources()?;
        while let Some(source) = sources.next(canceled)? {
            total_sources += u64::from(source.flags & disk::IS_REQUEST != 0);
            sockets += usize::from(source.flags & disk::IS_SOCKET != 0);
        }
    }
    {
        let mut sources = index.sources()?;
        let mut reader = index.read(constants, canceled)?;
        let mut completed_sources = 0;
        while let Some(source_info) = sources.next(canceled)? {
            if source_info.flags & disk::IS_REQUEST == 0 {
                continue;
            }
            let source = source_info.id;
            let first_record = source_info.first;
            let first_job = start(&index, &reader, source_info, true, None)?;
            let has_jobs = first_job.is_some();
            let mut pending = if has_jobs {
                first_job
            } else {
                start(&index, &reader, source_info, false, None)?
            };
            let mut hop = 0;
            let mut next_pre_job = match first_job {
                Some(job) => {
                    first_job_evidence_start(&index, &mut reader, &names, source_info, job)?
                }
                None => None,
            };
            while let Some(begin) = pending {
                disk::check(canceled)?;
                pending = if has_jobs {
                    start(&index, &reader, source_info, true, Some(begin))?
                } else {
                    None
                };
                hop += 1;
                let evidence_start = next_pre_job
                    .take()
                    .or((hop != 1).then_some(begin.position()));
                let extraction_start = evidence_start.unwrap_or_else(|| begin.position());
                let first = reader.value(begin.record, begin.range, false)?.0;
                let next = pending
                    .map(|next| {
                        reader
                            .value(next.record, next.range, false)
                            .map(|(value, _)| value)
                    })
                    .transpose()?;
                let next_url = next
                    .as_ref()
                    .and_then(|event| event["params"]["url"].as_str());
                let params = &first["params"];
                let method = params["method"].as_str();
                let Ok(mut request) =
                    archive_request(method.unwrap_or("GET"), string(params, "url"), vec![])
                else {
                    result
                        .issues
                        .push(format!("Source {source}: unsupported request URL"));
                    continue;
                };
                position += 1;
                let id = ExchangeId(u128::from(prefix) << 64 | u128::from(position));
                let original_id = format!("{source}:{hop}");
                let exchange_id = format!("{:032x}", id.0);
                let start_ticks = number(&first["time"]);
                request_order.insert(id, (start_ticks, first_record, hop));
                let mut last_ticks = None;
                let mut observations = evidence::RequestObservations::new(hop);
                let mut response = None;
                let mut request_protocol = String::new();
                let mut multiplexed_request_protocol = None;
                let mut response_protocol = String::new();
                let mut request_head_gaps = RequestHeadGaps {
                    method: method.is_none(),
                    headers: true,
                };
                let mut reason = String::new();
                let mut timings = BTreeMap::new();
                timings.insert("NetLog source".into(), source.to_string());
                timings.insert(
                    "NetLog start (monotonic ms)".into(),
                    display_time(start_ticks),
                );
                let started = wall(start_ticks, offset);
                if started.is_none() {
                    let reason = if offset.is_none() {
                        "Unavailable: timeTickOffset was not recorded"
                    } else if start_ticks.is_none() {
                        "Unavailable: request start time was not recorded"
                    } else {
                        "Unavailable: recorded start time is out of range"
                    };
                    timings.insert("NetLog wall clock".into(), reason.into());
                }
                let mut phase_starts: HashMap<String, f64> = HashMap::new();
                let mut dependencies = Vec::new();
                let mut direct_sources = HashSet::new();
                let mut failed = None;
                let mut network_error_record = None;
                let mut request_cancelled = false;
                let mut request_bytes = 0_u64;
                let mut response_bytes = 0_u64;
                let mut decoded_bytes = 0;
                let mut body_start = extraction_start;
                let mut redirected = None;
                let mut redirect_record = None;
                let mut outcome_record = None;
                let mut response_end = None;
                let mut bound_job = None;
                let mut response_job = None;
                let mut request_sent = None;
                let mut sent_headers = None;
                let mut body_recorded = true;
                let mut filtered_seen = false;
                let mut encoded_chunk_seen = false;
                let mut filtered_count: Option<u64> = None;
                let mut cache_read = None;
                let mut cache_info = false;
                let mut followed_from_cache = false;
                let mut delivery_started = false;
                let mut sent = false;
                let mut request_finished = false;
                let mut finished_ticks = None;
                let mut finished_record = None;
                let mut failure_ticks = None;
                let mut restarting = false;
                let next_job = pending.map(Start::position);
                let evidence_span = disk::VisitScope::Request(evidence_start..next_job);
                index.visit(&mut reader, source_info, &evidence_span, |stored| {
                    let event = &IndexedEvent {
                        index: (!stored.synthetic).then_some(stored.record),
                        value: &stored.value,
                    };
                    let event_name = names.event(event);
                    let params = &event["params"];
                    let phase = names.phase(event);
                    if restarting
                        && next_job.is_some()
                        && stored.position >= begin.position()
                        && event.index.is_some()
                        && pre_job_marker(event_name)
                    {
                        // The destination starts before Chromium logs its next job.
                        // Resume at this record when extracting that hop.
                        next_pre_job = Some(stored.position);
                        return Ok(ControlFlow::Break(()));
                    }
                    observations.observe(event_name, event);
                    if stored.position < extraction_start
                        && (event_name != "CANCELLED" || params["source"] != "delegate")
                    {
                        // Chromium logs a delegate rejection before starting its error job.
                        // Otherwise the first source preamble supplies observations only.
                        return Ok(ControlFlow::Continue(()));
                    }
                    let ticks = number(&event["time"]);
                    if let Some(ticks) = ticks {
                        if phase == "PHASE_BEGIN" {
                            phase_starts.insert(event_name.into(), ticks);
                        } else if phase == "PHASE_END"
                            && let Some(begin) = phase_starts.remove(event_name)
                        {
                            timings.insert(
                                format!("NetLog {event_name} (ms)"),
                                (ticks - begin).to_string(),
                            );
                        }
                    }
                    last_ticks = ticks;
                    if event_name == "URL_REQUEST_REDIRECTED" && event.index.is_some() {
                        redirected = Some(ticks);
                        redirect_record = event.index;
                        followed_from_cache = cache_info
                            && next_url.is_some()
                            && params["location"].as_str() == next_url;
                    }
                    restarting |= restart_marker(event_name, phase, stored.synthetic);
                    if event_name == "REQUEST_ALIVE" && phase == "PHASE_END" {
                        request_finished = true;
                        finished_ticks = ticks;
                        finished_record = Some(stored.record);
                    }
                    let request_outcome_event = event_name.starts_with("URL_REQUEST_JOB_")
                        || matches!(
                            event_name,
                            "CANCELLED" | "FAILED" | "URL_REQUEST_START_JOB" | "REQUEST_ALIVE"
                        );
                    if event.index.is_none() && !request_outcome_event {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let transaction_restart = matches!(
                        event_name,
                        "HTTP_TRANSACTION_RESTART_AFTER_ERROR"
                            | "HTTP_TRANSACTION_RESTART_MISDIRECTED_REQUEST"
                    );
                    if transaction_restart && !request_cancelled {
                        // The request method belongs to the hop. Sent headers,
                        // protocol and upload counts belong to this attempt.
                        request.headers = HeaderBlock::new();
                        request_head_gaps.headers = true;
                        sent_headers = None;
                        request_protocol.clear();
                        request.source_version = version(&request_protocol);
                        request_bytes = 0;
                        // Drop the discarded response even during spool replay.
                        body_start = stored.position;
                        decoded_bytes = 0;
                        response_bytes = 0;
                        filtered_count = None;
                        filtered_seen = false;
                        encoded_chunk_seen = false;
                        cache_read = None;
                        cache_info = false;
                        followed_from_cache = false;
                        delivery_started = false;
                        sent = false;
                        // Chromium can log a provisional 421 or 425 before it
                        // discards that response and starts a new transaction.
                        response = None;
                        response_protocol.clear();
                        reason.clear();
                        response_end = None;
                        response_job = None;
                        bound_job = None;
                        request_sent = None;
                        outcome_record = None;
                        failed = None;
                        network_error_record = None;
                        failure_ticks = None;
                    }
                    if event_name == "HTTP_STREAM_REQUEST_BOUND_TO_JOB" {
                        bound_job = source_id(&params["source_dependency"]);
                        // A new binding supersedes any previously recorded response's socket.
                        response_job = None;
                        request_sent = None;
                    }
                    let sending =
                        event_name == "HTTP_TRANSACTION_SEND_REQUEST" && phase == "PHASE_BEGIN";
                    if transaction_restart
                        || event_name == "HTTP_STREAM_REQUEST_BOUND_TO_JOB"
                        || sending
                    {
                        multiplexed_request_protocol = None;
                    }
                    if sending || event_name.contains("SEND_REQUEST_HEADERS") {
                        sent = true;
                    }
                    if event_name == "HTTP_CACHE_READ_INFO" {
                        cache_info = phase == "PHASE_END"
                            && (params.get("net_error").is_none()
                                || integer(&params["net_error"]) == Some(0));
                    }
                    if phase == "PHASE_END"
                        && integer(&params["net_error"]).is_none_or(|code| code == 0)
                    {
                        match event_name {
                            "URL_REQUEST_DELEGATE_RESPONSE_STARTED" => delivery_started = true,
                            "HTTP_CACHE_READ_DATA" => cache_read = event.index,
                            _ => {}
                        }
                    } else if event_name == "HTTP_CACHE_READ_DATA" && phase == "PHASE_END" {
                        cache_read = None;
                    }
                    if sending {
                        request_sent = None;
                    }
                    if event_name == "HTTP_TRANSACTION_SEND_REQUEST_HEADERS" {
                        request_sent = Some((last_ticks, stored.record));
                    }
                    if !stored.synthetic && event_name == "URL_REQUEST_JOB_FILTERED_BYTES_READ" {
                        if !filtered_seen {
                            // Chromium snapshots living requests when capture starts. A job
                            // start or response head must precede the first chunk so a
                            // mid-download snapshot cannot publish a suffix as the whole body.
                            body_recorded = has_jobs || response.is_some();
                        }
                        filtered_seen = true;
                        encoded_chunk_seen |= params.get("bytes").is_some();
                        if let Some(bytes) = params["byte_count"].as_u64() {
                            filtered_count = Some(
                                filtered_count
                                    .unwrap_or_default()
                                    .checked_add(bytes)
                                    .ok_or_else(|| {
                                        invalid("NetLog filtered byte count exceeds its limit")
                                    })?,
                            );
                        }
                        if let Some(bytes) = decode_chunk(params, canceled, |_| Ok(()))? {
                            decoded_bytes += bytes;
                        } else {
                            body_recorded = false;
                        }
                    }
                    if dependency_direction(event_name) == DependencyDirection::Forward
                        && let Some(dependency) = source_id(&params["source_dependency"])
                        && direct_sources.insert(dependency)
                    {
                        dependencies.push((dependency, last_ticks, stored.record));
                    }
                    if event_name.contains("SEND_REQUEST_HEADERS") {
                        let headers = &params["headers"];
                        if headers.is_string()
                            || headers
                                .as_array()
                                .is_some_and(|lines| lines.iter().all(Value::is_string))
                        {
                            (request.headers, _) = fields(headers, headers_may_be_redacted)?;
                            sent_headers = event.index;
                            request_head_gaps.headers = false;
                        } else {
                            // A later send can omit the head even when there
                            // was no explicit restart event.
                            request.headers = HeaderBlock::new();
                            request_head_gaps.headers = true;
                            sent_headers = None;
                        }
                        if request_head_gaps.method
                            && let Some(method) = request_method(params)
                        {
                            request.method = method;
                            request_head_gaps.method = false;
                        }
                        request_protocol = if event_name.contains("HTTP2") {
                            "HTTP/2".into()
                        } else if event_name.contains("QUIC") || event_name.contains("HTTP3") {
                            "HTTP/3".into()
                        } else {
                            string(params, "line")
                                .split_whitespace()
                                .last()
                                .unwrap_or_default()
                                .into()
                        };
                        request.source_version = version(&request_protocol);
                        multiplexed_request_protocol = match event_name {
                            "HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS" => Some("HTTP/2"),
                            "HTTP_TRANSACTION_QUIC_SEND_REQUEST_HEADERS"
                            | "HTTP_TRANSACTION_HTTP3_SEND_REQUEST_HEADERS" => Some("HTTP/3"),
                            _ => None,
                        };
                    }
                    if !request_cancelled
                        && event_name.contains("READ_RESPONSE_HEADERS")
                        && recorded_status(&params["headers"])
                            .is_some_and(|status| status == 101 || status >= 200)
                    {
                        let (head, status) = fields(&params["headers"], headers_may_be_redacted)?;
                        if let Some((status, proto, text)) = status {
                            // Chromium represents HTTP/2 and HTTP/3 response headers
                            // with an HTTP/1.1 status line in this transaction event.
                            response_protocol = if let Some(protocol) = multiplexed_request_protocol
                                && event_name == "HTTP_TRANSACTION_READ_RESPONSE_HEADERS"
                                && proto == "HTTP/1.1"
                                && status != 101
                            {
                                protocol.into()
                            } else {
                                proto
                            };
                            reason = text;
                            outcome_record = event.index;
                            response_end = Some((last_ticks, stored.record));
                            response_job = bound_job;
                            failed = None;
                            network_error_record = None;
                            failure_ticks = None;
                            response = Some(ResponseHead {
                                status,
                                headers: head,
                                source_version: version(&response_protocol),
                            });
                        }
                    }
                    let outcome_at_end = request_outcome_event && event["traceComplete"] == true;
                    let error = integer(&params["net_error"])
                        .filter(|error| !outcome_at_end && *error < -1);
                    if event_name == "CANCELLED" && !outcome_at_end {
                        if !request_cancelled {
                            request_cancelled = true;
                            outcome_record = Some(stored.record);
                            failure_ticks = ticks;
                        }
                        if let Some(error) = error {
                            failed = Some(error);
                            network_error_record = Some(stored.record);
                        }
                    } else if let Some(error) = error
                        && request_outcome_event
                        && (failed.is_none()
                            || !request_cancelled
                                && (event_name == "FAILED" || failed != Some(error)))
                    {
                        // A delegate cancellation can report its error only when the job ends.
                        failed = Some(error);
                        network_error_record = Some(stored.record);
                        if !request_cancelled {
                            outcome_record = Some(stored.record);
                            failure_ticks = ticks;
                        }
                    }
                    let total = match event_name {
                        "URL_REQUEST_JOB_BYTES_READ" => Some(&mut response_bytes),
                        "UPLOAD_DATA_STREAM_READ" => Some(&mut request_bytes),
                        _ => None,
                    };
                    if let Some(total) = total {
                        *total = total
                            .checked_add(params["byte_count"].as_u64().unwrap_or(0))
                            .ok_or_else(|| invalid("NetLog body byte count exceeds its limit"))?;
                    }
                    Ok(ControlFlow::Continue(()))
                })?;
                let mut observations = observations.finish(params["url"].as_str(), next_url);
                let local_redirect = response.is_none()
                    && observations.redirects.iter().any(|row| {
                        matches!(row.kind, "browser-https-upgrade" | "browser-redirect")
                    });
                let interrupted = request_cancelled || failed.is_some();
                let ended_without_head =
                    request_finished && !interrupted && response.is_none() && !local_redirect;
                // A cached redirect can transition directly from the cached
                // head to the next job, without a body read or a wire status.
                let cached_redirect = followed_from_cache
                    && !sent
                    && !request_finished
                    && !interrupted
                    && !local_redirect
                    && response.is_none();
                let cached = cached_redirect
                    || ended_without_head
                        && !sent
                        && cache_read.is_some()
                        && (delivery_started || filtered_seen);
                if cached_redirect {
                    outcome_record = redirect_record;
                } else if ended_without_head {
                    outcome_record = if cached { cache_read } else { finished_record };
                }
                observations.outcome = outcome_record.map(|event_index| {
                    crate::netlog_evidence::NetlogRequestOutcome {
                        event_index,
                        status: response.as_ref().map(|head| head.status),
                        network_error: failed,
                        network_error_event_index: network_error_record
                            .filter(|record| *record != event_index),
                        cancelled: request_cancelled,
                        cached,
                    }
                });
                let saved_observations = serde_json::to_string(&observations).map_err(|_| {
                    invalid("The recorded request observations could not be encoded")
                })?;
                let diagnostic_observations = observations.has_diagnostics();
                evidence.request(&original_id, observations, saved_observations.len());
                // REQUEST_ALIVE ends the whole redirect chain. The redirect and a
                // subsequent job establish that the browser moved past this hop.
                let redirect = redirected.filter(|_| {
                    next_url.is_some()
                        && !request_finished
                        && !interrupted
                        && (local_redirect
                            || cached_redirect
                            || response
                                .as_ref()
                                .is_some_and(|head| redirect_status(head.status)))
                });
                let hop_finished = request_finished || redirect.is_some();
                let hop_end = if request_finished {
                    finished_ticks
                } else {
                    redirect.flatten()
                };
                let terminal_setup = response_end
                    .or(outcome_record
                        .filter(|_| interrupted)
                        .map(|record| (failure_ticks, record)))
                    .or(finished_record.map(|record| (hop_end, record)))
                    .or(redirect_record
                        .filter(|_| redirect.is_some())
                        .map(|record| (hop_end, record)));
                let next_hop = next_pre_job.or(next_job);
                let setup = next_hop.map_or(terminal_setup, |next| {
                    // A restarted job can lack a terminal event. Its successor still
                    // ends this hop's setup window, even when both jobs reuse a source.
                    let end = terminal_setup
                        .map(|(time, record)| {
                            let time = if source_info.timed {
                                time.unwrap_or_default()
                            } else {
                                0.0
                            };
                            (time, record)
                        })
                        .filter(|end| *end < next)
                        .unwrap_or(next);
                    Some((source_info.timed.then_some(end.0), end.1))
                });
                let mut dependencies: Vec<u64> = dependencies
                    .into_iter()
                    .filter(|(_, time, record)| {
                        setup.is_none_or(|(end, end_record)| {
                            end.zip(*time).map_or(*record <= end_record, |(end, time)| {
                                (time, *record) <= (end, end_record)
                            })
                        })
                    })
                    .map(|(id, _, _)| id)
                    .collect();
                let terminal_ticks = if interrupted {
                    // The cancellation finding can predate the recorded error job.
                    match failure_ticks.zip(start_ticks) {
                        Some((end, start)) if end < start => finished_ticks,
                        _ => failure_ticks,
                    }
                } else {
                    hop_end
                };
                let elapsed_end = if hop_finished || interrupted {
                    terminal_ticks
                } else {
                    last_ticks
                };
                let elapsed = start_ticks
                    .zip(elapsed_end)
                    .map(|(start, end)| end - start)
                    .filter(|elapsed| elapsed.is_finite() && *elapsed >= 0.0);
                timings.insert("NetLog elapsed (ms)".into(), display_time(elapsed));
                let mut snapshot = empty_snapshot(
                    metadata(
                        id,
                        request.target.clone(),
                        "127.0.0.1:0".parse().expect("constant endpoint"),
                        ClientIdentity::default(),
                        request.source_version,
                        started.unwrap_or(SystemTime::UNIX_EPOCH),
                    ),
                    Some(request.clone()),
                    response.clone(),
                    wall(terminal_ticks, offset),
                );
                if cached_redirect {
                    snapshot.terminal = Some(SessionTerminal::BrowserResponse { cached: true });
                    timings.insert(
                        "NetLog completion".into(),
                        crate::netlog_evidence::CACHED_REDIRECT.into(),
                    );
                } else if redirect.is_some() {
                    if local_redirect {
                        snapshot.terminal = Some(SessionTerminal::BrowserLocalRedirect);
                    }
                    timings.insert(
                        "NetLog completion".into(),
                        crate::netlog_evidence::FOLLOWED_BROWSER_REDIRECT.into(),
                    );
                } else if ended_without_head {
                    snapshot.terminal = Some(SessionTerminal::BrowserResponse { cached });
                    timings.insert(
                        "NetLog completion".into(),
                        if cached {
                            crate::netlog_evidence::CACHED_RESPONSE
                        } else {
                            crate::netlog_evidence::ENDED_WITHOUT_HEAD
                        }
                        .into(),
                    );
                } else if !hop_finished && !interrupted {
                    snapshot.terminal = None;
                    timings.insert(
                        "NetLog completion".into(),
                        crate::netlog_evidence::END_MISSING.into(),
                    );
                }
                protocol(
                    &mut snapshot,
                    ExchangeBoundary::ClientRequest,
                    &request_protocol,
                    None,
                );
                protocol(
                    &mut snapshot,
                    ExchangeBoundary::ClientResponse,
                    &response_protocol,
                    Some(reason),
                );
                // Dependencies expose physical setup. Follow directed links only,
                // with a fixed traversal bound; shared sockets never supply heads.
                let mut linked = Vec::new();
                dependencies.retain(|id| *id != source);
                let mut visited = HashSet::from([source]);
                visited.extend(dependencies.iter().copied());
                let mut related_sources = HashMap::new();
                // Chromium's parsed response headers can carry HTTP/1.x status
                // syntax for multiplexed streams. Check the outgoing head too.
                let http1 = request_protocol.starts_with("HTTP/1.")
                    && (response_end.is_none() || response_protocol.starts_with("HTTP/1."));
                let controlling_job = if response_end.is_some() {
                    response_job
                } else {
                    bound_job
                };
                let read_failure = if source_info.timed
                    && http1
                    && controlling_job.is_some()
                    && let Some((Some(read_start), start_record)) = response_end.or(request_sent)
                    && let (Some(error), Some(failure), Some(failure_record)) =
                        (failed, failure_ticks, outcome_record)
                    && (read_start, start_record) < (failure, failure_record)
                {
                    Some(ResponseReadFailure {
                        start: (Some(read_start), start_record),
                        failure: (Some(failure), failure_record),
                        error,
                    })
                } else {
                    None
                };
                while let Some(dependency) = dependencies.pop() {
                    let Some(related_source) = index.source(dependency, canceled)? else {
                        continue;
                    };
                    if related_source.flags & disk::IS_REQUEST != 0 {
                        continue;
                    }
                    linked.push(dependency);
                    let related = index.related(dependency, setup, canceled)?;
                    for &id in &related {
                        if visited.insert(id) {
                            dependencies.push(id);
                        }
                    }
                    related_sources.insert(dependency, (related_source, related));
                }
                let certificate_connections = certificate_connections(&related_sources);
                // Use one time base for all the verifier sources of a connection.
                // A partially timed capture falls back to file order.
                let untimed = related_sources
                    .iter()
                    .filter_map(|(&id, (source, _))| {
                        (!source.timed).then_some(
                            certificate_connections
                                .get(&id)
                                .copied()
                                .flatten()
                                .unwrap_or(id),
                        )
                    })
                    .collect::<HashSet<_>>();
                let mut verifications = HashMap::<u64, VerificationOrder>::new();
                let mut transports = HashMap::new();
                let mut direct_outcomes = HashMap::new();
                let mut leased_socket = None;
                let mut ambiguous_lease = false;
                // Read each socket before its separate verifier jobs. This
                // bounds their results to the selected SSL_CONNECT without
                // changing the order in which transports are presented.
                let socket = |id: &&u64| related_sources[*id].0.flags & CONNECTION_FLAGS != 0;
                for &dependency in linked
                    .iter()
                    .filter(socket)
                    .chain(linked.iter().filter(|id| !socket(id)))
                {
                    let related_source = related_sources[&dependency].0;
                    let controlling_job = controlling_job.filter(|_| {
                        source_info.timed
                            && http1
                            && related_source.timed
                            && related_source.flags & disk::IS_SOCKET != 0
                    });
                    let mut socket_lease_start = None;
                    let mut lease_at_read_start = None;
                    index.visit(
                        &mut reader,
                        related_source,
                        &disk::VisitScope::Shared(None..setup),
                        |stored| {
                            let event = &stored.value;
                            let event_name = names.event(event);
                            let params = &event["params"];
                            if let Some(job) = controlling_job
                                && event_name == "SOCKET_IN_USE"
                                && matches!(
                                    names.source(&event["source"]),
                                    "SOCKET" | "PROXY_CLIENT_SOCKET"
                                )
                            {
                                match names.phase(event) {
                                    "PHASE_BEGIN" => {
                                        socket_lease_start =
                                            (source_id(&params["source_dependency"]) == Some(job))
                                                .then_some(stored.position);
                                    }
                                    "PHASE_END" => socket_lease_start = None,
                                    _ => {}
                                }
                                if read_failure.as_ref().is_some_and(|read| {
                                    (number(&event["time"]), stored.record) <= read.start
                                }) {
                                    lease_at_read_start = socket_lease_start;
                                }
                            }
                            if matches!(
                                event_name,
                                "TCP_CONNECT"
                                    | "SSL_CONNECT"
                                    | "HOST_RESOLVER_MANAGER_REQUEST"
                                    | "HOST_RESOLVER_IMPL_REQUEST"
                            ) {
                                let phase = names.phase(event);
                                if let Some(ticks) = number(&event["time"]) {
                                    let key = format!("{dependency}:{event_name}");
                                    if phase == "PHASE_BEGIN" {
                                        phase_starts.insert(key, ticks);
                                    } else if phase == "PHASE_END"
                                        && let Some(begin) = phase_starts.remove(&key)
                                    {
                                        timings.insert(
                                            format!(
                                                "NetLog connection {dependency} {event_name} (ms)"
                                            ),
                                            (ticks - begin).to_string(),
                                        );
                                    }
                                }
                            }
                            if event["traceComplete"] == true {
                                // The original event supplies begin timing and
                                // ownership. The synthetic end supplies results.
                                return Ok(ControlFlow::Continue(()));
                            }
                            if event_name == "SSL_READ_ERROR"
                                && (response_end.is_none()
                                    || !stored.original_time.zip(socket_lease_start).is_some_and(
                                        |(time, lease_start)| (time, stored.record) >= lease_start,
                                    ))
                            {
                                // A read error needs a proven socket lease before it can
                                // explain this request's response.
                                return Ok(ControlFlow::Continue(()));
                            }
                            let owner = if event_name.starts_with("CERT_") {
                                certificate_connections
                                    .get(&dependency)
                                    .copied()
                                    .flatten()
                                    .unwrap_or(dependency)
                            } else {
                                dependency
                            };
                            let (transport, tls) = transports
                                .entry(owner)
                                .or_insert_with(|| new_transport(owner));
                            let position = if untimed.contains(&owner) {
                                (0.0, stored.record)
                            } else {
                                stored.position
                            };
                            if owner != dependency
                                && verifications
                                    .get(&owner)
                                    .is_some_and(|order| !order.current(position))
                            {
                                return Ok(ControlFlow::Continue(()));
                            }
                            let ssl_connect = event_name == "SSL_CONNECT";
                            let outcome = ssl_connect
                                .then(|| ssl_connect_outcome(names.phase(event), params))
                                .flatten();
                            if ssl_connect {
                                verifications.entry(owner).or_default().handshake(
                                    position,
                                    names.phase(event),
                                    outcome.is_some(),
                                );
                            }
                            // Preserve partial evidence for diagnostics, but never merge
                            // it into a completed negotiation on the same socket.
                            if ssl_connect
                                && outcome.is_none()
                                && direct_outcomes.contains_key(&owner)
                            {
                                return Ok(ControlFlow::Continue(()));
                            }
                            if let Some(outcome) = outcome {
                                direct_outcomes.insert(owner, outcome);
                                transport.tls_version = None;
                                transport.tls_resumed = None;
                                transport.cipher = None;
                                transport.alpn = None;
                                if outcome == TransportOutcome::Connected {
                                    record_netlog_algorithms(tls, params);
                                } else {
                                    clear_netlog_algorithms(tls);
                                }
                            }
                            for (key, target) in [
                                ("remote_address", &mut transport.peer),
                                ("local_address", &mut transport.local),
                                ("cipher_suite", &mut transport.cipher),
                                ("negotiated_protocol", &mut transport.alpn),
                            ] {
                                if let Some(value) = params.get(key).filter(|v| !v.is_null()) {
                                    *target = Some(
                                        value
                                            .as_str()
                                            .map_or_else(|| value.to_string(), str::to_owned),
                                    );
                                }
                            }
                            if ssl_connect {
                                if let Some(alpn) = params["next_proto"].as_str() {
                                    transport.alpn = Some(alpn.into());
                                }
                                if let Some(resumed) = params["is_resumed"].as_bool() {
                                    transport.tls_resumed = Some(resumed);
                                }
                            }
                            if (ssl_connect || event_name == "SSL_SERVER_HANDSHAKE")
                                && let Some(version) = params["version"].as_str()
                            {
                                transport.tls_version = Some(version.into());
                            }
                            if event_name == "SSL_CERTIFICATES_RECEIVED" {
                                let chain = certificate_chain(
                                    &params["certificates"],
                                    &mut certificates,
                                    &mut result,
                                    canceled,
                                )?;
                                verifications.entry(owner).or_default().peer =
                                    Some((position, chain));
                            }
                            if matches!(event_name, "CERT_VERIFY_PROC" | "CERT_VERIFIER_JOB") {
                                let chain = certificate_chain(
                                    &params["verified_cert"],
                                    &mut certificates,
                                    &mut result,
                                    canceled,
                                )?;
                                verifications.entry(owner).or_default().verifier_result(
                                    tls,
                                    position,
                                    params,
                                    names.phase(event),
                                    chain,
                                );
                            }
                            if matches!(
                                event_name,
                                "QUIC_SESSION_CERTIFICATE_VERIFIED"
                                    | "QUIC_SESSION_CERTIFICATE_VERIFY_FAILED"
                            ) {
                                let verified = event_name == "QUIC_SESSION_CERTIFICATE_VERIFIED";
                                verifications.entry(owner).or_default().record(
                                    tls,
                                    position,
                                    params,
                                    Vec::new(),
                                    verified.then_some(VerificationResult::Verified),
                                );
                                tls.details.insert(
                                    "Chromium QUIC certificate verification".into(),
                                    if verified { "Verified" } else { "Failed" }.into(),
                                );
                                if !verified {
                                    record_tls_failure(tls, transport, event_name, None);
                                }
                            }
                            if event_name == "QUIC_SESSION_CRYPTO_HANDSHAKE_COMPLETE" {
                                direct_outcomes.insert(owner, TransportOutcome::Connected);
                            }
                            if event_name == "SSL_CLIENT_CERT_PROVIDED"
                                && let Some(count) = params["cert_count"].as_i64()
                            {
                                tls.details.insert(
                                    "Chromium client certificate count".into(),
                                    count.to_string(),
                                );
                            }
                            if event_name.starts_with("SSL_")
                                || event_name.starts_with("CERT_")
                                || event_name.starts_with("QUIC_SESSION_CERTIFICATE")
                            {
                                if let Some(value) = params.get("cert_status")
                                    && verifications
                                        .get(&owner)
                                        .is_none_or(|result| result.verdict.is_none())
                                {
                                    tls.details
                                        .insert("Chromium cert_status".into(), value.to_string());
                                }
                                if let Some(value) = params.get("ssl_lib_error") {
                                    tls.details
                                        .insert("Chromium ssl_lib_error".into(), value.to_string());
                                }
                                let error =
                                    integer(&params["net_error"]).filter(|error| *error != 0);
                                if error.is_some() || event_name == "SSL_HANDSHAKE_ERROR" {
                                    record_tls_failure(tls, transport, event_name, error);
                                    // Only a handshake failure supersedes a completed SSL_CONNECT.
                                    if event_name == "SSL_HANDSHAKE_ERROR" {
                                        direct_outcomes.insert(owner, TransportOutcome::TlsFailed);
                                    }
                                }
                            }
                            Ok(ControlFlow::Continue(()))
                        },
                    )?;
                    let lease = if read_failure.is_some() {
                        lease_at_read_start
                    } else {
                        socket_lease_start
                    };
                    if let Some(lease_start) = lease
                        && leased_socket
                            .replace((related_source, lease_start))
                            .is_some()
                    {
                        ambiguous_lease = true;
                    }
                }
                // A recorded handshake outcome can establish a connection
                // despite certificate verification errors the browser waived.
                for (id, outcome) in direct_outcomes {
                    if let Some((transport, _)) = transports.get_mut(&id) {
                        transport.outcome = outcome;
                    }
                }
                let mut response_read_error = None;
                if let (Some(read), Some((socket, lease_start))) = (read_failure, leased_socket)
                    && !ambiguous_lease
                {
                    // HTTP/1.x has an exclusive socket lease. Recover the matching
                    // error after the outgoing or response head and before release.
                    let mut read_error = None;
                    index.visit(
                        &mut reader,
                        socket,
                        &disk::VisitScope::Shared(Some(read.start)..Some(read.failure)),
                        |stored| {
                            let event = &stored.value;
                            let params = &event["params"];
                            match names.event(event) {
                                "SOCKET_IN_USE" => return Ok(ControlFlow::Break(())),
                                "SSL_READ_ERROR"
                                    if event["traceComplete"] != true
                                        && stored.original_time.is_some_and(|time| {
                                            (time, stored.record) >= lease_start
                                        })
                                        && integer(&params["net_error"]) == Some(read.error) =>
                                {
                                    read_error =
                                        Some((stored.record, integer(&params["ssl_lib_error"])));
                                    return Ok(ControlFlow::Break(()));
                                }
                                _ => {}
                            }
                            Ok(ControlFlow::Continue(()))
                        },
                    )?;
                    if let Some((record, ssl_lib_error)) = read_error {
                        response_read_error = Some(record);
                        let (failure_transport, failure_tls) = transports
                            .entry(socket.id)
                            .or_insert_with(|| new_transport(socket.id));
                        if let Some(code) = ssl_lib_error {
                            failure_tls
                                .details
                                .insert("Chromium ssl_lib_error".into(), code.to_string());
                        }
                        record_tls_failure(
                            failure_tls,
                            failure_transport,
                            "SSL_READ_ERROR",
                            Some(read.error),
                        );
                    }
                }
                if response_read_error.is_some()
                    || transports
                        .values()
                        .any(|(transport, _)| transport.outcome == TransportOutcome::TlsFailed)
                {
                    // A recorded network response preserves the HTTP evidence when
                    // a related setup attempt or a post-header TLS read failed.
                    protocol(
                        &mut snapshot,
                        ExchangeBoundary::UpstreamResponse,
                        &response_protocol,
                        None,
                    );
                }
                let leased_id = leased_socket
                    .filter(|_| !ambiguous_lease)
                    .map(|(socket, _)| socket.id);
                for id in linked
                    .iter()
                    .rev()
                    .copied()
                    .filter(|id| Some(*id) != leased_id)
                    .chain(leased_id)
                {
                    let Some((mut transport, mut tls)) = transports.remove(&id) else {
                        continue;
                    };
                    if let Some(order) = verifications.remove(&id) {
                        order.finish(&mut tls);
                    }
                    if !tls.server_chain.is_empty()
                        || !tls.errors.is_empty()
                        || tls.verification.is_some()
                        || !tls.details.is_empty()
                        || transport.tls_version.is_some()
                        || transport.tls_resumed.is_some()
                        || transport.alpn.is_some()
                    {
                        transport.tls = Some(tls);
                    }
                    if transport.tls.is_some()
                        || transport.peer.is_some()
                        || transport.local.is_some()
                        || transport.cipher.is_some()
                        || transport.outcome != TransportOutcome::Unavailable
                    {
                        snapshot.performance.transports.push(transport);
                    }
                }
                if let Some(error) = failed {
                    timings.insert("NetLog network error".into(), error.to_string());
                }
                if request_cancelled {
                    snapshot.terminal = Some(saved_failure(
                        snapshot.metadata.clone(),
                        Some("Cancelled"),
                        Some(crate::netlog_evidence::BROWSER_CANCELLED_REQUEST),
                    ));
                } else if let Some(error) = failed {
                    snapshot.terminal = Some(saved_failure(
                        snapshot.metadata.clone(),
                        None,
                        Some(&format!("Chromium network error {error}")),
                    ));
                }
                snapshot.bodies.push(BodySnapshot {
                    boundary: ExchangeBoundary::ClientRequest,
                    observed_bytes: request_bytes,
                    retained_prefix: bytes::Bytes::new(),
                    truncated: true,
                    trailers: None,
                });
                let bodyless = request.method == "HEAD"
                    || response
                        .as_ref()
                        .is_some_and(|head| matches!(head.status, 204 | 205 | 304));
                let complete = (bodyless || filtered_seen && body_recorded)
                    && request_finished
                    && !interrupted;
                if bodyless {
                    // A 304 can be followed by delivery of the cached representation.
                    // Retain filtered counts separately from network response bytes.
                    response_bytes = 0;
                }
                if let Some(bytes) = filtered_count {
                    timings.insert("NetLog filtered bytes".into(), bytes.to_string());
                }
                timings.insert("NetLog request body".into(), "Not recorded".into());
                let availability = if bodyless {
                    "No body expected"
                } else if complete {
                    "Recorded"
                } else if encoded_chunk_seen {
                    "Incomplete"
                } else if filtered_count.is_some() {
                    "Byte counts only"
                } else {
                    "Not recorded"
                };
                timings.insert("NetLog response body".into(), availability.into());
                let recovered_bytes = if complete && !bodyless {
                    decoded_bytes
                } else {
                    0
                };
                charge(
                    &mut result,
                    // The catalog retains both targets and each request's transport
                    // projection. Certificate DER is already charged once per digest.
                    &serde_json::json!({
                        "request": request,
                        "target": request.target,
                        "response": response,
                        "timings": timings,
                        "performance": snapshot.performance,
                    }),
                )?;
                let body_offset = spool.position()?;
                if recovered_bytes != 0 {
                    spool.reserve_recovered_body(recovered_bytes)?;
                    // Replay only a body whose completion was established during the first pass.
                    let mut remaining = recovered_bytes;
                    let request_span = disk::VisitScope::Request(Some(body_start)..next_hop);
                    index.visit(&mut reader, source_info, &request_span, |stored| {
                        if !stored.synthetic
                            && names.event(&stored.value) == "URL_REQUEST_JOB_FILTERED_BYTES_READ"
                        {
                            decode_chunk(&stored.value["params"], canceled, |bytes| {
                                remaining =
                                    remaining.checked_sub(bytes.len() as u64).ok_or_else(|| {
                                        invalid(
                                            "NetLog filtered body length changed during recovery",
                                        )
                                    })?;
                                spool.append(bytes)
                            })?
                            .ok_or_else(|| {
                                invalid("NetLog filtered body chunk changed during recovery")
                            })?;
                        }
                        Ok(ControlFlow::Continue(()))
                    })?;
                    if remaining != 0 {
                        return Err(invalid(
                            "NetLog filtered body length changed during recovery",
                        ));
                    }
                }
                let mut storage_response = response.clone();
                let mut body_headers = response
                    .as_ref()
                    .map_or_default(|head| head.headers.clone());
                if complete {
                    body_headers.remove_all("content-encoding");
                    body_headers.remove_all("transfer-encoding");
                    body_headers.remove_all("content-length");
                    body_headers.push(
                        HeaderField::try_new("Content-Length", recovered_bytes.to_string())
                            .expect("decimal length"),
                    );
                    if let Some(head) = &mut storage_response {
                        head.headers = body_headers.clone();
                    }
                }
                if response_bytes == 0 && !bodyless {
                    // Default-mode captures may expose only filtered counts.
                    // This is an observation, never evidence of retained bytes.
                    response_bytes = filtered_count.unwrap_or(decoded_bytes);
                }
                spool.publish(
                    &mut result,
                    &mut snapshot,
                    ExchangeBoundary::ClientResponse,
                    body_headers,
                    storage_response,
                    body_offset,
                    recovered_bytes,
                    response_bytes,
                    complete,
                );
                // Use the same completion evidence as Traffic. Lower-level failures
                // can belong to retries and do not decide the step outcome.
                let result_kind = if request_cancelled {
                    "cancelled"
                } else if failed.is_some() {
                    "failed"
                } else if !hop_finished {
                    "incomplete"
                } else if redirect.is_some() {
                    "redirect"
                } else if cached {
                    "cached"
                } else if let Some(head) = &response {
                    if head.status >= 400 {
                        "httpError"
                    } else {
                        "completed"
                    }
                } else {
                    "unknown"
                };
                let path = request
                    .target
                    .path
                    .split(['?', '#'])
                    .next()
                    .unwrap_or_default();
                let destination = if request_head_gaps.method {
                    path.to_owned()
                } else {
                    format!("{} {path}", request.method)
                };
                let recorded_request = disk::Request {
                    result_kind,
                    destination,
                    original: original_id.clone(),
                    host: evidence::host(&first["params"]["url"]),
                    exchange: exchange_id.clone(),
                    source,
                    hop,
                    start: begin.position(),
                    evidence_start,
                    end: next_hop,
                    ordered_by_time: source_info.timed,
                    start_time: start_ticks,
                    setup,
                    status: response.as_ref().map(|head| head.status),
                    cached,
                    outcome: outcome_record.or_else(|| {
                        (local_redirect && redirect.is_some())
                            .then_some(redirect_record)
                            .flatten()
                    }),
                    // Navigate to the exact heads used by Traffic. A retry can
                    // supersede either head, and a later read error can replace
                    // the outcome without replacing the response headers.
                    sent_headers,
                    received_headers: response_end.map(|(_, record)| record),
                    response_read_error,
                    observations: saved_observations,
                    diagnostic_observations,
                    linked,
                };
                // A complete activity can start in an earlier redirect hop.
                // Keep that raw record linked to the hop that owns its end.
                let mut endpoint_links = [recorded_request.outcome, finished_record];
                if endpoint_links[0] == endpoint_links[1] {
                    endpoint_links[1] = None;
                }
                for link in &mut endpoint_links {
                    if let Some(record) = *link
                        && recorded_request.includes_start(reader.meta(record)?, record)
                    {
                        *link = None;
                    }
                }
                requests.push(recorded_request, endpoint_links);
                let body_note = if bodyless {
                    "No response body was expected. Request body bytes are unavailable."
                } else if complete {
                    "Response body recovered from Chromium's complete filtered-byte events. Request body bytes are unavailable."
                } else {
                    "Complete HTTP body bytes are unavailable. Socket bytes are not reconstructed as HTTP bodies."
                };
                result.entries.insert(
                    exchange_id,
                    TraceEntry {
                        started_authority: None,
                        marker_anchor: None,
                        trace_id: trace_id.into(),
                        original_id,
                        original_number: None,
                        saz_source: None,
                        raw_headers: None,
                        timings,
                        protocol_known: !request_protocol.is_empty(),
                        target_known: true,
                        request_head_gaps,
                        request_body_utf8: false,
                        response_body_utf8: false,
                        saz_response_flattened: false,
                        request_ended_before_breakpoints: false,
                        breakpoint_effects: transmog_capture::BreakpointPreviewEffects::default(),
                        client_ip: None,
                        diagnostics: vec![body_note.into()],
                    },
                );
                result.sessions.push(snapshot);
            }
            completed_sources += 1;
            progress(completed_sources, total_sources);
        }
    }
    let body_memory_bytes = spool.finish(&mut result);
    requests.finish();
    let (evidence, summary) = evidence.finish(
        index,
        requests,
        document,
        sockets,
        body_memory_bytes,
        canceled,
    )?;
    result.context["netlog"] = serde_json::to_value(summary)
        .map_err(|_| invalid("The NetLog diagnostic summary is invalid"))?;
    if !result.issues.is_empty() {
        result.notes.push(format!("{} unsupported request URLs. See netlogRequestIssues in Capture details for every source.", result.issues.len()));
        result.context["netlogRequestIssues"] = serde_json::json!(&result.issues);
    }
    result.netlog_evidence = Some(evidence);
    result.sessions.sort_by(|left, right| {
        let (a, source_a, hop_a) = request_order[&left.exchange_id];
        let (b, source_b, hop_b) = request_order[&right.exchange_id];
        a.unwrap_or(f64::INFINITY)
            .total_cmp(&b.unwrap_or(f64::INFINITY))
            .then_with(|| source_a.cmp(&source_b))
            .then_with(|| hop_a.cmp(&hop_b))
    });
    result.notes.push("Request order is inferred from surviving request-start monotonic times; missing times follow timed requests, with ties ordered by first source appearance and redirect hop. It is not an original request number.".into());
    result.notes.push("Chromium request heads, redirect hops, errors, connection context and original NetLog timings are mapped to Traffic. NetLog clocks remain labeled as imported evidence; missing bodies and measurements are not invented.".into());
    Ok(result)
}

#[cfg(test)]
pub(super) fn import_fixture(
    document: &Value,
    prefix: u64,
    trace_id: &str,
    canceled: &AtomicBool,
    progress: &dyn Fn(u64, u64),
    disk: bool,
) -> Result<ImportData, AppError> {
    let bytes = serde_json::to_vec(document).unwrap();
    let decoded = super::decode_netlog(bytes.as_slice(), canceled, Some(Records::select(disk)?))?;
    import(
        decoded.records.unwrap(),
        &decoded.document,
        prefix,
        trace_id,
        canceled,
        progress,
    )
}
