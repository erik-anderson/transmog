//! Static, read-only traffic classifications. No module or body capability is involved.
use crate::{BodyAccess, Error, Inputs, MatchRule, invalid, valid_id};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Disjoint Traffic grants. Visualizer inputs remain HTTP-only.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
pub enum ColumnInputs {
    /// Exact request and response header grants.
    Headers(Inputs),
    /// Inspect current handshake algorithms on established upstream connections.
    Negotiation {
        /// Which public handshake facts to classify.
        #[serde(rename = "upstreamTls")]
        upstream_tls: TlsInput,
    },
    /// Search the verified upstream server path.
    ServerCa {
        /// Named curve of a non-leaf subject public key.
        #[serde(rename = "upstreamServerCaKey")]
        upstream_server_ca_key: CaKeyCurve,
    },
}

/// Public handshake facts available to a static Traffic column.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum TlsInput {
    /// Current key exchange groups and post-quantum handshake signatures.
    Algorithms,
}

/// Fixed negotiation outcomes. Captured strings are never extension labels.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "camelCase")]
pub enum TlsAlgorithm {
    /// Hybrid X25519 and ML-KEM-768.
    X25519Mlkem768,
    /// Hybrid P-256 and ML-KEM-768.
    P256Mlkem768,
    /// Hybrid P-384 and ML-KEM-1024.
    P384Mlkem1024,
    /// Hybrid P-256 and ML-KEM-512.
    P256Mlkem512,
    /// Hybrid ML-KEM-512 and X25519.
    Mlkem512X25519,
    /// Hybrid SM2 and ML-KEM-768.
    Sm2Mlkem768,
    /// Hybrid ML-KEM-1024 and X448.
    Mlkem1024X448,
    /// Pre-standard P-256 and Kyber768.
    P256Kyber768Draft00,
    /// Pre-standard X25519 and Kyber768.
    X25519Kyber768Draft00,
    /// ML-KEM-512.
    Mlkem512,
    /// ML-KEM-768.
    Mlkem768,
    /// ML-KEM-1024.
    Mlkem1024,
    /// ML-DSA-44 handshake signature.
    Mldsa44,
    /// ML-DSA-65 handshake signature.
    Mldsa65,
    /// ML-DSA-87 handshake signature.
    Mldsa87,
    /// SLH-DSA handshake signature, any registered parameter set.
    Slhdsa,
    /// Classical X25519.
    X25519,
    /// Classical X448.
    X448,
    /// Classical NIST P-256.
    P256,
    /// Classical NIST P-384.
    P384,
    /// Classical NIST P-521.
    P521,
    /// Resumption without a fresh exchange.
    NoNewExchange,
    /// Missing, conflicting or unrecognized group.
    Unknown,
    /// No established upstream TLS connection.
    NotApplicable,
}

/// Named EC curves understood by the host.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CaKeyCurve {
    /// NIST P-256.
    Secp256r1,
    /// NIST P-384.
    Secp384r1,
    /// NIST P-521.
    Secp521r1,
}

/// Evidence categories for a CA key. No label means a complete negative.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "camelCase")]
pub enum CaKeyOutcome {
    /// Matched under a recorded Chromium public anchor.
    Public,
    /// Matched under an anchor outside the public set.
    Other,
    /// Matched without recorded root membership.
    TrustUnknown,
    /// Missing connection or certificate data.
    Unknown,
    /// No established upstream TLS connection.
    NotApplicable,
}

/// One literal label and its native condition.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClassificationValue {
    /// Fixed display text; captured header values cannot be interpolated.
    pub value: String,
    /// OR rules with AND conditions; request/response dependencies may be combined.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<MatchRule>,
    /// For CA key columns only, the recorded outcome which supplies this label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<CaKeyOutcome>,
    /// For negotiated TLS columns only, the recorded algorithm or evidence status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<TlsAlgorithm>,
}

/// An optional package-qualified traffic column, evaluated from retained metadata.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClassificationColumn {
    /// Stable identity within the extension, independent of visualizer identities.
    pub id: String,
    /// Inert column heading.
    pub name: String,
    /// Exact grant for one classifier.
    pub inputs: ColumnInputs,
    /// Fixed labels, deduplicated in declaration order when several match.
    pub values: Vec<ClassificationValue>,
}
impl ClassificationColumn {
    /// Validates an inert declaration and all fixed label alternatives.
    /// # Errors
    /// Rejects mixed capabilities, missing outcomes, invalid rules and duplicate labels.
    pub fn validate(&self) -> Result<(), Error> {
        let mut labels = BTreeSet::new();
        if !valid_id(&self.id)
            || !crate::manifest::label(&self.name)
            || self.values.is_empty()
            || self.values.len() > 32
            || self.values.iter().any(|v| {
                if !crate::manifest::label(&v.value) {
                    return true;
                }
                // TLS outcomes must stay distinct under the same comparison
                // used to count and filter them. Preserve header label rules.
                !labels.insert(match self.inputs {
                    ColumnInputs::Headers(_) => v.value.clone(),
                    _ => v.value.to_lowercase(),
                })
            })
        {
            return Err(invalid(
                "Declare bounded classification columns with unique labels",
            ));
        }
        if matches!(self.inputs, ColumnInputs::Negotiation { .. }) {
            let mut algorithms = BTreeSet::new();
            if self.values.iter().any(|v| {
                !v.matches.is_empty()
                    || v.outcome.is_some()
                    || v.algorithm.is_none_or(|a| !algorithms.insert(a))
            }) || algorithms.len() != 24
            {
                return Err(invalid(
                    "Map every TLS algorithm exactly once without CA or header rules",
                ));
            }
            return Ok(());
        }
        if self.values.iter().any(|value| value.algorithm.is_some()) {
            return Err(invalid("Only negotiated TLS columns can match algorithms"));
        }
        let ColumnInputs::Headers(inputs) = &self.inputs else {
            let mut outcomes = BTreeSet::new();
            if self
                .values
                .iter()
                .any(|v| !v.matches.is_empty() || v.outcome.is_none_or(|o| !outcomes.insert(o)))
                || outcomes.len() != 5
            {
                return Err(invalid(
                    "Map every CA key outcome exactly once without header rules",
                ));
            }
            return Ok(());
        };
        inputs.validate()?;
        if [&inputs.request, &inputs.response]
            .into_iter()
            .any(|side| side.body != BodyAccess::None || side.decode_http_content)
        {
            return Err(invalid("Traffic columns cannot read bodies"));
        }
        for value in &self.values {
            if value.outcome.is_some()
                || value.matches.is_empty()
                || value.matches.len() > 32
                || value.matches.iter().any(|rule| {
                    !rule.methods.is_empty()
                        || !rule.path_prefixes.is_empty()
                        || !rule.statuses.is_empty()
                })
            {
                return Err(invalid("Header classifications require only header rules"));
            }
            for rule in &value.matches {
                crate::manifest::validate_rule(inputs, rule)?;
            }
        }
        Ok(())
    }
}

/// Stable identity for a column in settings and table preferences.
pub fn classification_key(extension: &str, column: &str) -> String {
    format!("{extension}:{column}")
}

/// Whether an opaque column identity consists of two valid, bounded identifiers.
pub fn valid_classification_key(key: &str) -> bool {
    key.split_once(':')
        .is_some_and(|(extension, column)| valid_id(extension) && valid_id(column))
}
