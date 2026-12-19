//! Public certificate inspection shared by live traffic and saved trace windows.
use crate::{AppError, Application, ErrorCategory};
use base64::{Engine, engine::general_purpose::STANDARD};
use boring::x509::{X509, X509NameRef};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use transmog_core::{
    PublicCertificate, TlsEvidence, VerificationResult,
    performance::{TransportObservation, TransportOutcome},
};
use transmog_extensions::CaKeyCurve;
mod alps;
mod context;
pub use alps::AlpsContents;

/// A readable field derived from recorded public certificate bytes.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CertificateField {
    /// Field label.
    pub label: String,
    /// Original value, without display truncation.
    pub value: String,
    /// Visible projection of controls; the original remains available in `value`.
    pub display_value: String,
    /// Explains any differences between the displayed and original text.
    pub display_note: String,
}
/// One deduplicated public X.509 certificate.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CertificateView {
    /// SHA-256 identity of the original DER.
    pub sha256: String,
    /// Subject or a clear indication that DER was not included.
    pub subject: String,
    /// Certificate properties derived from the original bytes.
    pub fields: Vec<CertificateField>,
    /// Public PEM, suitable for copying.
    pub pem: String,
    /// Original public DER for the shared Hex viewer.
    pub der_base64: String,
    /// Explanation when the capture omitted or damaged the public DER.
    pub unavailable: String,
    #[serde(skip)]
    kind: KeyKind,
}
/// Certificate paths and diagnostics for one physical connection.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CertificateConnection {
    /// Stable physical connection identity.
    pub id: String,
    /// Identifies the browser-facing or server-facing leg.
    pub title: String,
    /// Ordered negotiation and recorded verification properties.
    pub fields: Vec<CertificateField>,
    /// Compact summary of recorded protocol, current group and cipher.
    pub summary: String,
    /// Connection identity, recorded trust provenance and configured policy.
    pub policy_fields: Vec<CertificateField>,
    /// Additional original metadata and conflicting recorded values.
    pub diagnostic_fields: Vec<CertificateField>,
    /// Decoded server ALPS and its original bytes, when negotiation was recorded.
    pub alps: Option<AlpsContents>,
    /// Server path, leaf first, referencing the shared certificate list.
    pub server_chain: Vec<String>,
    /// SHA-256 references to matching non-leaf issuers on this verified upstream path.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub p256_ca_fingerprints: Vec<String>,
    /// Client authentication path, if recorded.
    pub client_chain: Vec<String>,
    /// Recorded negotiation and verification failures.
    pub errors: Vec<String>,
}
/// Public TLS context belonging to the selected request's connections.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CertificateInspection {
    /// Preferred current upstream connection, with failed attempts retained for inspection.
    pub default_connection_id: String,
    /// Connections corresponding to the request.
    pub connections: Vec<CertificateConnection>,
    /// Each public certificate appears once, including shared roots.
    pub certificates: Vec<CertificateView>,
}
#[allow(clippy::needless_pass_by_value)]
fn field(label: &str, value: impl ToString) -> CertificateField {
    let value = value.to_string();
    let display_value = context::display_text(&value);
    let value_note = context::display_note(&value);
    let label_note = context::display_note(label);
    CertificateField {
        label: context::display_text(label),
        display_note: if label_note.is_empty() {
            value_note
        } else {
            format!("Label: {label_note} {value_note}")
                .trim_end()
                .to_owned()
        },
        value,
        display_value,
    }
}
fn distinguished_name(name: &X509NameRef) -> String {
    name.entries()
        .map(|entry| {
            format!(
                "{}={}",
                entry.object().nid().short_name().unwrap_or("OID"),
                String::from_utf8_lossy(entry.data().as_slice())
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}
fn certificate_summary(certificate: &PublicCertificate, view: &mut CertificateView) {
    const FIELDS: [(&str, &str); 14] = [
        ("subject", "Subject"),
        ("friendlyname", "Friendly name"),
        ("issuer", "Issuer"),
        ("notbefore", "Valid from"),
        ("notafter", "Valid until"),
        ("serialnumber", "Serial number"),
        ("publickeysignaturealgorithm", "Signature algorithm"),
        ("publickeyalgorithm", "Public key algorithm"),
        ("publickeysize", "Public key size"),
        ("publickeyexponent", "Public key exponent"),
        ("publickeymodulus", "Public key modulus"),
        ("thumbprint", "SHA-1"),
        ("version", "Version"),
        ("extensions", "Extensions"),
    ];
    if let Some(subject) = certificate.recorded_fields.get("subject") {
        view.subject = context::display_text(subject);
    }
    view.fields
        .extend(FIELDS.into_iter().filter_map(|(key, label)| {
            certificate
                .recorded_fields
                .get(key)
                .map(|value| field(label, value))
        }));
    view.unavailable = if certificate.recorded_fields.is_empty() {
        "This capture contains a fingerprint without the public certificate bytes."
    } else {
        "This capture contains certificate properties. Public certificate bytes are unavailable."
    }
    .into();
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeyKind {
    Curve(CaKeyCurve),
    Other,
    Unknown,
}

pub(crate) fn key_kind(parsed: &boring::x509::X509Ref) -> KeyKind {
    use boring::{nid::Nid, pkey::Id};
    let Ok(key) = parsed.public_key() else {
        return KeyKind::Unknown;
    };
    if key.id() != Id::EC {
        return KeyKind::Other;
    }
    match key.ec_key().ok().and_then(|ec| ec.group().curve_name()) {
        Some(Nid::X9_62_PRIME256V1) => KeyKind::Curve(CaKeyCurve::Secp256r1),
        Some(Nid::SECP384R1) => KeyKind::Curve(CaKeyCurve::Secp384r1),
        Some(Nid::SECP521R1) => KeyKind::Curve(CaKeyCurve::Secp521r1),
        Some(_) => KeyKind::Other,
        None => KeyKind::Unknown,
    }
}

pub(crate) fn verified_server_path(transport: &TransportObservation) -> Option<&TlsEvidence> {
    let tls = transport.tls.as_ref()?;
    let (leaf, issuers) = tls.server_chain.split_first()?;
    (transport.leg == "upstream"
        && transport.outcome == TransportOutcome::Connected
        && matches!(tls.verification, Some(VerificationResult::Verified))
        && matches!(
            tls.chain_source.as_deref(),
            Some("verification-path" | "resumed-session-verification-path" | "verified-path")
        )
        // An imported reference can repeat the leaf in an issuer slot.
        // Such a path cannot establish a CA match or a complete negative.
        && !issuers.iter().any(|issuer| issuer.sha256.eq_ignore_ascii_case(&leaf.sha256)))
    .then_some(tls)
}

fn certificate_view(certificate: &PublicCertificate) -> CertificateView {
    let mut view = CertificateView {
        sha256: certificate.sha256.clone(),
        subject: "Certificate bytes unavailable".into(),
        fields: vec![field("SHA-256", &certificate.sha256)],
        pem: String::new(),
        der_base64: String::new(),
        unavailable: String::new(),
        kind: KeyKind::Unknown,
    };
    if certificate.der.is_empty() {
        certificate_summary(certificate, &mut view);
        return view;
    }
    let Ok(parsed) = X509::from_der(&certificate.der) else {
        view.unavailable = "The recorded public certificate could not be parsed.".into();
        return view;
    };
    view.subject = distinguished_name(parsed.subject_name());
    view.fields.extend([
        field("Subject", &view.subject),
        field("Issuer", distinguished_name(parsed.issuer_name())),
        field("Valid from", parsed.not_before()),
        field("Valid until", parsed.not_after()),
    ]);
    view.fields.push(field(
        "Signature algorithm",
        parsed
            .signature_algorithm()
            .object()
            .nid()
            .long_name()
            .unwrap_or("Unknown"),
    ));
    view.kind = key_kind(&parsed);
    if let KeyKind::Curve(curve) = view.kind {
        view.fields.push(field(
            "Named curve",
            match curve {
                CaKeyCurve::Secp256r1 => "P-256 (secp256r1)",
                CaKeyCurve::Secp384r1 => "P-384 (secp384r1)",
                CaKeyCurve::Secp521r1 => "P-521 (secp521r1)",
            },
        ));
    }
    if let Ok(key) = parsed.public_key() {
        let algorithm = match key.id() {
            boring::pkey::Id::RSA => "RSA",
            boring::pkey::Id::EC => "EC",
            boring::pkey::Id::ED25519 => "Ed25519",
            _ => "Other",
        };
        let description = transmog_tls::MlDsaVariant::for_key(&key).map_or_else(
            || format!("{algorithm} · {} bits", key.bits()),
            |variant| match variant {
                transmog_tls::MlDsaVariant::MlDsa44 => "ML-DSA-44".into(),
                transmog_tls::MlDsaVariant::MlDsa65 => "ML-DSA-65".into(),
                transmog_tls::MlDsaVariant::MlDsa87 => "ML-DSA-87".into(),
            },
        );
        view.fields.push(field("Public key", description));
    }
    if let Ok(serial) = parsed
        .serial_number()
        .to_bn()
        .and_then(|number| number.to_hex_str())
    {
        view.fields.push(field("Serial number", serial));
    }
    if let Some(names) = parsed.subject_alt_names() {
        let names = names
            .iter()
            .filter_map(|name| {
                name.dnsname().map(str::to_owned).or_else(|| {
                    name.ipaddress().map(|bytes| match bytes.len() {
                        4 => {
                            std::net::IpAddr::from(<[u8; 4]>::try_from(bytes).expect("four bytes"))
                                .to_string()
                        }
                        16 => std::net::IpAddr::from(
                            <[u8; 16]>::try_from(bytes).expect("sixteen bytes"),
                        )
                        .to_string(),
                        _ => format!("IP: {bytes:?}"),
                    })
                })
            })
            .collect::<Vec<_>>();
        view.fields
            .push(field("Subject alternative names", names.join("\n")));
    }
    view.pem = parsed
        .to_pem()
        .ok()
        .map_or_default(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    view.der_base64 = STANDARD.encode(&certificate.der);
    view
}
impl Application {
    /// Reads public certificate paths and recorded negotiation diagnostics.
    /// Does not perform new verification against this computer's current trust.
    /// # Errors
    /// Returns a missing/evicted selection or invalid certificate evidence error.
    #[allow(clippy::too_many_lines)]
    pub fn inspect_certificates(&self, id: &str) -> Result<CertificateInspection, AppError> {
        let detail = self.session_detail(id)?;
        let from_netlog = detail.saved_evidence.contains_key("NetLog source");
        let mut certificates = BTreeMap::new();
        let mut connections = Vec::new();
        for transport in &detail.performance.transports {
            let mut fields = vec![
                field("Connection", &transport.connection_id),
                field("Outcome", context::outcome_label(transport.outcome)),
            ];
            if detail.terminal_state == "failed" {
                fields.push(field("Request result", &detail.terminal));
            }
            if let Some(peer) = &transport.peer {
                fields.push(field("Peer", peer));
            }
            let (recorded_title, local_title) = if transport.leg == "client" {
                ("Recorded client connection", "Client → Transmog")
            } else {
                ("Recorded server connection", "Transmog → server")
            };
            let mut connection = CertificateConnection {
                id: format!("{}:{}", transport.leg, transport.connection_id),
                title: if from_netlog {
                    "Browser → server"
                } else if detail.saz_pipe_reuse.is_some() {
                    recorded_title
                } else {
                    local_title
                }
                .into(),
                fields,
                summary: String::new(),
                policy_fields: Vec::new(),
                diagnostic_fields: Vec::new(),
                alps: None,
                server_chain: Vec::new(),
                p256_ca_fingerprints: Vec::new(),
                client_chain: Vec::new(),
                errors: Vec::new(),
            };
            if let Some(tls) = &transport.tls {
                if tls.trust_source.as_deref()
                    == Some("Chromium NetLog (original browser verification)")
                {
                    connection.title = "Browser → server".into();
                } else if tls.details.keys().any(|key| {
                    key.starts_with("HAR ") || key.to_ascii_lowercase().starts_with("https-")
                }) {
                    connection.title = recorded_title.into();
                }
                if !tls.valid_for_capture(detail.trace_id.is_some()) {
                    return Err(AppError::new(
                        ErrorCategory::InvalidInput,
                        "The recorded TLS evidence is invalid",
                        false,
                    ));
                }
                for (label, value) in [
                    ("Server name", &tls.server_name),
                    ("Chain source", &tls.chain_source),
                    ("Recorded trust source", &tls.trust_source),
                ] {
                    if let Some(value) = value {
                        connection.policy_fields.push(field(label, value));
                    }
                }
                if let Some(generation) = tls.trust_generation {
                    connection
                        .policy_fields
                        .push(field("Recorded trust generation", generation));
                }
                if let Some(profile) = &tls.network_profile {
                    connection
                        .policy_fields
                        .push(field("Network profile", &profile.name));
                    connection
                        .policy_fields
                        .push(field("Profile revision", profile.revision));
                    connection
                        .policy_fields
                        .push(field("Profile baseline", &profile.base_profile));
                    let roots = match profile.settings.root_store {
                        crate::RootStore::Os => "Public OS Root Store",
                        crate::RootStore::ChromiumBundled => "Bundled Chromium Root Store",
                        crate::RootStore::ChromeInstalled => {
                            "Installed Chrome Root Store (fall back to bundled)"
                        }
                        crate::RootStore::Webview2Installed => {
                            "Installed WebView2 Root Store (fall back to Chromium bundled)"
                        }
                    };
                    connection.policy_fields.push(field(
                        "Profile local certificate trust",
                        if profile.settings.local_certificates {
                            "Enabled for Chromium stores; OS trust includes local roots"
                        } else {
                            "Disabled for Chromium stores; OS trust includes local roots"
                        },
                    ));
                    connection
                        .policy_fields
                        .push(field("Selected root store", roots));
                    connection.policy_fields.push(field(
                        "Effective network settings",
                        serde_json::to_string(&profile.settings).unwrap_or_default(),
                    ));
                }
                let verification = match &tls.verification {
                    Some(VerificationResult::Verified) => {
                        "Verified by the original connection".into()
                    }
                    Some(VerificationResult::Rejected { error_code, depth }) => format!(
                        "Rejected (code {error_code}, depth {})",
                        depth.map_or_else(|| "unavailable".into(), |depth| depth.to_string())
                    ),
                    None => "Not recorded or verification was not reached".into(),
                };
                connection
                    .fields
                    .push(field("Recorded verification", verification));
                for (label, values) in [
                    ("TLS version bounds", &tls.offered_versions),
                    ("Available cipher suites", &tls.offered_ciphers),
                    ("Offered ALPN", &tls.offered_alpn),
                ] {
                    if !values.is_empty() {
                        connection
                            .policy_fields
                            .push(field(label, values.join(", ")));
                    }
                }
                connection.errors = tls
                    .errors
                    .iter()
                    .map(|error| context::display_text(error))
                    .collect();
                for (chain, references) in [
                    (&tls.server_chain, &mut connection.server_chain),
                    (&tls.client_chain, &mut connection.client_chain),
                ] {
                    let mut seen = BTreeSet::new();
                    for certificate in chain {
                        if seen.insert(&certificate.sha256) {
                            references.push(certificate.sha256.clone());
                        }
                        certificates
                            .entry(certificate.sha256.clone())
                            .and_modify(|view: &mut CertificateView| {
                                if view.der_base64.is_empty() {
                                    let complete = certificate_view(certificate);
                                    if !complete.der_base64.is_empty()
                                        || complete.fields.len() > view.fields.len()
                                    {
                                        *view = complete;
                                    }
                                }
                            })
                            .or_insert_with(|| certificate_view(certificate));
                    }
                }
            }
            context::organize(&mut connection, transport);
            connections.push(connection);
        }
        let preferred = detail
            .performance
            .transports
            .iter()
            .rev()
            .find(|transport| {
                transport.leg == "upstream"
                    && transport.outcome == transmog_core::performance::TransportOutcome::Connected
            })
            .or_else(|| {
                detail
                    .performance
                    .transports
                    .iter()
                    .rev()
                    .find(|transport| transport.leg == "upstream")
            });
        let default_connection_id = preferred.map_or_else(
            || {
                connections
                    .first()
                    .map_or_else(|| "unavailable".into(), |connection| connection.id.clone())
            },
            |transport| format!("{}:{}", transport.leg, transport.connection_id),
        );
        for (connection, transport) in connections.iter_mut().zip(&detail.performance.transports) {
            let outcome = context::outcome_label(transport.outcome);
            connection.title = format!(
                "{} · {outcome} · {}",
                connection.title,
                context::display_text(&transport.connection_id)
            );
            if let Some(tls) = verified_server_path(transport) {
                for (index, reference) in tls.server_chain.iter().enumerate().skip(1) {
                    let Some(cert) = certificates.get(&reference.sha256) else {
                        continue;
                    };
                    if reference.der.is_empty()
                        || cert.kind != KeyKind::Curve(CaKeyCurve::Secp256r1)
                    {
                        continue;
                    }
                    if connection.p256_ca_fingerprints.is_empty() {
                        connection.title.push_str(" · P-256 CA");
                    }
                    connection
                        .p256_ca_fingerprints
                        .push(reference.sha256.clone());
                    connection
                        .fields
                        .push(field(&format!("P-256 CA at depth {index}"), &cert.subject));
                }
            }
        }
        if connections.is_empty() && !from_netlog {
            connections.push(CertificateConnection {
                id: "unavailable".into(),
                title: "TLS context unavailable".into(),
                fields: vec![field("Request result", detail.terminal)],
                summary: "TLS negotiation unavailable".into(),
                policy_fields: vec![],
                diagnostic_fields: vec![],
                alps: None,
                server_chain: vec![],
                p256_ca_fingerprints: vec![],
                client_chain: vec![],
                errors: vec![],
            });
        }
        Ok(CertificateInspection {
            default_connection_id,
            connections,
            certificates: certificates.into_values().collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppConfig, BodyStoreConfig, TraceImportRequest, TraceSaveFormat, TraceSaveOptions,
    };
    use std::sync::Arc;
    use transmog_capture::{CaptureLimits, CaptureRecord, CaptureRecordKind, CaptureWriter};
    use transmog_core::{
        TlsEvidence,
        performance::{PerformanceEvidence, TransportObservation, TransportOutcome},
    };
    use transmog_tls::{EndpointIdentity, ProxyCa};

    fn configured_client_chain(
        ca: &ProxyCa,
        leaf: &transmog_tls::IssuedLeaf,
    ) -> Vec<PublicCertificate> {
        let trust = transmog_tls::PemTrustSource::from_pem(
            &ca.certificate_pem().unwrap(),
            "recorded client chain",
        )
        .unwrap();
        let tls = transmog_tls::UpstreamTlsContextFactory::new(
            Arc::new(transmog_tls::TrustSnapshot::load(&trust, 1).unwrap()),
            transmog_tls::UpstreamTlsPolicy::default(),
        )
        .with_client_authentication(
            leaf.certificate.clone(),
            leaf.private_key.clone(),
            vec![ca.certificate().clone()],
        );
        let context = tls.hyper_connector().unwrap();
        let capture = tls.capture(None, vec![]);
        capture.completed(&boring::ssl::Ssl::new(context.context()).unwrap(), false);
        capture.snapshot().client_chain
    }
    fn fixture(path: &std::path::Path) -> (Vec<PublicCertificate>, Vec<u8>) {
        let ca = ProxyCa::generate("Recorded certificate test root", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let chain = [&leaf.certificate, ca.certificate()]
            .into_iter()
            .map(|certificate| {
                let der = certificate.to_der().unwrap();
                let digest = certificate
                    .digest(boring::hash::MessageDigest::sha256())
                    .unwrap();
                let sha256 = digest.iter().fold(String::new(), |mut output, byte| {
                    use std::fmt::Write as _;
                    let _ = write!(output, "{byte:02x}");
                    output
                });
                PublicCertificate {
                    sha256,
                    der: der.into(),
                    ..Default::default()
                }
            })
            .collect::<Vec<_>>();
        let client_chain = configured_client_chain(&ca, &leaf);
        assert_eq!(client_chain, chain);
        write_fixture(path, chain.clone(), client_chain, CaptureLimits::default());
        (chain, ca.private_key_pem_pkcs8().unwrap())
    }

    fn write_fixture(
        path: &std::path::Path,
        server_chain: Vec<PublicCertificate>,
        client_chain: Vec<PublicCertificate>,
        limits: CaptureLimits,
    ) {
        let mut writer = CaptureWriter::new(std::fs::File::create(path).unwrap(), limits).unwrap();
        let evidence = PerformanceEvidence {
            transports: vec![TransportObservation {
                leg: "upstream".into(),
                connection_id: "recorded-h2".into(),
                outcome: TransportOutcome::TlsFailed,
                tls: Some(TlsEvidence {
                    server_name: Some("localhost".into()),
                    server_chain,
                    client_chain,
                    verification: Some(VerificationResult::Rejected {
                        error_code: 20,
                        depth: Some(1),
                    }),
                    offered_versions: vec!["TLSv1.3".into()],
                    offered_ciphers: vec!["TLS_AES_128_GCM_SHA256".into()],
                    errors: vec![
                        "Certificate issuer was not trusted by the recorded snapshot".into(),
                    ],
                    ..TlsEvidence::default()
                }),
                ..TransportObservation::default()
            }],
            ..PerformanceEvidence::default()
        };
        for id in [1, 2] {
            let kinds = [
                CaptureRecordKind::RequestHead {
                    boundary: transmog_core::observe::ExchangeBoundary::ClientRequest,
                    method: "GET".into(),
                    target: "https://localhost/certificate".into(),
                    headers: vec![],
                },
                CaptureRecordKind::ResponseHead {
                    boundary: transmog_core::observe::ExchangeBoundary::ClientResponse,
                    status: 502,
                    headers: vec![],
                },
                CaptureRecordKind::Performance(evidence.clone()),
                CaptureRecordKind::Failed {
                    category: "Upstream".into(),
                    message: "Recorded TLS verification failure".into(),
                },
            ];
            for (sequence, kind) in kinds.into_iter().enumerate() {
                writer
                    .append(&CaptureRecord {
                        sequence: sequence as u64,
                        exchange_id: id,
                        kind,
                    })
                    .unwrap();
            }
        }
        writer.seal().unwrap();
        drop(writer);
    }
    async fn open(path: std::path::PathBuf, cache: std::path::PathBuf) -> Application {
        let app = Application::new(AppConfig {
            body_store: Some(BodyStoreConfig::product_default(cache)),
            ..AppConfig::default()
        })
        .unwrap();
        app.import_trace(
            TraceImportRequest {
                password: None,
                path,
                operation_id: "certificates".into(),
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        app
    }
    #[tokio::test]
    async fn certificate_paths_failures_and_deduplication_survive_native_saz_and_har() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("original.tmcap");
        let (chain, private_key) = fixture(&path);
        let recovered = transmog_capture::recover(
            std::fs::File::open(&path).unwrap(),
            CaptureLimits::default(),
        )
        .unwrap();
        assert_eq!(recovered.records.iter().filter(|record| matches!(&record.kind,CaptureRecordKind::Unknown { kind,.. } if kind == "public-certificate")).count(), 2);
        let paths = recovered
            .records
            .iter()
            .filter_map(|record| match &record.kind {
                CaptureRecordKind::Performance(performance) => {
                    Some(&performance.transports[0].tls.as_ref().unwrap().server_chain)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(Arc::ptr_eq(&paths[0][1].der, &paths[1][1].der));
        let app = open(path, root.path().join("cache-original")).await;
        for (index, format, extension) in [
            (0, TraceSaveFormat::Native, "tmcap"),
            (1, TraceSaveFormat::SazExtended, "saz"),
            (2, TraceSaveFormat::Har, "har"),
        ] {
            let saved = root.path().join(format!("saved-{index}.{extension}"));
            app.save_traffic_trace(
                saved.clone(),
                TraceSaveOptions {
                    format,
                    ..TraceSaveOptions::default()
                },
            )
            .await
            .unwrap();
            let raw = std::fs::read(&saved).unwrap();
            assert!(
                !raw.windows(private_key.len())
                    .any(|window| window == private_key)
            );
            let reopened = open(saved, root.path().join(format!("cache-{index}"))).await;
            let rows = reopened
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap();
            assert_eq!(rows.sessions.len(), 2);
            let inspection = reopened.inspect_certificates(&rows.sessions[0].id).unwrap();
            assert_eq!(inspection.certificates.len(), 2);
            let connection = inspection
                .connections
                .iter()
                .find(|connection| connection.id.ends_with("recorded-h2"))
                .unwrap();
            assert_eq!(
                connection.server_chain,
                chain
                    .iter()
                    .map(|certificate| certificate.sha256.clone())
                    .collect::<Vec<_>>()
            );
            assert_eq!(connection.client_chain, connection.server_chain);
            assert!(
                connection
                    .fields
                    .iter()
                    .any(|field| field.label == "Key exchange" && field.value == "Unavailable")
            );
            assert!(connection.errors[0].contains("not trusted"));
            assert!(
                connection
                    .fields
                    .iter()
                    .any(|field| field.value.contains("Rejected (code 20"))
            );
            let leaf = inspection
                .certificates
                .iter()
                .find(|certificate| certificate.sha256 == chain[0].sha256)
                .unwrap();
            assert!(leaf.subject.contains("localhost"));
            assert!(leaf.pem.starts_with("-----BEGIN CERTIFICATE-----"));
            assert_eq!(
                STANDARD.decode(&leaf.der_base64).unwrap(),
                chain[0].der.as_ref()
            );
            assert!(
                leaf.fields
                    .iter()
                    .any(|field| field.label == "Subject alternative names"
                        && field.value == "localhost")
            );
        }
    }
    #[tokio::test]
    async fn large_canonical_public_certificate_survives_desktop_save_and_inspection() {
        use boring::hash::MessageDigest;
        use std::fmt::Write as _;
        let ca = ProxyCa::generate("Large certificate test", 1).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let template = &leaf.certificate;
        let mut builder = X509::builder().unwrap();
        builder.set_version(2).unwrap();
        builder.set_serial_number(template.serial_number()).unwrap();
        builder.set_subject_name(template.subject_name()).unwrap();
        builder.set_issuer_name(template.subject_name()).unwrap();
        builder.set_pubkey(&leaf.private_key).unwrap();
        builder.set_not_before(template.not_before()).unwrap();
        builder.set_not_after(template.not_after()).unwrap();
        // A private, non-critical extension holding a one MiB OCTET STRING.
        let data = format!("DER:0483100000{}", "00".repeat(1024 * 1024));
        builder
            .append_extension(
                &boring::x509::X509Extension::new(None, None, "1.2.3.4.5", &data).unwrap(),
            )
            .unwrap();
        builder
            .sign(&leaf.private_key, MessageDigest::sha256())
            .unwrap();
        let certificate = builder.build();
        let der = certificate.to_der().unwrap();
        assert!(der.len() > 1024 * 1024);
        let sha256 = certificate
            .digest(MessageDigest::sha256())
            .unwrap()
            .iter()
            .fold(String::new(), |mut output, byte| {
                let _ = write!(output, "{byte:02x}");
                output
            });
        let public = PublicCertificate {
            sha256,
            der: der.clone().into(),
            ..Default::default()
        };
        assert!(!public.valid());
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large.tmcap");
        write_fixture(&path, vec![public], vec![], CaptureLimits::format_maximum());
        let app = open(path, root.path().join("cache")).await;
        for (name, format) in [
            ("saved.har", TraceSaveFormat::Har),
            ("saved.tmcap", TraceSaveFormat::Native),
            ("extended.saz", TraceSaveFormat::SazExtended),
        ] {
            let saved = root.path().join(name);
            app.save_traffic_trace(
                saved.clone(),
                TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let reopened = open(saved, root.path().join(format!("{name}-cache"))).await;
            let rows = reopened
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap();
            let inspection = reopened.inspect_certificates(&rows.sessions[0].id).unwrap();
            assert_eq!(inspection.certificates.len(), 1);
            assert_eq!(
                STANDARD
                    .decode(&inspection.certificates[0].der_base64)
                    .unwrap(),
                der
            );
        }
    }

    #[test]
    fn ml_dsa_public_keys_have_parameter_set_names() {
        let ca = ProxyCa::generate("ML-DSA viewer root", 2).unwrap();
        for (variant, expected) in [
            (transmog_tls::MlDsaVariant::MlDsa44, "ML-DSA-44"),
            (transmog_tls::MlDsaVariant::MlDsa65, "ML-DSA-65"),
            (transmog_tls::MlDsaVariant::MlDsa87, "ML-DSA-87"),
        ] {
            let leaf = ca
                .issue_with_algorithm(
                    EndpointIdentity::parse("localhost").unwrap(),
                    1,
                    transmog_tls::LeafKeyAlgorithm::MlDsa(variant),
                )
                .unwrap();
            let certificate = PublicCertificate {
                der: leaf.certificate.to_der().unwrap().into(),
                ..PublicCertificate::default()
            };
            let view = certificate_view(&certificate);
            assert!(
                view.fields
                    .iter()
                    .any(|field| field.label == "Public key" && field.value == expected)
            );
        }
    }

    #[test]
    fn public_certificate_definitions_reject_private_keys_trailing_data_and_wrong_digest() {
        let root = tempfile::tempdir().unwrap();
        let (chain, key) = fixture(&root.path().join("certificates.tmcap"));
        for der in [key, {
            let mut der = chain[0].der.to_vec();
            der.extend_from_slice(b"trailing secret");
            der
        }] {
            let digest = boring::hash::hash(boring::hash::MessageDigest::sha256(), &der).unwrap();
            let sha256 = digest.iter().fold(String::new(), |mut output, byte| {
                use std::fmt::Write as _;
                let _ = write!(output, "{byte:02x}");
                output
            });
            let definition = transmog_capture::CertificateDefinition { sha256, der };
            assert!(definition.validate().is_err());
            assert!(definition.validate_for_capture(true).is_err());
        }
        let wrong_digest = transmog_capture::CertificateDefinition {
            sha256: "0".repeat(64),
            der: chain[0].der.to_vec(),
        };
        assert!(wrong_digest.validate().is_err());
        assert!(wrong_digest.validate_for_capture(true).is_err());
    }
}
