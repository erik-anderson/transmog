//! Interpret current handshake evidence consistently in Traffic and Connection details.
use std::collections::BTreeSet;
use transmog_core::performance::TransportObservation;
use transmog_extensions::TlsAlgorithm;

// IANA TLS Supported Groups and SignatureScheme values. Accept only exact recorded
// identifiers. A certificate, cipher suite or list of offered groups proves neither.
const GROUPS: &[(u16, &str, TlsAlgorithm)] = &[
    (23, "P-256", TlsAlgorithm::P256),
    (24, "P-384", TlsAlgorithm::P384),
    (25, "P-521", TlsAlgorithm::P521),
    (29, "X25519", TlsAlgorithm::X25519),
    (30, "X448", TlsAlgorithm::X448),
    (512, "MLKEM512", TlsAlgorithm::Mlkem512),
    (513, "MLKEM768", TlsAlgorithm::Mlkem768),
    (514, "MLKEM1024", TlsAlgorithm::Mlkem1024),
    (4585, "SecP256r1MLKEM512", TlsAlgorithm::P256Mlkem512),
    (4586, "MLKEM512X25519", TlsAlgorithm::Mlkem512X25519),
    (4587, "SecP256r1MLKEM768", TlsAlgorithm::P256Mlkem768),
    (4588, "X25519MLKEM768", TlsAlgorithm::X25519Mlkem768),
    (4589, "SecP384r1MLKEM1024", TlsAlgorithm::P384Mlkem1024),
    (4590, "curveSM2MLKEM768", TlsAlgorithm::Sm2Mlkem768),
    (4591, "MLKEM1024X448", TlsAlgorithm::Mlkem1024X448),
    (
        25497,
        "X25519Kyber768Draft00",
        TlsAlgorithm::X25519Kyber768Draft00,
    ),
    (
        25498,
        "SecP256r1Kyber768Draft00",
        TlsAlgorithm::P256Kyber768Draft00,
    ),
];

fn group_by_id(id: u16) -> Option<(&'static str, TlsAlgorithm)> {
    GROUPS
        .iter()
        .find(|(number, _, _)| *number == id)
        .map(|(_, name, group)| (*name, *group))
}

fn group_by_name(name: &str) -> Option<TlsAlgorithm> {
    match name {
        "secp256r1" => Some(TlsAlgorithm::P256),
        "secp384r1" => Some(TlsAlgorithm::P384),
        "secp521r1" => Some(TlsAlgorithm::P521),
        _ => GROUPS
            .iter()
            .find(|(_, label, _)| label.eq_ignore_ascii_case(name))
            .map(|(_, _, group)| *group),
    }
}

fn classical(group: TlsAlgorithm) -> bool {
    matches!(
        group,
        TlsAlgorithm::X25519
            | TlsAlgorithm::X448
            | TlsAlgorithm::P256
            | TlsAlgorithm::P384
            | TlsAlgorithm::P521
    )
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Protocol {
    BeforeTls13,
    Tls13,
}

pub(crate) fn protocol(version: &str) -> Option<Protocol> {
    match version {
        "TLSv1" | "TLSv1.0" | "TLS 1.0" | "TLSv1.1" | "TLS 1.1" | "TLSv1.2" | "TLS 1.2" => {
            Some(Protocol::BeforeTls13)
        }
        "TLSv1.3" | "TLS 1.3" => Some(Protocol::Tls13),
        _ => None,
    }
}

pub(crate) fn describe_group(
    id: u16,
    version: Option<Protocol>,
) -> Option<(&'static str, &'static str)> {
    let (name, group) = group_by_id(id)?;
    if version == Some(Protocol::BeforeTls13) && !classical(group) {
        return None;
    }
    let kind = if classical(group) {
        "Classical key exchange"
    } else if matches!(
        group,
        TlsAlgorithm::Mlkem512 | TlsAlgorithm::Mlkem768 | TlsAlgorithm::Mlkem1024
    ) {
        "Post-quantum key exchange"
    } else {
        "Hybrid post-quantum key exchange"
    };
    Some((name, kind))
}

pub(crate) fn code(value: &str) -> Option<u16> {
    if value.len() > 6 || value.contains('+') {
        return None;
    }
    match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(hex) => u16::from_str_radix(hex, 16).ok(),
        None => value.parse().ok(),
    }
}

fn signature(name: &str) -> Option<TlsAlgorithm> {
    use TlsAlgorithm::{Mldsa44, Mldsa65, Mldsa87, Slhdsa};
    match name {
        "mldsa44" | "ML-DSA-44" => Some(Mldsa44),
        "mldsa65" | "ML-DSA-65" => Some(Mldsa65),
        "mldsa87" | "ML-DSA-87" => Some(Mldsa87),
        _ => {
            if let Some(set) = name
                .strip_prefix("slhdsa_sha2_")
                .or_else(|| name.strip_prefix("slhdsa_shake_"))
            {
                return matches!(set, "128s" | "128f" | "192s" | "192f" | "256s" | "256f")
                    .then_some(Slhdsa);
            }
            match code(name)? {
                0x0904 => Some(Mldsa44),
                0x0905 => Some(Mldsa65),
                0x0906 => Some(Mldsa87),
                0x0911..=0x091c => Some(Slhdsa),
                _ => None,
            }
        }
    }
}

struct Negotiation<'a> {
    exchange: TlsAlgorithm,
    group_name: Option<&'a str>,
    signatures_current: bool,
}

fn negotiation(transport: &TransportObservation) -> Negotiation<'_> {
    let unknown = Negotiation {
        exchange: TlsAlgorithm::Unknown,
        group_name: None,
        signatures_current: false,
    };
    let detail = |key: &str| transport.tls.as_ref()?.details.get(key).map(String::as_str);
    let observed = transport.tls_version.as_deref().and_then(protocol);
    let recorded = detail("Negotiated TLS version").and_then(protocol);
    let recorded_resumption = match detail("Session resumed") {
        Some("Yes") => Some(true),
        Some("No") => Some(false),
        _ => None,
    };
    let abbreviated = detail("Key exchange") == Some("Not performed (TLS 1.2 session resumed)");
    let version = observed.or(recorded);
    let resumption = transport.tls_resumed.or(recorded_resumption);
    if transport.tls_version.is_some() && observed.is_none()
        || detail("Negotiated TLS version").is_some() && recorded.is_none()
        || detail("Session resumed").is_some() && recorded_resumption.is_none()
        || observed.zip(recorded).is_some_and(|(a, b)| a != b)
        || transport
            .tls_resumed
            .zip(recorded_resumption)
            .is_some_and(|(a, b)| a != b)
        || abbreviated && (resumption == Some(false) || version == Some(Protocol::Tls13))
    {
        return unknown;
    }
    let resumed = resumption == Some(true);
    let pre_tls13 = version == Some(Protocol::BeforeTls13);
    if abbreviated || resumed && pre_tls13 {
        return Negotiation {
            exchange: TlsAlgorithm::NoNewExchange,
            ..unknown
        };
    }
    // Without the protocol version we cannot distinguish a fresh TLS 1.3 group
    // from the historical group on an abbreviated handshake.
    if resumed && version.is_none() {
        return unknown;
    }
    let name = detail("Negotiated group").filter(|name| *name != "Unknown");
    let group = match detail("Negotiated group ID") {
        None => name.and_then(|name| Some((name, group_by_name(name)?))),
        Some(id) => code(id).and_then(group_by_id).and_then(|(canonical, alg)| {
            name.is_none_or(|name| group_by_name(name) == Some(alg))
                .then_some((name.unwrap_or(canonical), alg))
        }),
    }
    .filter(|&(_, group)| !pre_tls13 || classical(group));
    Negotiation {
        exchange: group.map_or(TlsAlgorithm::Unknown, |(_, group)| group),
        group_name: group.map(|(name, _)| name),
        signatures_current: !resumed && !pre_tls13,
    }
}

pub(crate) fn current_group(transport: &TransportObservation) -> Option<&str> {
    negotiation(transport).group_name
}

pub(crate) fn record_algorithms(
    transport: &TransportObservation,
    algorithms: &mut BTreeSet<TlsAlgorithm>,
) {
    let negotiated = negotiation(transport);
    algorithms.insert(negotiated.exchange);
    // Peer authentication on resumption belongs to the original session.
    if negotiated.signatures_current
        && let Some(tls) = &transport.tls
    {
        for key in ["Peer handshake signature", "Local handshake signature"] {
            if let Some(algorithm) = tls.details.get(key).and_then(|name| signature(name)) {
                algorithms.insert(algorithm);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GROUPS, code, describe_group, group_by_name, signature};
    use std::collections::BTreeSet;
    use transmog_extensions::{Manifest, TlsAlgorithm};

    #[test]
    fn every_declared_algorithm_is_reachable_by_registry_number_and_name() {
        let mut outcomes = BTreeSet::from([
            TlsAlgorithm::NotApplicable,
            TlsAlgorithm::NoNewExchange,
            TlsAlgorithm::Unknown,
        ]);
        for &(id, name, algorithm) in GROUPS {
            assert_eq!(describe_group(id, None).unwrap().0, name);
            assert_eq!(group_by_name(name), Some(algorithm));
            assert_eq!(code(&format!("0x{id:04x}")), Some(id));
            assert!(outcomes.insert(algorithm));
        }
        for (id, name) in [
            ("0x0904", "mldsa44"),
            ("0x0905", "mldsa65"),
            ("0x0906", "mldsa87"),
            ("0x0911", "slhdsa_sha2_128s"),
        ] {
            let algorithm = signature(id).unwrap();
            assert_eq!(signature(name), Some(algorithm));
            assert!(outcomes.insert(algorithm));
        }
        let manifest: Manifest =
            serde_json::from_str(include_str!("../../../extensions/tls/manifest.json")).unwrap();
        assert_eq!(
            outcomes,
            manifest.traffic_columns[1]
                .values
                .iter()
                .filter_map(|value| value.algorithm)
                .collect()
        );
    }
}
