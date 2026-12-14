//! Conventional XML timers are projections of local observations, never remote receipt.
use crate::{
    ArchiveMetadata, SazMode, Session,
    evidence::{
        BREAKPOINT_PREVIEW_EFFECTS_FLAG, CLIENT_BODY_LENGTH_FLAG, HEAD_ENDED_RESPONSE_FLAG,
        UPSTREAM_RESPONSE_FLAG,
    },
    xml_text,
};
use std::{collections::BTreeMap, fmt::Write};
use transmog_core::performance::Milestone;

const XML_COMMENT: &str = "Transmog: XML-incompatible characters are shown as Unicode escapes in metadata. Transmog restores the original text on import.";
const TIMER_SEMANTICS: &str = "Local proxy observations; ClientBeginRequest means complete headers and ClientDoneResponse means processing ended, not peer receipt. Unmeasured required timers use DateTime.MinValue (0001-01-01T00:00:00).";
const SSE_COMMENT: &str = "Parsed SSE events are omitted; retained HTTP response bytes are included. Save TMCap for parsed stream activity.";
const WEBSOCKET_NOT_ESTABLISHED_COMMENT: &str =
    "The WebSocket handshake did not establish a captured connection.";

fn websocket_comment(omitted: u64) -> String {
    format!(
        "WebSocket messages are included. Framing and any HTTP/2 handshake are normalized for SAZ. {omitted} incomplete or unavailable observations were omitted; save TMCap for full stream evidence."
    )
}

fn missing_heads_comment(missing: &[&str]) -> String {
    format!(
        "Transmog placeholder: {} headers were not captured.",
        missing.join(" and ")
    )
}

pub(crate) fn legacy_generated_comment(metadata: &ArchiveMetadata, comment: &str) -> bool {
    if !matches!(
        metadata.flag("x-transmog-terminal", 9),
        Some("active" | "completed" | "failed")
    ) || metadata.flag("x-transmog-timer-semantics", TIMER_SEMANTICS.len())
        != Some(TIMER_SEMANTICS)
        || comment.is_empty()
    {
        return false;
    }
    let missing = ["request", "response"]
        .into_iter()
        .filter(|leg| metadata.flag(&format!("x-transmog-missing-{leg}-head"), 4) == Some("true"))
        .collect::<Vec<_>>();
    let placeholder = (!missing.is_empty()).then(|| missing_heads_comment(&missing));
    let xml = (metadata.flag(xml_text::FLAG, 32) == Some(xml_text::MODE)).then_some(XML_COMMENT);
    let websocket = metadata
        .flag(crate::WEBSOCKET_OMITTED_FLAG, 20)
        .and_then(|value| value.parse::<u64>().ok())
        .map(websocket_comment);
    [
        None,
        websocket.as_deref(),
        Some(SSE_COMMENT),
        Some(WEBSOCKET_NOT_ESTABLISHED_COMMENT),
    ]
    .into_iter()
    .any(|stream| {
        let notes = [placeholder.as_deref(), stream, xml]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        comment == notes.join(" ")
    })
}

pub(crate) fn protocol(session: &Session, boundary: &str) -> String {
    let original = session
        .evidence
        .performance
        .protocols
        .iter()
        .find(|item| item.boundary == boundary)
        .map(|item| item.version.as_str());
    // SAZ is textual HTTP, so HTTP/2 and HTTP/3 are normalized to HTTP/1.1.
    // Their actual versions remain in flags and the extended evidence.
    original
        .filter(|version| matches!(*version, "HTTP/1.0" | "HTTP/1.1"))
        .unwrap_or("HTTP/1.1")
        .into()
}
pub(crate) fn reason<'a>(session: &'a Session<'_>) -> Option<&'a str> {
    session
        .evidence
        .performance
        .protocols
        .iter()
        .find(|item| item.boundary == "client-response")
        .and_then(|item| item.reason.as_deref())
}
fn xml(value: &str, projected: bool) -> String {
    let value = if projected {
        xml_text::project(value)
    } else {
        value.to_owned()
    };
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace(char::from(39), "&apos;")
        .replace('\r', "&#13;")
        .replace('\n', "&#10;")
        .replace('\t', "&#9;")
}

fn xml_metadata_name(name: &str, local: bool) -> bool {
    let mut characters = name.chars();
    (local || name.len() <= 255)
        && name != "xmlns"
        && characters.next().is_some_and(xml_name_start)
        && characters.all(|character| {
            xml_name_start(character)
                || matches!(character, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
        })
}

fn xml_name_start(character: char) -> bool {
    // XML 1.0 NameStartChar, excluding the namespace separator.
    // https://www.w3.org/TR/xml/#NT-NameStartChar
    matches!(
        character,
        'A'..='Z' | '_' | 'a'..='z'
            | '\u{C0}'..='\u{D6}'
            | '\u{D8}'..='\u{F6}'
            | '\u{F8}'..='\u{2FF}'
            | '\u{370}'..='\u{37D}'
            | '\u{37F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}'
    )
}

fn render_session_metrics(
    metrics: Option<&serde_json::Map<String, serde_json::Value>>,
    projected: bool,
    local: bool,
) -> String {
    let mut output = String::new();
    if let Some(metrics) = metrics {
        for (index, (name, value)) in metrics
            .iter()
            .filter(|(name, _)| xml_metadata_name(name, local))
            .filter_map(|(name, value)| Some((name, value.as_str()?)))
            .enumerate()
        {
            if index.is_multiple_of(crate::import::MAX_XML_METADATA_ATTRIBUTES) {
                if index != 0 {
                    if !local {
                        break;
                    }
                    output.push_str("/>");
                }
                output.push_str("<SessionMetrics");
            }
            let _ = write!(output, " {name}=\"{}\"", xml(value, projected));
        }
        if !output.is_empty() {
            output.push_str("/>");
        }
    }
    output
}
pub(crate) fn timestamp(millis: u64) -> Option<String> {
    let nanos = i128::from(millis) * 1_000_000;
    let value = time::OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        value.year(),
        u8::from(value.month()),
        value.day(),
        value.hour(),
        value.minute(),
        value.second(),
        value.millisecond()
    ))
}
pub(crate) const GENERATED_HOST: &str = "x-transmog-generated-request-host";
pub(crate) const ASTERISK_AUTHORITY: &str = "x-transmog-asterisk-authority";

fn saz_source_annotations(
    source: Option<&serde_json::Value>,
    local: bool,
) -> BTreeMap<&'static str, &str> {
    let Some(annotations) = source.and_then(|source| source.pointer("/sazSource/annotations"))
    else {
        return BTreeMap::new();
    };
    crate::import::ANNOTATION_FLAGS
        .into_iter()
        .filter_map(|name| {
            let value = annotations.get(name)?.as_str()?;
            (local || value.len() <= 4096).then_some((name, value))
        })
        .collect()
}

#[derive(Clone, Copy, Default)]
pub(crate) struct RequestProjection<'a> {
    pub headers_missing: bool,
    pub generated_host: bool,
    pub asterisk_authority: Option<&'a str>,
}

fn render_session_timers(
    timers: &BTreeMap<String, String>,
    required: &[&str],
    projected: bool,
    limit: usize,
) -> String {
    const END: &str = "/>";
    const OPTIONAL_TIMING_FIELDS: &[&str] = &[
        "ClientBeginRequest",
        "GotRequestHeaders",
        "ServerConnected",
        "FiddlerBeginRequest",
        "ServerBeginResponse",
        "GotResponseHeaders",
        "DNSTime",
        "TCPConnectTime",
        "HTTPSHandshakeTime",
    ];
    let mut group_prefix = String::from("<SessionTimers");
    for &name in required {
        let _ = write!(
            group_prefix,
            " {name}=\"{}\"",
            xml(&timers[name], projected)
        );
    }
    let empty_group_length = group_prefix.len() + END.len();
    if limit <= empty_group_length {
        group_prefix.push_str(END);
        return group_prefix;
    }

    let core = OPTIONAL_TIMING_FIELDS
        .iter()
        .filter_map(|&name| timers.get_key_value(name));
    let other = timers.iter().filter(|(name, _)| {
        !required.contains(&name.as_str()) && !OPTIONAL_TIMING_FIELDS.contains(&name.as_str())
    });
    let mut output = String::new();
    let mut group = group_prefix.clone();
    let mut field_count = required.len();
    for (name, value) in core.chain(other) {
        let attribute = format!(" {name}=\"{}\"", xml(value, projected));
        let group_full = field_count == crate::import::MAX_XML_METADATA_ATTRIBUTES;
        let extra_group = if group_full { empty_group_length } else { 0 };
        if output.len() + group.len() + END.len() + extra_group + attribute.len() > limit {
            continue;
        }
        if group_full {
            group.push_str(END);
            output.push_str(&group);
            group.clone_from(&group_prefix);
            field_count = required.len();
        }
        group.push_str(&attribute);
        field_count += 1;
    }
    output.push_str(&group);
    output.push_str(END);
    output
}

#[allow(clippy::too_many_lines)] // One explicit, reviewable timer vocabulary projection.
pub(crate) fn render(
    session: &Session,
    id: usize,
    request_incomplete: bool,
    response_incomplete: bool,
    request_projection: RequestProjection<'_>,
    mode: SazMode,
    limit: usize,
) -> Result<String, crate::SazError> {
    const END: &str = "</SessionFlags></Session>";
    const REQUIRED_TIMERS: [&str; 6] = [
        "ClientConnected",
        "ClientDoneRequest",
        "ServerGotRequest",
        "ServerDoneResponse",
        "ClientBeginResponse",
        "ClientDoneResponse",
    ];
    let local = limit == usize::MAX;
    let mut timers = BTreeMap::new();
    let source = session
        .evidence
        .provenance
        .as_ref()
        .and_then(|entry| entry.get("source"));
    let saz_source = source.and_then(|source| source.get("sazSource"));
    let metrics = saz_source
        .and_then(|source| source.get("metrics"))
        .and_then(serde_json::Value::as_object);
    let saz_source = saz_source.filter(|source| source["metricsOnly"].as_bool() != Some(true));
    if let Some(original) = source
        .and_then(|source| source.get("timings"))
        .and_then(serde_json::Value::as_object)
    {
        for (name, value) in original {
            if xml_metadata_name(name, local)
                && let Some(value) = value.as_str()
            {
                timers.insert(name.clone(), value.into());
            }
        }
    }
    for (milestone, name) in [
        (Milestone::ClientConnected, "ClientConnected"),
        (Milestone::RequestHeaders, "ClientBeginRequest"),
        (Milestone::RequestHeaders, "GotRequestHeaders"),
        (Milestone::ClientRequestDone, "ClientDoneRequest"),
        (Milestone::UpstreamConnected, "ServerConnected"),
        (Milestone::UpstreamBegin, "FiddlerBeginRequest"),
        (Milestone::ResponseHeaders, "GotResponseHeaders"),
        (Milestone::UpstreamResponseDone, "ServerDoneResponse"),
        (Milestone::ClientResponseBegin, "ClientBeginResponse"),
        (Milestone::ExchangeDone, "ClientDoneResponse"),
    ] {
        if let Some(point) = session
            .evidence
            .performance
            .points
            .iter()
            .find(|point| point.milestone == milestone)
            && let Some(value) = timestamp(point.unix_millis)
        {
            timers.entry(name.into()).or_insert(value);
        }
    }
    if let Some(started) = session
        .started_unix_nanos
        .and_then(|nanos| u64::try_from(nanos / 1_000_000).ok())
        .and_then(timestamp)
    {
        timers.entry("ClientBeginRequest".into()).or_insert(started);
    }
    if let Some(transport) = session
        .evidence
        .performance
        .transports
        .iter()
        .rev()
        .find(|item| item.leg == "upstream")
    {
        for (name, value) in [
            ("DNSTime", transport.dns_micros),
            ("TCPConnectTime", transport.tcp_micros),
            ("HTTPSHandshakeTime", transport.tls_micros),
        ] {
            if let Some(value) = value {
                timers
                    .entry(name.into())
                    .or_insert_with(|| (value / 1000).to_string());
            }
        }
    }
    // Classic's LoadMetadata passes these six attributes directly to
    // XmlConvert.ToDateTime, even when no timing was measured. Match Fiddler's
    // serialization of an unset DateTime instead of omitting a required field
    // or borrowing a timestamp from a different observation.
    for name in REQUIRED_TIMERS {
        timers
            .entry(name.into())
            .or_insert_with(|| "0001-01-01T00:00:00".into());
    }
    let mut flags = BTreeMap::new();
    let mut negotiation_flags = BTreeMap::new();
    if let Some(failure) = &session.evidence.failure {
        flags.insert("x-transmog-failure-category", failure.category.clone());
        flags.insert("x-transmog-failure-message", failure.message.clone());
    }
    let projected_websocket_response =
        session.response.is_some() && crate::websocket::established(session);
    if let Some(reason) = reason(session).or(projected_websocket_response.then_some(""))
        && (projected_websocket_response
            || session
                .request
                .as_ref()
                .is_some_and(|request| request.method == "CONNECT"))
    {
        flags.insert("x-transmog-original-connect-response-reason", reason.into());
    }
    if let Some(response) = session.response.as_ref()
        && let Some(exported) = crate::connections::opaque_response(session, response)
    {
        let names = exported
            .headers
            .iter()
            .skip(response.headers.len())
            .map(|field| String::from_utf8_lossy(&field.name))
            .collect::<Vec<_>>()
            .join(",");
        if !names.is_empty() {
            flags.insert("x-transmog-connect-export-headers", names);
        }
    }
    if session.kind == crate::SessionKind::ConnectionContext {
        flags.insert("x-transmog-connection-context", "true".into());
        flags.insert("ui-comments", "Transmog: generated connection summary; original CONNECT and ClientHello bytes were not captured.".into());
        flags.insert("x-responsebodytransferlength", "0".into());
    }
    let mut missing = Vec::new();
    if session.request.is_none() {
        flags.insert("x-transmog-missing-request-head", "true".into());
        missing.push("request");
    }
    for (missing, flag) in [
        (
            session.request_method_missing,
            "x-transmog-missing-request-method",
        ),
        (
            session.request_headers_missing || request_projection.headers_missing,
            "x-transmog-missing-request-headers",
        ),
    ] {
        if missing {
            flags.insert(flag, "true".into());
        }
    }
    if request_projection.generated_host && session.request.is_some() {
        flags.insert(GENERATED_HOST, "true".into());
    }
    if !request_projection.generated_host
        && let Some(authority) = request_projection.asterisk_authority
        && (local || authority.len() <= crate::import::MAX_XML_ATTRIBUTE_BYTES)
    {
        flags.insert(ASTERISK_AUTHORITY, authority.into());
    }
    if session.request_ended_before_breakpoints {
        flags.insert("x-transmog-request-ended-before-breakpoints", "true".into());
    }
    if session.request_body_utf8 {
        flags.insert("x-transmog-request-body-utf8", "true".into());
    }
    if session.response_body_utf8 {
        flags.insert("x-transmog-response-body-utf8", "true".into());
    }
    if session.saz_response_flattened {
        flags.insert("x-transmog-saz-response-flattened", "true".into());
    }
    if mode == SazMode::Extended && session.response.is_some() {
        flags.insert("x-transmog-original-response-headers", "true".into());
    }
    if !session.breakpoint_effects.is_empty()
        && let Ok(effects) = serde_json::to_string(&session.breakpoint_effects)
    {
        flags.insert(BREAKPOINT_PREVIEW_EFFECTS_FLAG, effects);
    }
    if session.response.is_none() {
        flags.insert("x-transmog-missing-response-head", "true".into());
        if session.response_body.is_empty() {
            flags.insert("x-transmog-placeholder-response-body", "true".into());
        }
        missing.push("response");
    }
    if !missing.is_empty() {
        flags.insert("ui-comments", missing_heads_comment(&missing));
    }
    if crate::websocket::projects_extended_request(session) {
        flags.insert(crate::WEBSOCKET_REQUEST_PROJECTION_FLAG, "true".into());
        flags.insert("x-transmog-websocket-original-method", "CONNECT".into());
    }
    if session.stream.is_some() || crate::websocket::has_frame_list(session) {
        let note = if crate::websocket::has_frame_list(session) {
            if let Some(request) = &session.request {
                flags.insert(
                    "x-transmog-websocket-original-method",
                    request.method.clone(),
                );
            }
            if let Some(response) = &session.response {
                flags.insert(
                    "x-transmog-websocket-original-status",
                    response.status.to_string(),
                );
            }
            flags.insert("x-transmog-websocket-framing", "Decoded messages reconstructed as uncompressed frames with archive-only zero client masks. Original fragmentation and compression are not retained. DoneRead is the local observation time; send times are unavailable.".into());
            let omitted = source
                .and_then(|source| source.pointer("/sazSource/websocketOmitted"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
                .saturating_add(session.websocket_omitted as u64);
            flags.insert(crate::WEBSOCKET_OMITTED_FLAG, omitted.to_string());
            let mut comment = websocket_comment(omitted);
            if source
                .and_then(|source| source.pointer("/sazSource/websocketHistoryUnavailable"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                flags.insert(crate::WEBSOCKET_HISTORY_UNAVAILABLE_FLAG, "true".into());
                comment.push_str(" The original WebSocket history was unavailable.");
            }
            comment
        } else if session.stream == Some(transmog_core::stream::StreamProtocol::Sse) {
            SSE_COMMENT.into()
        } else {
            WEBSOCKET_NOT_ESTABLISHED_COMMENT.into()
        };
        flags
            .entry("ui-comments")
            .and_modify(|value| {
                value.push(' ');
                value.push_str(&note);
            })
            .or_insert(note);
    }
    flags.insert(
        "x-transmog-terminal",
        match session.terminal {
            crate::TerminalState::Open => "active",
            crate::TerminalState::Completed => "completed",
            crate::TerminalState::Failed if crate::pending_at_save(session) => "active",
            crate::TerminalState::Failed => "failed",
        }
        .into(),
    );
    flags.insert("x-transmog-timer-semantics", TIMER_SEMANTICS.into());
    if let Some(addr) = session
        .evidence
        .client_addr
        .as_ref()
        .and_then(|addr| addr.parse::<std::net::SocketAddr>().ok())
    {
        flags.insert("x-clientIP", addr.ip().to_string());
        if addr.port() != 0 {
            flags.insert("x-clientport", addr.port().to_string());
        }
    } else if let Some(ip) = session.client_ip_without_port {
        flags.insert("x-clientIP", ip.to_string());
    }
    if let Some(transmog_core::ClientIdentity::LocalProcess { pid, name }) =
        &session.evidence.client_identity
        && *pid != 0
    {
        flags.insert(
            "x-processinfo",
            format!("{}:{pid}", name.as_deref().unwrap_or_default()),
        );
    }
    let mut certificate_chain: &[transmog_core::PublicCertificate] = &[];
    let mut certificate_policy = None;
    let mut pipe_info = String::new();
    if let Some(parent) = session.projected_connect_id {
        flags.insert("reused-connect-session-id", parent.to_string());
    }
    if let Some(number) = session
        .evidence
        .provenance
        .as_ref()
        .and_then(|entry| entry.pointer("/source/originalNumber"))
        .filter(|number| number["provenance"].as_str() == Some("SAZ session number"))
        .and_then(|number| number["value"].as_str()?.parse::<u64>().ok())
    {
        flags.insert(crate::ORIGINAL_SAZ_SESSION_FLAG, number.to_string());
    }
    if let Some(parent) = timers.remove(crate::FIDDLER_CONNECT_SESSION_EVIDENCE) {
        flags.insert(crate::ORIGINAL_FIDDLER_CONNECT_FLAG, parent);
    }
    let mut reuse_bits = 0;
    for (leg, reuse_attribute, reuse_field, bit, names) in [
        (
            "client",
            "CltReuse",
            "clientPipeReused",
            0x8,
            ["https-client-protocol", "https-client-cipher"],
        ),
        (
            "upstream",
            "Reused",
            "serverPipeReused",
            0x10,
            ["https-server-protocol", "https-server-cipher"],
        ),
    ] {
        let transport = session
            .evidence
            .performance
            .transports
            .iter()
            .rev()
            .find(|transport| transport.leg == leg);
        if let Some(reused) = saz_source
            .and_then(|source| source.get(reuse_field)?.as_bool())
            .or_else(|| {
                transport
                    .filter(|transport| saz_source.is_none() || transport.shared)
                    .map(|transport| transport.shared)
            })
        {
            let _ = write!(pipe_info, " {reuse_attribute}=\"{reused}\"");
            if reused {
                reuse_bits |= bit;
            }
        }
        if let Some(transport) = transport {
            if leg == "upstream"
                && let Some(tls) = &transport.tls
            {
                certificate_chain = &tls.server_chain;
                certificate_policy = tls.details.get(crate::FIDDLER_CERTIFICATE_POLICY);
                if let Some(parent) = tls.details.get(crate::FIDDLER_CONNECT_SESSION) {
                    flags
                        .entry(crate::ORIGINAL_FIDDLER_CONNECT_FLAG)
                        .or_insert_with(|| parent.clone());
                }
            }
            flags.insert(
                if leg == "client" {
                    "x-transmog-client-connection-id"
                } else {
                    "x-transmog-server-connection-id"
                },
                transport.connection_id.clone(),
            );
            flags.insert(
                if leg == "client" {
                    "x-transmog-client-connection-outcome"
                } else {
                    "x-transmog-server-connection-outcome"
                },
                transport.outcome.as_str().into(),
            );
            for (name, value) in names
                .into_iter()
                .zip([&transport.tls_version, &transport.cipher])
            {
                if let Some(value) = value {
                    flags.insert(name, value.clone());
                }
            }
            if let Some(prefix) = crate::tls::flag_prefix(leg) {
                if let Some(tls) = &transport.tls {
                    if let Some(alps) = &tls.http2_alps {
                        negotiation_flags.extend(crate::tls::alps_flags(alps, prefix));
                        negotiation_flags.insert(format!("{prefix}alps"), alps.summary());
                    }
                    if let Some(alps) = &tls.http3_alps {
                        negotiation_flags
                            .extend(crate::tls::alps_flags(alps, &format!("{prefix}h3-")));
                        negotiation_flags.insert(format!("{prefix}h3-alps"), alps.summary());
                    }
                    if let Some(profile) = &tls.network_profile
                        && let Ok(value) = serde_json::to_string(profile)
                    {
                        negotiation_flags.insert(format!("{prefix}network-profile"), value);
                    }
                    for (label, suffix) in crate::tls::NEGOTIATION_FIELDS {
                        if let Some(value) = tls.details.get(label) {
                            negotiation_flags.insert(format!("{prefix}{suffix}"), value.clone());
                        }
                    }
                }
                if let Some(resumed) = transport.tls_resumed {
                    negotiation_flags
                        .entry(format!("{prefix}session-resumed"))
                        .or_insert_with(|| if resumed { "Yes" } else { "No" }.into());
                }
            }
            if let Some(name) = transport
                .tls
                .as_ref()
                .and_then(|tls| tls.server_name.as_ref())
            {
                flags.insert(
                    if leg == "client" {
                        "https-client-sni"
                    } else {
                        "https-server-sni"
                    },
                    name.clone(),
                );
            }
            if let Some(destination) = &transport.tunnel_destination {
                let flag = if leg == "client" {
                    "x-transmog-connect-destination"
                } else {
                    "x-transmog-server-connect-destination"
                };
                flags.insert(flag, destination.clone());
            }
            if leg == "upstream"
                && let Some(peer) = transport.peer.as_deref()
                && let Ok(ip) = peer
                    .parse::<std::net::IpAddr>()
                    .or_else(|_| peer.parse::<std::net::SocketAddr>().map(|addr| addr.ip()))
            {
                flags.insert("x-hostIP", ip.to_string());
            }
            if let Some(tls) = &transport.tls {
                let prefix = if leg == "client" {
                    "https-client-"
                } else {
                    "https-server-"
                };
                negotiation_flags.extend(
                    conventional_tls_flags(&tls.details, prefix, local)
                        .filter(|(name, _)| !flags.contains_key(name.as_str())),
                );
            }
        }
    }
    for (boundary, name) in [
        ("client-request", "x-transmog-original-request-protocol"),
        ("client-response", "x-transmog-original-response-protocol"),
    ] {
        flags.insert(
            name,
            session
                .evidence
                .performance
                .protocols
                .iter()
                .find(|item| item.boundary == boundary)
                .map_or_else(|| "unavailable".into(), |item| item.version.clone()),
        );
    }
    if request_incomplete {
        flags.insert("log-drop-request-body", "true".into());
    }
    if response_incomplete {
        flags.insert("log-drop-response-body", "true".into());
    }
    if mode == SazMode::Strict
        && let Some(diagnostics) = session
            .evidence
            .provenance
            .as_ref()
            .and_then(|entry| entry.pointer("/source/diagnostics"))
            .and_then(serde_json::Value::as_array)
        && let Some(diagnostic) = diagnostics
            .iter()
            .filter_map(serde_json::Value::as_str)
            .find(|text| {
                text.starts_with(crate::FIDDLER_CONNECT_DIAGNOSTIC) && (local || text.len() <= 8192)
            })
    {
        flags.insert(crate::FIDDLER_CONNECT_DIAGNOSTIC_FLAG, diagnostic.into());
    }
    let source_annotations = saz_source_annotations(source, local);
    for (&name, &value) in &source_annotations {
        if name != "ui-comments" {
            flags.insert(name, value.into());
        }
    }
    let projected = timers
        .values()
        .any(|value| xml_text::needs_projection(value))
        || flags
            .values()
            .any(|value| xml_text::needs_projection(value))
        || source_annotations
            .get("ui-comments")
            .is_some_and(|value| xml_text::needs_projection(value))
        || negotiation_flags
            .values()
            .any(|value| xml_text::needs_projection(value))
        || metrics.is_some_and(|metrics| {
            metrics
                .values()
                .filter_map(serde_json::Value::as_str)
                .any(xml_text::needs_projection)
        })
        || certificate_policy.is_some_and(|value| xml_text::needs_projection(value))
        || certificate_chain.iter().any(|certificate| {
            certificate.recorded_fields.iter().any(|(name, value)| {
                xml_text::needs_projection(name) || xml_text::needs_projection(value)
            })
        });
    if projected {
        flags.insert(xml_text::FLAG, xml_text::MODE.into());
        flags
            .entry("ui-comments")
            .and_modify(|comments| {
                comments.push(' ');
                comments.push_str(XML_COMMENT);
            })
            .or_insert_with(|| XML_COMMENT.into());
    }
    if let Some(note) = flags.remove("ui-comments") {
        let display = source_annotations
            .get("ui-comments")
            .map_or_else(|| note.clone(), |comment| format!("{comment} {note}"));
        flags.insert("ui-comments", display);
        flags.insert(crate::import::GENERATED_UI_COMMENT_FLAG, note);
    } else if let Some(&comment) = source_annotations.get("ui-comments") {
        flags.insert("ui-comments", comment.into());
    }
    let projection_attribute = if projected {
        format!(" {}=\"{}\"", xml_text::ATTRIBUTE, xml_text::MODE)
    } else {
        String::new()
    };
    let mut rendered_flags = String::new();
    for (name, value) in flags.iter().map(|(name, value)| (*name, value)).chain(
        negotiation_flags
            .iter()
            .map(|(name, value)| (name.as_str(), value)),
    ) {
        let _ = write!(
            rendered_flags,
            "<SessionFlag N=\"{name}\" V=\"{}\"/>",
            xml(value, projected)
        );
    }
    let websocket = crate::websocket::has_frame_list(session);
    let connect = !websocket
        && session
            .request
            .as_ref()
            .is_some_and(|request| request.method == "CONNECT");
    let https = !connect
        && session
            .request
            .as_ref()
            .is_some_and(|request| request.target.starts_with("https://"));
    let bit_flags = u32::from(https)
        | 0x400
        | reuse_bits
        | if websocket { 0x40000 } else { 0 }
        | if connect && let Some(blind) = session.evidence.recorded_blind_connect() {
            if blind { 0x1000 } else { 0x2000 }
        } else if connect && session.evidence.has_recorded_saz_source() {
            0
        } else if (session.kind == crate::SessionKind::ConnectionContext
            && session
                .response
                .as_ref()
                .is_some_and(|response| response.status == 200))
            || (connect
                && session.kind == crate::SessionKind::Captured
                && session
                    .evidence
                    .performance
                    .transports
                    .iter()
                    .any(|transport| {
                        transport.leg == "client"
                            && (transport.tls_version.is_some() || transport.tls.is_some())
                    }))
        {
            0x2000
        } else if connect
            && session
                .response
                .as_ref()
                .is_some_and(|response| response.status == 200)
            && crate::connections::opaque_transport(session).is_some()
        {
            0x1000
        } else {
            0
        };
    let mut tunnel_info = String::new();
    let recorded_tunnel = || {
        let fiddler_gateway = connect
            && session.response.as_ref().is_some_and(|response| {
                response
                    .headers
                    .iter()
                    .any(|header| header.name.eq_ignore_ascii_case(b"fiddlergateway"))
            });
        // Conventional source imports get their upstream byte totals from
        // TunnelInfo, independently of the CONNECT outcome or diagnostic.
        if saz_source.is_none() && !fiddler_gateway {
            return None;
        }
        session
            .evidence
            .performance
            .transports
            .iter()
            .rev()
            .find(|transport| {
                transport.leg == "upstream"
                    && (transport.bytes_read.is_some() || transport.bytes_written.is_some())
            })
    };
    if let Some(transport) = crate::connections::opaque_transport(session).or_else(recorded_tunnel)
    {
        for (name, count) in [
            ("BytesEgress", transport.bytes_written),
            ("BytesIngress", transport.bytes_read),
        ] {
            if let Some(count) = count {
                let _ = write!(tunnel_info, " {name}=\"{count}\"");
            }
        }
        tunnel_info = format!("<TunnelInfo{tunnel_info}/>");
    }
    let policy_attribute = certificate_policy.map_or_else(String::new, |value| {
        format!(
            " ServerCertificatePolicyErrors=\"{}\"",
            xml(value, projected)
        )
    });
    let pipe_info = if pipe_info.is_empty() {
        pipe_info
    } else {
        format!("<PipeInfo{pipe_info}/>")
    };
    let missing_only = (session.request.is_none() || session.response.is_none())
        && session.evidence.failure.as_ref().is_some_and(|failure| {
            failure.category == "Body"
                && failure.message == transmog_capture::IMPORTED_INCOMPLETE_MESSAGE
        });
    let aborted = if session.terminal == crate::TerminalState::Failed
        && !missing_only
        && !crate::pending_at_save(session)
    {
        " Aborted=\"true\""
    } else {
        ""
    };
    let mut metadata = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><Session SID=\"{id}\" BitFlags=\"{bit_flags:x}\"{aborted}{projection_attribute}{policy_attribute}>"
    );
    let reserved = metadata.len()
        + pipe_info.len()
        + tunnel_info.len()
        + "<SessionFlags>".len()
        + rendered_flags.len()
        + END.len();
    let chain = render_certificate_summaries(certificate_chain, projected, local);
    let required_timers = render_session_timers(&timers, &REQUIRED_TIMERS, projected, 0);
    let chain = if reserved + required_timers.len() + chain.len() <= limit {
        chain.as_str()
    } else {
        ""
    };
    let rendered_timers = render_session_timers(
        &timers,
        &REQUIRED_TIMERS,
        projected,
        limit.saturating_sub(reserved + chain.len()),
    );
    let _ = write!(metadata, "{rendered_timers}{pipe_info}{tunnel_info}");
    metadata.push_str(chain);
    let metrics = render_session_metrics(metrics, projected, local);
    if metadata.len() + metrics.len() + rendered_flags.len() + "<SessionFlags>".len() + END.len()
        <= limit
    {
        metadata.push_str(&metrics);
    }
    metadata.push_str("<SessionFlags>");
    metadata.push_str(&rendered_flags);
    let client_length = session
        .client_body_length
        .filter(|_| session.request.is_some())
        .map(|length| length.to_string());
    let response = session.upstream_response_head.as_ref();
    let response_flag = if response.is_some_and(|(_, ended)| *ended) {
        HEAD_ENDED_RESPONSE_FLAG
    } else {
        UPSTREAM_RESPONSE_FLAG
    };
    for (name, value) in [
        (CLIENT_BODY_LENGTH_FLAG, client_length.as_deref()),
        (response_flag, response.map(|(head, _)| head.as_str())),
    ] {
        if let Some(value) = value {
            let flag = format!(
                "<SessionFlag N=\"{name}\" V=\"{}\"/>",
                xml(value, projected)
            );
            if metadata.len() + flag.len() + END.len() <= limit {
                metadata.push_str(&flag);
            }
        }
    }
    metadata.push_str(END);
    if metadata.len() > limit {
        return Err(crate::SazError::MetadataLimitExceeded);
    }
    Ok(metadata)
}

fn conventional_tls_flags(
    details: &BTreeMap<String, String>,
    prefix: &str,
    local: bool,
) -> impl Iterator<Item = (String, String)> {
    let mut known = BTreeMap::<String, Option<&String>>::new();
    for (name, value) in details {
        let name = name.to_ascii_lowercase();
        if name.starts_with(prefix)
            && (local || name.len() <= 256 && value.len() <= 4096)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            known
                .entry(name)
                .and_modify(|first| {
                    if *first != Some(value) {
                        *first = None;
                    }
                })
                .or_insert(Some(value));
        }
    }
    known
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| (name, value.clone())))
}

fn render_certificate_summaries(
    certificates: &[transmog_core::PublicCertificate],
    projected: bool,
    local: bool,
) -> String {
    let mut chain = String::new();
    for certificate in certificates.iter().filter(|certificate| {
        (certificate.der.is_empty() || !certificate.recorded_fields.is_empty())
            && certificate.valid_for_capture(local)
    }) {
        let _ = write!(
            chain,
            "<Certificate><CertificateInfo Key=\"sha256thumbprint\" Value=\"{}\"/>",
            certificate.sha256,
        );
        for (name, value) in &certificate.recorded_fields {
            let _ = write!(
                chain,
                "<CertificateInfo Key={} Value={}/>",
                compact_xml_attribute(name, projected),
                compact_xml_attribute(value, projected)
            );
        }
        chain.push_str("</Certificate>");
    }
    if chain.is_empty() {
        chain
    } else {
        format!("<CertificateChainInfo>{chain}</CertificateChainInfo>")
    }
}

fn compact_xml_attribute(value: &str, projected: bool) -> String {
    let value = if projected {
        std::borrow::Cow::Owned(xml_text::project(value))
    } else {
        std::borrow::Cow::Borrowed(value)
    };
    let delimiter = if value.matches('"').count() > value.matches('\'').count() {
        '\''
    } else {
        '"'
    };
    let mut output = String::with_capacity(value.len() + 2);
    output.push(delimiter);
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '"' if delimiter == '"' => output.push_str("&quot;"),
            '\'' if delimiter == '\'' => output.push_str("&apos;"),
            '\r' => output.push_str("&#13;"),
            '\n' => output.push_str("&#10;"),
            '\t' => output.push_str("&#9;"),
            character => output.push(character),
        }
    }
    output.push(delimiter);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_legacy_generated_comments_from_source_annotations() {
        let placeholder = missing_heads_comment(&["response"]);
        let mut metadata = ArchiveMetadata::default();
        metadata.flags.extend([
            ("x-transmog-terminal".into(), "failed".into()),
            ("x-transmog-timer-semantics".into(), TIMER_SEMANTICS.into()),
            ("x-transmog-missing-response-head".into(), "true".into()),
            ("ui-comments".into(), placeholder.clone()),
        ]);
        assert!(metadata.annotations().is_empty());
        let edited = format!("{placeholder} Fixture note");
        metadata.flags.insert("ui-comments".into(), edited.clone());
        assert_eq!(metadata.annotations()["ui-comments"], edited);

        let display = format!("Fixture note {placeholder}");
        metadata.flags.insert("ui-comments".into(), display);
        metadata
            .flags
            .insert(crate::import::GENERATED_UI_COMMENT_FLAG.into(), placeholder);
        assert_eq!(metadata.annotations()["ui-comments"], "Fixture note");
    }

    #[test]
    fn splits_timer_overflow_without_losing_recorded_timing_fields() {
        let mut timings = (0..256)
            .map(|index| (format!("Optional{index:03}"), "1"))
            .collect::<BTreeMap<_, _>>();
        timings.insert("ClientBeginRequest".into(), "2025-01-02T03:04:05Z");
        let mut session = Session::default();
        session.evidence.provenance = Some(serde_json::json!({ "source": { "timings": timings }}));
        let xml = render(
            &session,
            1,
            false,
            false,
            RequestProjection::default(),
            SazMode::Strict,
            crate::SazImportLimits::default().max_metadata_bytes,
        )
        .unwrap();
        assert_eq!(xml.matches("<SessionTimers").count(), 2);
        assert!(xml.contains("Optional255=\"1\""));
        assert!(xml.contains("ClientBeginRequest=\"2025-01-02T03:04:05Z\""));
    }

    #[test]
    fn emits_one_fiddler_host_ip_flag_for_both_peer_shapes() {
        for peer in ["192.0.2.51:8443", "192.0.2.51"] {
            let mut session = Session::default();
            session.evidence.performance.transports.push(
                transmog_core::performance::TransportObservation {
                    leg: "upstream".into(),
                    peer: Some(peer.into()),
                    ..Default::default()
                },
            );
            let xml = render(
                &session,
                1,
                false,
                false,
                RequestProjection::default(),
                SazMode::Strict,
                crate::SazImportLimits::default().max_metadata_bytes,
            )
            .unwrap();
            assert_eq!(
                xml.to_ascii_lowercase().matches("n=\"x-hostip\"").count(),
                1
            );
            assert!(xml.contains("N=\"x-hostIP\" V=\"192.0.2.51\""));
        }
    }

    #[test]
    fn xml_values_preserve_legal_characters_and_project_unrepresentable_ones() {
        let source = "&<>\"'\t\r\n \u{d7ff}\u{e000}\u{fffd}\u{10000}\u{10ffff}";
        let escaped = xml(source, false);
        assert_eq!(
            escaped,
            "&amp;&lt;&gt;&quot;&apos;&#9;&#13;&#10; \u{d7ff}\u{e000}\u{fffd}\u{10000}\u{10ffff}"
        );
        for character in (0..0x20)
            .filter_map(char::from_u32)
            .filter(|character| !matches!(character, '\t' | '\r' | '\n'))
            .chain(['\u{fffe}', '\u{ffff}'])
        {
            assert_eq!(
                xml(&character.to_string(), true),
                format!("\\u{{{:04x}}}", u32::from(character))
            );
        }
        assert_eq!(
            xml("literal\\u{0000}\0", true),
            "literal\\\\u{0000}\\u{0000}"
        );
        assert_eq!(xml("literal\\u{0000}", false), "literal\\u{0000}");
    }
}
