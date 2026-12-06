//! Interpret named `NetLog` constants rather than hard-coding Chromium event IDs.
use super::{
    AppError, AtomicBool, BTreeMap, BodySnapshot, ClientIdentity, Duration, ExchangeBoundary,
    ExchangeId, HashMap, HeaderBlock, HeaderField, ImportData, MAX_SESSIONS, Ordering,
    ResponseHead, SessionTerminal, SystemTime, TraceEntry, TransportObservation, Value, charge,
    empty, empty_snapshot, invalid, metadata, native_request, protocol, string, unavailable,
    version,
};
use super::{BodySpool, Engine, STANDARD};
use crate::traces::{RequestHeadGaps, import_failure};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ops::Deref;
use std::sync::Arc;
use transmog_core::{PublicCertificate, TlsEvidence, VerificationResult};

#[path = "trace_netlog_evidence.rs"]
mod evidence;

#[derive(Clone, Copy)]
struct IndexedEvent<'a> {
    index: Option<usize>,
    value: &'a Value,
}

fn synthetic_end(event: &Value, trace_events: bool) -> bool {
    trace_events && event["_transmogSyntheticEnd"].as_bool() == Some(true)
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
) -> Result<Vec<PublicCertificate>, AppError> {
    let Some(values) = value
        .as_array()
        .or_else(|| value["certificates"].as_array())
    else {
        return Ok(Vec::new());
    };
    if values.len() > 32 {
        return Err(invalid("NetLog certificate chain exceeds its limit"));
    }
    let mut chain = Vec::new();
    for value in values {
        let Some(pem) = value.as_str() else {
            return Err(invalid("Invalid NetLog certificate"));
        };
        if pem.len() > 2 * 1024 * 1024 {
            return Err(invalid("NetLog certificate exceeds its limit"));
        }
        let parsed = boring::x509::X509::from_pem(pem.as_bytes())
            .map_err(|_| invalid("Invalid NetLog public certificate"))?;
        let der = parsed
            .to_der()
            .map_err(|_| invalid("Invalid NetLog public certificate"))?;
        let digest = Sha256::digest(&der)
            .iter()
            .fold(String::new(), |mut output, byte| {
                use std::fmt::Write as _;
                let _ = write!(output, "{byte:02x}");
                output
            });
        if !cache.contains_key(&digest) {
            result.index_bytes = result.index_bytes.saturating_add(der.len());
            if result.index_bytes > super::MAX_HEAD_BYTES {
                return Err(invalid("NetLog certificate index exceeds its limit"));
            }
        }
        let der = cache
            .entry(digest.clone())
            .or_insert_with(|| der.into())
            .clone();
        if !chain
            .iter()
            .any(|certificate: &PublicCertificate| certificate.sha256 == digest)
        {
            chain.push(PublicCertificate {
                sha256: digest,
                der,
                ..Default::default()
            });
        }
    }
    Ok(chain)
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}
type NameTable<'a> = HashMap<i64, &'a str>;

struct Names<'a> {
    events: NameTable<'a>,
    sources: NameTable<'a>,
    phases: NameTable<'a>,
    errors: NameTable<'a>,
}

fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn source_id(value: &Value) -> Option<u64> {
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

fn dependency_direction(event: &str) -> DependencyDirection {
    // A shared resource can report back to the job or request that owns it.
    match event {
        "SOCKET_IN_USE"
        | "HTTP_STREAM_JOB_BOUND_TO_REQUEST"
        | "HOST_RESOLVER_MANAGER_JOB_REQUEST_DETACH" => DependencyDirection::Ignore,
        "HOST_RESOLVER_MANAGER_JOB_REQUEST_ATTACH" => DependencyDirection::Reverse,
        _ => DependencyDirection::Forward,
    }
}

impl<'a> Names<'a> {
    fn new(constants: &'a Value) -> Self {
        let table = |key: &str| {
            constants[key]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(name, id)| Some((integer(id)?, name.as_str())))
                .collect()
        };
        Self {
            events: table("logEventTypes"),
            sources: table("logSourceType"),
            phases: table("logEventPhase"),
            errors: table("netError"),
        }
    }

    fn lookup(table: &NameTable<'a>, value: &'a Value) -> &'a str {
        match integer(value) {
            Some(code) => table.get(&code).copied().unwrap_or_default(),
            None => value.as_str().unwrap_or_default(),
        }
    }

    fn event(&self, event: &'a Value) -> &'a str {
        Self::lookup(&self.events, &event["type"])
    }

    fn source(&self, source: &'a Value) -> &'a str {
        Self::lookup(&self.sources, &source["type"])
    }

    fn phase(&self, event: &'a Value) -> &'a str {
        Self::lookup(&self.phases, &event["phase"])
    }
}

type StatusLine = (u16, String, String);

fn header_lines(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(value.as_str())
        .flat_map(str::lines)
}

fn request_method(params: &Value) -> Option<&str> {
    params["line"]
        .as_str()
        .and_then(|line| line.split_ascii_whitespace().next())
        .into_iter()
        .chain(
            header_lines(&params["headers"])
                .filter_map(|line| line.strip_prefix(":method:").map(str::trim)),
        )
        .find(|method| http::Method::from_bytes(method.as_bytes()).is_ok())
}

fn recorded_status(value: &Value) -> Option<u16> {
    header_lines(value).find_map(|line| {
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
        if line.starts_with("HTTP/") {
            let mut parts = line.splitn(3, ' ');
            let protocol = parts.next().unwrap_or_default().into();
            if let Some(code) = parts.next().and_then(|s| s.parse().ok()) {
                status = Some((code, protocol, parts.next().unwrap_or_default().into()));
            }
        } else if let Some(rest) = line.strip_prefix(":status:") {
            if let Ok(code) = rest.trim().parse() {
                status = Some((code, "HTTP/2".into(), String::new()));
            }
        } else if !line.starts_with(':')
            && let Some((key, value)) = line.split_once(':')
        {
            let (name, value) = (key.trim(), value.trim());
            let field =
                if headers_may_be_redacted && let Some(bytes) = stripped_header_size(name, value) {
                    HeaderField::from_redacted(name, Some(bytes))
                } else {
                    HeaderField::try_new(name, value)
                };
            headers.push(field.map_err(|_| invalid("NetLog contains an invalid HTTP header"))?);
        }
    }
    Ok((headers, status))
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

#[allow(clippy::too_many_lines)]
pub(super) fn import(
    document: &Value,
    prefix: u64,
    trace_id: &str,
    canceled: &AtomicBool,
    progress: &dyn Fn(u64, u64),
    trace_events: bool,
) -> Result<ImportData, AppError> {
    let constants = &document["constants"];
    if !constants.is_object() {
        return Err(invalid("NetLog constants are missing"));
    }
    let headers_may_be_redacted = !matches!(
        constants["logCaptureMode"].as_str(),
        Some("IncludeSensitive" | "Everything")
    );
    let events = document["events"]
        .as_array()
        .ok_or_else(|| invalid("NetLog events must be an array"))?;
    let names = Names::new(constants);
    let mut sources: BTreeMap<u64, Vec<IndexedEvent<'_>>> = BTreeMap::new();
    let mut request_sources = HashSet::new();
    let mut source_appearance = HashMap::new();
    let mut record_count = 0;
    for event in events {
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        let index = (!synthetic_end(event, trace_events)).then(|| {
            let index = record_count;
            record_count += 1;
            index
        });
        if let Some(id) = source_id(&event["source"]) {
            if evidence::request_source(names.source(&event["source"])) {
                request_sources.insert(id);
            }
            let next = source_appearance.len();
            source_appearance.entry(id).or_insert(next);
            sources.entry(id).or_default().push(IndexedEvent {
                index,
                value: event,
            });
        }
    }
    let mut evidence = evidence::Builder::new(record_count);
    for group in sources.values_mut() {
        // An untimed record still belongs at its recorded position within a request.
        if group.iter().any(|event| number(&event["time"]).is_none()) {
            continue;
        }
        group.sort_by(|a, b| {
            number(&a["time"])
                .partial_cmp(&number(&b["time"]))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    let mut result = empty(
        "netlog",
        serde_json::json!({"constants":constants,"polledData":document["polledData"],"userComments":document["userComments"],"fileFormat":document["fileFormat"]}),
    );
    let offset = number(&constants["timeTickOffset"]);
    let mut position = 0;
    let mut spool = BodySpool::new()?;
    let mut certificates = HashMap::new();
    let mut request_order = HashMap::new();
    for (source, group) in &sources {
        if !request_sources.contains(source) {
            continue;
        }
        // A URL_REQUEST source can contain redirect hops. Each start-job owns
        // the following heads until the next start-job; never mix their bodies.
        let starts = group
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                let event = names.event(e);
                event == "URL_REQUEST_START_JOB"
                    && e["params"]["url"].is_string()
                    && names.phase(e) != "PHASE_END"
            })
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        let starts = if starts.is_empty() {
            group
                .iter()
                .position(|e| e["params"]["url"].is_string())
                .into_iter()
                .collect()
        } else {
            starts
        };
        for (hop, begin) in starts.iter().enumerate() {
            if canceled.load(Ordering::Acquire) {
                return Err(unavailable("Trace import canceled"));
            }
            if position >= MAX_SESSIONS {
                return Err(invalid("NetLog exceeds the viewer session limit"));
            }
            let end = starts.get(hop + 1).copied().unwrap_or(group.len());
            let slice = &group[*begin..end];
            let params = &group[*begin]["params"];
            let method = params["method"].as_str();
            let Ok(mut request) =
                native_request(method.unwrap_or("GET"), string(params, "url"), vec![])
            else {
                if result.issues.len() < 512 {
                    result
                        .issues
                        .push(format!("Source {source}: unsupported request URL"));
                }
                continue;
            };
            position += 1;
            let id = ExchangeId(u128::from(prefix) << 64 | position as u128);
            let original_id = format!("{source}:{}", hop + 1);
            let exchange_id = format!("{:032x}", id.0);
            let next_url = starts
                .get(hop + 1)
                .and_then(|&next| group[next]["params"]["url"].as_str());
            evidence.request(&names, &exchange_id, &original_id, hop + 1, slice, next_url)?;
            request_order.insert(
                id,
                (
                    number(&group[*begin]["time"]),
                    source_appearance[source],
                    hop,
                ),
            );
            let start_ticks = number(&group[*begin]["time"]);
            let last_ticks = slice.last().and_then(|event| number(&event["time"]));
            let mut response = None;
            let mut request_protocol = String::new();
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
            let mut failed = None;
            let mut request_bytes = 0_u64;
            let mut response_bytes = 0_u64;
            let mut decoded_bytes = Vec::new();
            let mut body_recorded = true;
            let mut filtered_seen = false;
            let mut request_finished = false;
            let mut finished_ticks = None;
            let mut failure_ticks = None;
            for event in slice {
                let event_name = names.event(event);
                let params = &event["params"];
                let phase = names.phase(event);
                if event_name == "REQUEST_ALIVE" && phase == "PHASE_END" {
                    request_finished = true;
                    finished_ticks = number(&event["time"]);
                }
                if let Some(ticks) = number(&event["time"]) {
                    if phase == "PHASE_BEGIN" {
                        phase_starts.insert(event_name.into(), ticks);
                    } else if phase == "PHASE_END"
                        && let Some(begin) = phase_starts.remove(event_name)
                        && timings.len() < 128
                    {
                        timings.insert(
                            format!("NetLog {event_name} (ms)"),
                            (ticks - begin).to_string(),
                        );
                    }
                }
                if event.index.is_none() {
                    continue;
                }
                if event_name == "URL_REQUEST_JOB_FILTERED_BYTES_READ" {
                    filtered_seen = true;
                    if let Some(data) = params["bytes"]
                        .as_str()
                        .and_then(|text| STANDARD.decode(text).ok())
                        .filter(|bytes| Some(bytes.len() as u64) == params["byte_count"].as_u64())
                    {
                        decoded_bytes.extend_from_slice(&data);
                    } else {
                        body_recorded = false;
                    }
                }
                if dependency_direction(event_name) == DependencyDirection::Forward
                    && let Some(dependency) = source_id(&params["source_dependency"])
                {
                    dependencies.push(dependency);
                }
                if event_name.contains("SEND_REQUEST_HEADERS") {
                    let headers = &params["headers"];
                    if headers.is_string()
                        || headers
                            .as_array()
                            .is_some_and(|lines| lines.iter().all(Value::is_string))
                    {
                        (request.headers, _) = fields(headers, headers_may_be_redacted)?;
                        request_head_gaps.headers = false;
                    }
                    if request_head_gaps.method
                        && let Some(method) = request_method(params)
                    {
                        request.method = method.into();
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
                }
                if event_name.contains("READ_RESPONSE_HEADERS")
                    && recorded_status(&params["headers"])
                        .is_some_and(|status| status == 101 || status >= 200)
                {
                    let (head, status) = fields(&params["headers"], headers_may_be_redacted)?;
                    if let Some((status, proto, text)) = status {
                        response_protocol = proto;
                        reason = text;
                        response = Some(ResponseHead {
                            status,
                            headers: head,
                            source_version: version(&response_protocol),
                        });
                    }
                }
                if let Some(error) = params["net_error"].as_i64().filter(|n| *n < -1)
                    && (event_name.starts_with("URL_REQUEST_JOB_")
                        || matches!(event_name, "URL_REQUEST_START_JOB" | "REQUEST_ALIVE"))
                {
                    failed = Some(error);
                    failure_ticks = number(&event["time"]);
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
            }
            // REQUEST_ALIVE ends the whole redirect chain. The redirect and a
            // subsequent job establish that the browser moved past this hop.
            let redirect = next_url
                .filter(|_| {
                    !request_finished
                        && failed.is_none()
                        && response
                            .as_ref()
                            .is_some_and(|head| redirect_status(head.status))
                })
                .and_then(|_| {
                    slice.iter().rfind(|event| {
                        event.index.is_some() && names.event(event) == "URL_REQUEST_REDIRECTED"
                    })
                });
            let hop_finished = request_finished || redirect.is_some();
            let hop_end = if request_finished {
                finished_ticks
            } else {
                redirect.and_then(|event| number(&event["time"]))
            };
            let elapsed_end = if hop_finished { hop_end } else { last_ticks };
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
                wall(if hop_finished { hop_end } else { failure_ticks }, offset),
            );
            if redirect.is_some() {
                timings.insert(
                    "NetLog completion".into(),
                    "Browser followed the redirect".into(),
                );
            } else if !hop_finished && failed.is_none() {
                snapshot.terminal = Some(import_failure(snapshot.metadata.clone()));
                timings.insert(
                    "NetLog completion".into(),
                    "Request end was not recorded".into(),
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
            let mut visited = HashSet::from([*source]);
            let mut transport = TransportObservation {
                leg: "upstream".into(),
                ..TransportObservation::default()
            };
            let mut tls = TlsEvidence {
                server_name: Some(request.target.host.clone()),
                trust_source: Some("Chromium NetLog (original browser verification)".into()),
                ..TlsEvidence::default()
            };
            while let Some(dependency) = dependencies.pop() {
                if visited.len() >= 128 {
                    break;
                }
                if request_sources.contains(&dependency) || !visited.insert(dependency) {
                    continue;
                }
                if let Some(group) = sources.get(&dependency) {
                    for event in group {
                        let params = &event["params"];
                        let event_name = names.event(event);
                        if dependency_direction(event_name) == DependencyDirection::Forward
                            && let Some(id) = source_id(&params["source_dependency"])
                        {
                            dependencies.push(id);
                        }
                        for (key, target) in [
                            ("remote_address", &mut transport.peer),
                            ("local_address", &mut transport.local),
                            ("version", &mut transport.tls_version),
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
                        let source_type = names.source(&event["source"]);
                        if matches!(source_type, "SOCKET" | "HTTP2_SESSION" | "QUIC_SESSION") {
                            transport.connection_id = dependency.to_string();
                        }
                        if event_name == "SSL_CERTIFICATES_RECEIVED"
                            && tls.chain_source.as_deref() != Some("verified-path")
                        {
                            tls.server_chain = certificate_chain(
                                &params["certificates"],
                                &mut certificates,
                                &mut result,
                            )?;
                            tls.chain_source = Some("peer-presented".into());
                        }
                        if matches!(event_name, "CERT_VERIFY_PROC" | "CERT_VERIFIER_JOB") {
                            let chain = certificate_chain(
                                &params["verified_cert"],
                                &mut certificates,
                                &mut result,
                            )?;
                            if !chain.is_empty() {
                                tls.server_chain = chain;
                                tls.chain_source = Some("verified-path".into());
                            }
                            let phase = names.phase(event);
                            if let Some(error) = params["net_error"].as_i64().or_else(|| {
                                (phase == "PHASE_END" && params.get("verified_cert").is_some())
                                    .then_some(0)
                            }) {
                                tls.verification = Some(if error == 0 {
                                    VerificationResult::Verified
                                } else {
                                    VerificationResult::Rejected {
                                        error_code: i32::try_from(error).unwrap_or(i32::MIN),
                                        depth: None,
                                    }
                                });
                            }
                        }
                        if event_name == "SSL_CONNECT" {
                            if let Some(alpn) = params["next_proto"].as_str() {
                                transport.alpn = Some(alpn.into());
                            }
                            if let Some(resumed) = params["is_resumed"].as_bool() {
                                transport.tls_resumed = Some(resumed);
                            }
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
                            for key in ["cert_status", "is_issued_by_known_root", "ssl_lib_error"] {
                                if let Some(value) = params.get(key) {
                                    tls.details
                                        .insert(format!("Chromium {key}"), value.to_string());
                                }
                            }
                            if let Some(error) =
                                params["net_error"].as_i64().filter(|error| *error != 0)
                            {
                                let message =
                                    format!("Chromium {event_name}: network error {error}");
                                if tls.errors.len() < 16 && !tls.errors.contains(&message) {
                                    tls.errors.push(message);
                                }
                                transport.outcome =
                                    transmog_core::performance::TransportOutcome::TlsFailed;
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
                                        format!("NetLog connection {dependency} {event_name} (ms)"),
                                        (ticks - begin).to_string(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            if !transport.connection_id.is_empty()
                || transport.peer.is_some()
                || !tls.server_chain.is_empty()
                || !tls.errors.is_empty()
            {
                if !tls.server_chain.is_empty()
                    || !tls.errors.is_empty()
                    || transport.tls_version.is_some()
                    || !tls.details.is_empty()
                {
                    transport.tls = Some(tls);
                }
                snapshot.performance.transports.push(transport);
            }
            if let Some(error) = failed {
                timings.insert("NetLog network error".into(), error.to_string());
                snapshot.terminal = Some(import_failure(snapshot.metadata.clone()));
                if let Some(SessionTerminal::Failed(failure)) = &mut snapshot.terminal {
                    failure.message = format!("Chromium network error {error}");
                }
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
                    .is_some_and(|head| matches!(head.status, 204 | 304));
            let complete = (bodyless || filtered_seen && body_recorded)
                && request_finished
                && failed.is_none();
            let mut storage_response = response.clone();
            let mut body_headers = response
                .as_ref()
                .map_or_default(|head| head.headers.clone());
            if complete {
                body_headers.remove_all("content-encoding");
                body_headers.remove_all("transfer-encoding");
                body_headers.remove_all("content-length");
                body_headers.push(
                    HeaderField::try_new("Content-Length", decoded_bytes.len().to_string())
                        .expect("decimal length"),
                );
                if let Some(head) = &mut storage_response {
                    head.headers = body_headers.clone();
                }
            }
            if response_bytes == 0 {
                response_bytes = decoded_bytes.len() as u64;
            }
            spool.add(
                &mut result,
                &mut snapshot,
                ExchangeBoundary::ClientResponse,
                body_headers,
                storage_response,
                complete.then_some(decoded_bytes),
                response_bytes,
            )?;
            charge(
                &mut result,
                &serde_json::json!({"request":request.headers,"response":response.as_ref().map(|r| &r.headers),"timings":timings}),
            )?;
            result.entries.insert(exchange_id, TraceEntry { marker_anchor: None, trace_id: trace_id.into(), original_id, original_number: None, saz_source: None, raw_headers: None, timings, protocol_known: !request_protocol.is_empty(), target_known: true, request_head_gaps, request_body_utf8: false, response_body_utf8: false, saz_response_flattened: false, request_ended_before_breakpoints: false, breakpoint_effects: transmog_capture::BreakpointPreviewEffects::default(), client_ip: None, diagnostics: vec![if complete { "Response body recovered from Chromium's complete filtered-byte events. Request body bytes are unavailable." } else { "Complete HTTP body bytes are unavailable; socket bytes are not reconstructed as HTTP bodies." }.into()] });
            result.sessions.push(snapshot);
            progress(position as u64, sources.len() as u64);
        }
    }
    spool.finish(&mut result);
    let (evidence, summary) = evidence.finish(events, document, &names, canceled, trace_events)?;
    result.index_bytes = result.index_bytes.saturating_add(evidence.index_bytes);
    if result.index_bytes > super::MAX_HEAD_BYTES {
        return Err(invalid("NetLog diagnostic index exceeds its limit"));
    }
    result.context["netlog"] = serde_json::to_value(summary)
        .map_err(|_| invalid("The NetLog diagnostic summary is invalid"))?;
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
