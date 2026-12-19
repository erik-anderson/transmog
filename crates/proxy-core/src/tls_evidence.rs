//! Public TLS evidence; certificate bytes are carried privately and stored once.
use crate::VerificationResult;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, sync::Arc};

/// One public X.509 certificate, addressed by its SHA-256 digest.
#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicCertificate {
    /// Lowercase SHA-256 digest of the original DER certificate.
    pub sha256: String,
    /// Exact public DER. Native captures store it in a shared certificate definition,
    /// while message and transport records carry only the digest reference.
    #[serde(skip)]
    pub der: Arc<[u8]>,
    /// Public certificate properties recorded by an archive that omits DER.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recorded_fields: BTreeMap<String, String>,
}
impl fmt::Debug for PublicCertificate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublicCertificate")
            .field("sha256", &self.sha256)
            .field("bytes", &self.der.len())
            .finish_non_exhaustive()
    }
}
impl PublicCertificate {
    /// Checks the bounded reference shape; importers validate DER and its digest.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.valid_for_capture(false)
    }

    /// Check the fingerprint shape and, for restricted readers, certificate budgets.
    /// The archive reader verifies the exact DER bytes against the fingerprint.
    #[must_use]
    pub fn valid_for_capture(&self, local: bool) -> bool {
        self.sha256.len() == 64
            && self.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            && (local || self.der.len() <= 1024 * 1024 && self.recorded_fields.len() <= 16)
            && self.recorded_fields.iter().all(|(name, value)| {
                !name.is_empty() && (local || name.len() <= 64 && value.len() <= 4096)
            })
    }
}

/// Observed ALPS negotiation and exact public server settings bytes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AlpsEvidence {
    /// True only when TLS negotiated ALPS, including an empty server value.
    pub negotiated: bool,
    /// Original server value, without TLS headers or the client settings value.
    pub peer_settings: Arc<[u8]>,
}
/// HTTP/2 evidence uses HTTP/2 frame encoding inside the common byte envelope.
pub type Http2AlpsEvidence = AlpsEvidence;
/// HTTP/3 evidence uses HTTP/3 frame encoding inside the common byte envelope.
pub type Http3AlpsEvidence = AlpsEvidence;

impl AlpsEvidence {
    /// Checks the TLS extension's finite byte bound without rejecting malformed
    /// recorded payloads that users may need to inspect after a failed connection.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.peer_settings.len() <= 65_535 && (self.negotiated || self.peer_settings.is_empty())
    }
    /// Stable recorded negotiation description, separate from configured offers.
    #[must_use]
    pub fn summary(&self) -> String {
        if self.negotiated {
            format!("Negotiated ({} peer bytes)", self.peer_settings.len())
        } else {
            "Not negotiated".into()
        }
    }
}

/// Recorded connection facts needed to understand certificates and TLS failures.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TlsEvidence {
    /// Actual HTTP/3 ALPS negotiation; absent when not recorded or not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http3_alps: Option<Http3AlpsEvidence>,
    /// Actual HTTP/2 ALPS negotiation; absent when not recorded or not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http2_alps: Option<Http2AlpsEvidence>,
    /// Effective recipe when this physical origin connection was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_profile: Option<crate::network_profile::NetworkProfileSnapshot>,
    /// Server name used for the connection, when available.
    pub server_name: Option<String>,
    /// Server certificate chain, leaf first. No private keys or session secrets.
    pub server_chain: Vec<PublicCertificate>,
    /// Client authentication certificate chain, if one was configured or supplied.
    pub client_chain: Vec<PublicCertificate>,
    /// How the server chain was obtained: verification path, presented chain or configured.
    pub chain_source: Option<String>,
    /// Local minimum/maximum TLS version bounds at connection creation.
    pub offered_versions: Vec<String>,
    /// Local cipher suites available at connection creation.
    pub offered_ciphers: Vec<String>,
    /// Local application protocols offered at connection creation.
    pub offered_alpn: Vec<String>,
    /// Source of the trust snapshot, independent of the current machine's trust.
    pub trust_source: Option<String>,
    /// Immutable trust snapshot generation, if this adapter exposes it.
    pub trust_generation: Option<u64>,
    /// Recorded verification result; absent if verification was not reached.
    pub verification: Option<VerificationResult>,
    /// Recorded verification or negotiation explanations without key material.
    pub errors: Vec<String>,
    /// Public negotiated facts and original summary-only TLS fields from imported formats.
    #[serde(default)]
    pub details: BTreeMap<String, String>,
}
impl TlsEvidence {
    /// Canonical capture strings shared by the recorder and older TMCap/SAZ readers.
    pub const PUBLIC_TRUST: &str = "Public trust program";
    /// Encode the verifier result without changing the connection definition hash format.
    #[must_use]
    pub const fn public_trust_label(known: bool) -> &'static str {
        if known {
            "Selected path ends at a known public root"
        } else {
            "Selected path does not end at a known public root"
        }
    }
    /// Root membership of the recorded path. Unrecognized or missing evidence stays unknown.
    #[must_use]
    pub fn known_public_root(&self) -> Option<bool> {
        let recorded = self.details.get(Self::PUBLIC_TRUST);
        let native = recorded.and_then(|label| {
            [true, false]
                .into_iter()
                .find(|known| label == Self::public_trust_label(*known))
        });
        let netlog = self.details.get("Chromium is_issued_by_known_root");
        match (recorded, netlog) {
            (Some(_), None) => native,
            (None, Some(value)) if self.chain_source.as_deref() == Some("verified-path") => {
                value.parse().ok()
            }
            (Some(_), Some(value)) if value.parse().ok() == native => native,
            _ => None,
        }
    }

    /// Checks finite shape before accepting saved evidence.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.valid_for_capture(false)
    }

    /// Check recorded TLS facts with the archive reader's metadata policy.
    /// Protocol checks and certificate references are required at every size.
    #[must_use]
    pub fn valid_for_capture(&self, local: bool) -> bool {
        self.http2_alps
            .as_ref()
            .is_none_or(Http2AlpsEvidence::valid)
            && self
                .http3_alps
                .as_ref()
                .is_none_or(Http2AlpsEvidence::valid)
            && self
                .network_profile
                .as_ref()
                .is_none_or(crate::network_profile::NetworkProfileSnapshot::valid)
            && (local || self.server_chain.len() <= 32 && self.client_chain.len() <= 32)
            && self
                .server_chain
                .iter()
                .chain(&self.client_chain)
                .all(|certificate| certificate.valid_for_capture(local))
            && (local
                || self.offered_versions.len() <= 8
                    && self.offered_ciphers.len() <= 256
                    && self.offered_alpn.len() <= 16
                    && self
                        .offered_versions
                        .iter()
                        .chain(&self.offered_ciphers)
                        .chain(&self.offered_alpn)
                        .all(|value| value.len() <= 256)
                    && self
                        .server_name
                        .as_ref()
                        .is_none_or(|name| name.len() <= 1024)
                    && [&self.chain_source, &self.trust_source]
                        .into_iter()
                        .all(|value| value.as_ref().is_none_or(|value| value.len() <= 1024))
                    && self.errors.len() <= 16
                    && self.errors.iter().all(|value| value.len() <= 2048)
                    && self.details.len() <= 64
                    && self
                        .details
                        .iter()
                        .all(|(key, value)| key.len() <= 256 && value.len() <= 4096))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn alps_requires_recorded_contents_and_distinguishes_absence_from_decline() {
        let mut tls = TlsEvidence::default();
        assert!(
            serde_json::to_value(&tls)
                .unwrap()
                .get("http2Alps")
                .is_none()
        );
        for (negotiated, size, valid) in [
            (true, 0, true),
            (false, 0, true),
            (false, 1, false),
            (true, 65_535, true),
            (true, 65_536, false),
        ] {
            tls.http2_alps = Some(Http2AlpsEvidence {
                negotiated,
                peer_settings: vec![0; size].into(),
            });
            assert_eq!(tls.valid(), valid);
        }
        assert!(
            serde_json::from_value::<Http2AlpsEvidence>(serde_json::json!({"negotiated":true}))
                .is_err()
        );
    }
    #[test]
    fn transport_references_never_serialize_certificate_bytes_or_arbitrary_extra_fields() {
        let certificate = PublicCertificate {
            sha256: "a".repeat(64),
            der: Arc::from(b"public certificate DER".as_slice()),
            ..Default::default()
        };
        let json = serde_json::to_value(&certificate).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 1);
        assert_eq!(json["sha256"], "a".repeat(64));
        assert!(
            serde_json::from_value::<PublicCertificate>(
                serde_json::json!({"sha256":"a".repeat(64),"privateKey":"must not be accepted"})
            )
            .is_err()
        );
        let reopened: PublicCertificate = serde_json::from_value(json).unwrap();
        assert!(reopened.der.is_empty());
        assert!(reopened.valid());
    }
}
