//! Transport and proxy diagnostics recorded in conventional SAZ session metadata.
use std::{collections::BTreeMap, net::IpAddr};

use sha2::{Digest, Sha256};
use transmog_core::{
    RequestHead, TlsEvidence,
    performance::{TransportObservation, TransportOutcome},
};
use transmog_saz::{
    ArchiveBody, ArchiveMetadata, ArchiveSession, FIDDLER_CONNECT_DIAGNOSTIC, SazArchive, tls_alps,
    tls_http3_alps, tls_negotiation_details_for_capture, tls_network_profile,
};

use super::saz_tunnel_destination;
use crate::{AppError, trace_body::SourceReader};

#[derive(Clone, Copy)]
pub(super) enum FiddlerConnect {
    Established,
    DnsFailed,
}

impl FiddlerConnect {
    pub(super) fn recorded(
        session: &ArchiveSession,
        request: Option<&RequestHead>,
    ) -> Option<Self> {
        if request?.method != "CONNECT"
            || session.metadata.flags.contains_key("x-transmog-terminal")
        {
            return None;
        }
        let response = session.response.as_ref()?;
        let status = response.response_head().ok()?.status;
        if (200..300).contains(&status)
            && response.headers.values("fiddlergateway").next().is_some()
            && session.metadata.flag("x-responsebodytransferlength", 32) == Some("0")
        {
            Some(Self::Established)
        } else if status == 502
            && response.start_line.splitn(3, ' ').nth(2) == Some("Fiddler - DNS Lookup Failed")
            && session.metadata.flag("x-failsession-when", 128).is_some()
        {
            Some(Self::DnsFailed)
        } else {
            None
        }
    }

    pub(super) fn outcome(self) -> TransportOutcome {
        match self {
            Self::Established => TransportOutcome::Connected,
            Self::DnsFailed => TransportOutcome::DnsFailed,
        }
    }
}

pub(super) fn read_connect_diagnostic(
    archive: &mut SazArchive<SourceReader>,
    body: &ArchiveBody,
    local: bool,
    canceled: impl Fn() -> bool,
) -> Result<String, transmog_saz::SazError> {
    let in_original =
        || format!("{FIDDLER_CONNECT_DIAGNOSTIC} is available in the original archive.");
    if !local && body.wire_bytes > 7900 {
        return Ok(in_original());
    }
    // Fiddler appends the diagnostic to the archive member beyond the HTTP
    // entity, so HTTP framing and omitted-body hints do not describe it.
    let diagnostic_body = ArchiveBody {
        dropped: false,
        chunked: false,
        ..body.clone()
    };
    let mut diagnostic = Vec::new();
    archive.copy_body(&diagnostic_body, &mut diagnostic, canceled)?;
    Ok(std::str::from_utf8(&diagnostic).map_or_else(
        |_| in_original(),
        |text| format!("{FIDDLER_CONNECT_DIAGNOSTIC}\n{text}"),
    ))
}

pub(super) fn observations(
    session: &ArchiveSession,
    request: Option<&RequestHead>,
    import_id: u64,
    generated_outcomes: &BTreeMap<String, Option<TransportOutcome>>,
    fiddler_connect: Option<FiddlerConnect>,
    local: bool,
) -> Result<Vec<TransportObservation>, AppError> {
    let mut transports = Vec::new();
    let metadata = &session.metadata;
    let decrypting_connect =
        metadata.decrypting_tunnel() && request.is_some_and(|request| request.method == "CONNECT");
    let upstream_tunnel = metadata.blind_tunnel() || decrypting_connect;
    for leg in ["client", "upstream"] {
        let client = leg == "client";
        let flag_leg = if client { "client" } else { "server" };
        let id_limit = if local { usize::MAX } else { 128 };
        let saved_id = metadata
            .flag(&format!("x-transmog-{flag_leg}-connection-id"), id_limit)
            .filter(|id| !id.is_empty());
        let outcome = metadata
            .flag(&format!("x-transmog-{flag_leg}-connection-outcome"), 64)
            .and_then(|value| serde_json::from_value(serde_json::Value::String(value.into())).ok())
            .or_else(|| {
                if client {
                    return None;
                }
                fiddler_connect
                    .map(FiddlerConnect::outcome)
                    .or_else(|| generated_outcomes.get(saved_id?).copied().flatten())
            });
        let parent = (!client)
            .then(|| metadata.fiddler_connect_session())
            .flatten();
        let socket = (!client)
            .then(|| metadata.flag("x-serversocket", id_limit))
            .flatten()
            .filter(|socket| !socket.is_empty());
        let reuse = metadata.pipe_reuse(leg);
        let tls = recorded_tls(metadata, leg, parent, client && decrypting_connect, local);
        let peer = if client {
            None
        } else {
            metadata
                .flag("x-hostip", 128)
                .and_then(|ip| ip.parse::<IpAddr>().ok())
                .map(|ip| ip.to_string())
        };
        let bytes_read = tunnel_bytes(metadata, client, "BytesIngress");
        let bytes_written = tunnel_bytes(metadata, client, "BytesEgress");
        if tls.is_none()
            && outcome.is_none()
            && socket.is_none()
            && reuse.is_none()
            && parent.is_none()
            && peer.is_none()
            && saved_id.is_none()
            && bytes_read.is_none()
            && bytes_written.is_none()
        {
            continue;
        }
        let connection_id = saved_id.map_or_else(
            || connection_id(import_id, &session.source_id, leg, socket),
            str::to_owned,
        );
        let (tls_version, cipher, tls_resumed, tls) = tls.map_or((None, None, None, None), |tls| {
            (tls.version, tls.cipher, tls.resumed, Some(tls.evidence))
        });
        let known_connect_leg = upstream_tunnel
            || tls.is_some()
            || outcome.is_some_and(|outcome| {
                !matches!(
                    outcome,
                    TransportOutcome::Connected | TransportOutcome::Unavailable
                )
            });
        transports.push(TransportObservation {
            leg: leg.into(),
            connection_id,
            outcome: outcome.unwrap_or_default(),
            tunnel_destination: recorded_tunnel_destination(
                metadata,
                request,
                client,
                known_connect_leg,
                local,
            )?,
            peer,
            shared: reuse.unwrap_or_default(),
            bytes_read,
            bytes_written,
            tls_version,
            cipher,
            tls_resumed,
            tls,
            ..Default::default()
        });
    }
    Ok(transports)
}

fn tunnel_bytes(metadata: &ArchiveMetadata, client: bool, name: &str) -> Option<u64> {
    if client {
        return None;
    }
    metadata
        .tunnel_info
        .get(name)?
        .replace(',', "")
        .parse()
        .ok()
}

fn recorded_tunnel_destination(
    metadata: &ArchiveMetadata,
    request: Option<&RequestHead>,
    client: bool,
    known_connect_leg: bool,
    local: bool,
) -> Result<Option<String>, AppError> {
    saz_tunnel_destination(
        local,
        if client {
            metadata.flag("x-transmog-connect-destination", usize::MAX)
        } else {
            metadata
                .flag("x-transmog-server-connect-destination", usize::MAX)
                .or_else(|| {
                    request
                        .filter(|request| known_connect_leg && request.method == "CONNECT")
                        .map(|request| request.target.authority.as_str())
                })
        },
    )
}

fn connection_id(import_id: u64, session_id: &str, leg: &str, socket: Option<&str>) -> String {
    if let Some(socket) = socket {
        let digest = Sha256::digest(socket);
        format!("saz-{import_id:016x}-socket-{}", hex::encode(&digest[..16]))
    } else {
        format!("saz-{import_id:016x}-{session_id}-{leg}")
    }
}

struct RecordedTls {
    version: Option<String>,
    cipher: Option<String>,
    resumed: Option<bool>,
    evidence: TlsEvidence,
}

fn negotiated_version_and_cipher(
    metadata: &ArchiveMetadata,
    prefix: &str,
    details: &BTreeMap<String, String>,
    local: bool,
) -> (Option<String>, Option<String>) {
    let limit = if local { usize::MAX } else { 512 };
    let value = |suffix: &str| metadata.flag(&format!("{prefix}{suffix}"), limit);
    let negotiated = |label: &str, suffix: &str, alias: &str| {
        details
            .get(label)
            .filter(|value| value.len() <= limit)
            .map(String::as_str)
            .or_else(|| value(suffix))
            .or_else(|| value(alias))
            .filter(|value| {
                !value.eq_ignore_ascii_case("none") && !value.eq_ignore_ascii_case("<none>")
            })
            .map(str::to_owned)
    };
    let tls_version = negotiated("Negotiated TLS version", "protocol", "protocolversion").map(
        |value| match value.as_str() {
            "Tls" | "Tls10" => "TLSv1.0".into(),
            "Tls11" => "TLSv1.1".into(),
            "Tls12" => "TLSv1.2".into(),
            "Tls13" => "TLSv1.3".into(),
            _ => value,
        },
    );
    let cipher = negotiated("Negotiated cipher", "cipher", "ciphersuite");
    (tls_version, cipher)
}

fn recorded_tls(
    metadata: &ArchiveMetadata,
    leg: &str,
    parent: Option<u64>,
    decrypting_connect: bool,
    local: bool,
) -> Option<RecordedTls> {
    let client = leg == "client";
    let prefix = if client {
        "https-client-"
    } else {
        "https-server-"
    };
    let mut details = tls_negotiation_details_for_capture(&metadata.flags, leg, local);
    if decrypting_connect {
        details.insert("Fiddler CONNECT tunnel".into(), "Decrypting".into());
    }
    let (tls_version, cipher) = negotiated_version_and_cipher(metadata, prefix, &details, local);
    let http2_alps = tls_alps(&metadata.flags, leg);
    let http3_alps = tls_http3_alps(&metadata.flags, leg);
    let network_profile = tls_network_profile(&metadata.flags, leg);
    let (server_chain, chain_source) = if client || metadata.certificate_chain.is_empty() {
        (Vec::new(), None)
    } else {
        (
            metadata.certificate_chain.clone(),
            Some("Fiddler SAZ certificate summaries".into()),
        )
    };
    let certificate_policy = if client {
        None
    } else {
        metadata.certificate_policy_errors.as_deref()
    };
    let optional_flag_limit = if local {
        usize::MAX
    } else {
        64 - usize::from(certificate_policy.is_some()) - usize::from(parent.is_some())
    };
    append_fiddler_tls_flags(&mut details, &metadata.flags, prefix, optional_flag_limit);
    let recorded_tls = tls_version.is_some()
        || cipher.is_some()
        || !details.is_empty()
        || !server_chain.is_empty()
        || http2_alps.is_some()
        || http3_alps.is_some()
        || network_profile.is_some()
        || certificate_policy.is_some_and(certificate_policy_reports_errors);
    if !recorded_tls {
        return None;
    }
    if let Some(policy) = certificate_policy
        && (local || details.len() < 64)
    {
        details.insert(
            transmog_saz::FIDDLER_CERTIFICATE_POLICY.into(),
            policy.into(),
        );
    }
    if let Some(parent) = parent
        && (local || details.len() < 64)
    {
        details.insert(
            transmog_saz::FIDDLER_CONNECT_SESSION.into(),
            parent.to_string(),
        );
    }

    Some(RecordedTls {
        version: tls_version,
        cipher,
        resumed: match details.get("Session resumed").map(String::as_str) {
            Some("Yes") => Some(true),
            Some("No") => Some(false),
            _ => None,
        },
        evidence: TlsEvidence {
            http2_alps,
            http3_alps,
            network_profile,
            server_name: metadata
                .flag(
                    &format!("{prefix}sni"),
                    if local { usize::MAX } else { 1024 },
                )
                .map(str::to_owned),
            server_chain,
            chain_source,
            details,
            ..Default::default()
        },
    })
}

fn append_fiddler_tls_flags(
    details: &mut BTreeMap<String, String>,
    flags: &BTreeMap<String, String>,
    prefix: &str,
    limit: usize,
) {
    for (key, value) in flags {
        if details.len() >= limit {
            break;
        }
        if key.to_ascii_lowercase().starts_with(prefix)
            && (limit == usize::MAX || key.len() <= 256 && value.len() <= 4096)
            && !value.eq_ignore_ascii_case("none")
            && !value.eq_ignore_ascii_case("<none>")
        {
            details.insert(key.clone(), value.clone());
        }
    }
}

fn certificate_policy_reports_errors(policy: &str) -> bool {
    !["", "none", "<none>", "0"]
        .iter()
        .any(|default| policy.trim().eq_ignore_ascii_case(default))
}
