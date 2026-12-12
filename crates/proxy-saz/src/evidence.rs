//! Bounded namespaced evidence accompanying normalized SAZ message members.
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use transmog_capture::{BreakpointPreviewEffects, CapturedHeader, SavedHeaderFields};
use transmog_core::{
    HeaderBlock, HeaderField, HttpLegVersion, ResponseHead, performance::PerformanceEvidence,
};

pub(crate) const CLIENT_BODY_LENGTH_FLAG: &str = "x-transmog-client-request-body-length";
pub(crate) const HEAD_ENDED_RESPONSE_FLAG: &str = "x-transmog-head-ended-upstream-response";
pub(crate) const UPSTREAM_RESPONSE_FLAG: &str = "x-transmog-upstream-response-head";
pub(crate) const BREAKPOINT_PREVIEW_EFFECTS_FLAG: &str = "x-transmog-breakpoint-preview-effects-v1";
const MAX_EXTENDED_HEADER_FIELDS: usize = 16_384;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UpstreamResponseEvidence {
    status: u16,
    version: HttpLegVersion,
    headers: Vec<CapturedHeader>,
}

impl UpstreamResponseEvidence {
    pub(crate) fn encode(
        status: u16,
        version: HttpLegVersion,
        headers: &[CapturedHeader],
        limits: crate::SazLimits,
    ) -> Option<String> {
        let limit = if limits == crate::SazLimits::format_maximum() {
            usize::MAX
        } else {
            crate::import::MAX_XML_ATTRIBUTE_BYTES
        };
        let header_bytes = headers
            .iter()
            .map(|field| field.name.len() + field.value.as_ref().map_or(0, Vec::len))
            .sum::<usize>();
        if header_bytes > limit {
            return None;
        }
        let encoded = serde_json::to_string(&Self {
            status,
            version,
            headers: headers.to_vec(),
        })
        .ok()?;
        (encoded.len() <= limit).then_some(encoded)
    }
}

impl crate::ArchiveMetadata {
    /// Known hook changes that affect evaluation of a reconstructed message.
    pub fn breakpoint_preview_effects(&self) -> BreakpointPreviewEffects {
        self.flags
            .get(BREAKPOINT_PREVIEW_EFFECTS_FLAG)
            .and_then(|value| serde_json::from_str(value).ok())
            .unwrap_or_default()
    }

    /// Exact client body length available to the proxy when it received the request head.
    pub fn client_request_body_length(&self) -> Option<u64> {
        self.flags.get(CLIENT_BODY_LENGTH_FLAG)?.parse().ok()
    }

    /// Original upstream response head and whether it ended without body frames.
    pub fn upstream_response_head(&self) -> Option<(ResponseHead, bool)> {
        let (encoded, ended_at_headers) = self
            .flags
            .get(HEAD_ENDED_RESPONSE_FLAG)
            .map(|value| (value, true))
            .or_else(|| {
                self.flags
                    .get(UPSTREAM_RESPONSE_FLAG)
                    .map(|value| (value, false))
            })?;
        // XML attributes have already passed the archive reader's limits.
        let UpstreamResponseEvidence {
            status,
            version,
            headers,
        } = serde_json::from_str(encoded).ok()?;
        if !(100..=999).contains(&status) || ended_at_headers && version == HttpLegVersion::Http1 {
            return None;
        }
        let fields = headers
            .into_iter()
            .map(|field| match field.value {
                Some(value) => HeaderField::from_recorded(field.name, value),
                None => HeaderField::from_redacted(field.name, field.original_value_bytes),
            })
            .collect::<Result<_, _>>()
            .ok()?;
        Some((
            ResponseHead {
                status,
                source_version: version,
                headers: HeaderBlock::from_fields(fields),
            },
            ended_at_headers,
        ))
    }
}

/// Optional Transmog evidence for one conventional SAZ session.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionEvidence {
    /// Extension schema version, currently one.
    pub schema: u32,
    /// Native exchange identifier before archive renumbering.
    pub native_exchange_id: Option<String>,
    /// Local milestones, work, physical transports and actual boundary protocols.
    #[serde(default)]
    pub performance: PerformanceEvidence,
    /// Original entry/source association, retained as bounded untrusted data.
    pub provenance: Option<serde_json::Value>,
    /// Exact saved workspace order, independent of conventional SAZ renumbering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_order: Option<String>,
    /// Original source endpoint, including its port when known.
    pub client_addr: Option<String>,
    /// Recorded caller identity, independent of the computer opening the archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_identity: Option<transmog_core::ClientIdentity>,
    /// Recorded terminal failure, independent of synthetic SAZ responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureEvidence>,
    /// Original request and response fields, including redacted presence/sizes.
    #[serde(default, deserialize_with = "read_header_list")]
    pub request_headers: Option<Vec<CapturedHeader>>,
    /// Original response fields before normalized SAZ framing.
    #[serde(default, deserialize_with = "read_header_list")]
    pub response_headers: Option<Vec<CapturedHeader>>,
    /// Original request trailers.
    #[serde(default)]
    pub request_trailers: Vec<CapturedHeader>,
    /// Original response trailers.
    #[serde(default)]
    pub response_trailers: Vec<CapturedHeader>,
}

fn read_header_list<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<CapturedHeader>>, D::Error> {
    // The archive reader checks the containing member against its own limits.
    Option::<SavedHeaderFields>::deserialize(deserializer)?
        .map(|fields| fields.into_decoded(usize::MAX).map_err(D::Error::custom))
        .transpose()
}

fn serialize_evidence(
    evidence: &mut SessionEvidence,
    compact: bool,
) -> Result<Vec<u8>, crate::SazError> {
    if !compact {
        return Ok(serde_json::to_vec(evidence)?);
    }
    let request = evidence.request_headers.take();
    let response = evidence.response_headers.take();
    let bytes = (|| {
        let mut json = serde_json::to_value(&*evidence)?;
        let limit = crate::SazImportLimits::default().max_metadata_bytes;
        for (key, fields) in [("requestHeaders", &request), ("responseHeaders", &response)] {
            if let Some(fields) = fields {
                let compact = SavedHeaderFields::compact(fields, limit)
                    .map_err(|_| crate::SazError::MetadataLimitExceeded)?;
                json[key] = serde_json::to_value(compact)?;
            }
        }
        Ok(serde_json::to_vec(&json)?)
    })();
    evidence.request_headers = request;
    evidence.response_headers = response;
    bytes
}

/// Captured failure category and operator-facing description.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FailureEvidence {
    /// Native failure category.
    pub category: String,
    /// Recorded explanation without generated HTTP diagnostics.
    pub message: String,
}
impl SessionEvidence {
    pub(crate) fn has_recorded_saz_source(&self) -> bool {
        self.provenance
            .as_ref()
            .and_then(|entry| entry.pointer("/source/sazSource"))
            .is_some_and(|source| {
                source.is_object() && source["metricsOnly"].as_bool() != Some(true)
            })
    }

    pub(crate) fn recorded_blind_connect(&self) -> Option<bool> {
        self.provenance
            .as_ref()?
            .pointer("/source/sazSource/blindConnect")?
            .as_bool()
    }

    fn upstream_certificate_chain_mut(
        &mut self,
    ) -> Option<&mut [transmog_core::PublicCertificate]> {
        self.performance
            .transports
            .iter_mut()
            .rev()
            .find(|transport| transport.leg == "upstream")?
            .tls
            .as_mut()
            .map(|tls| tls.server_chain.as_mut_slice())
    }

    pub(crate) fn recover_conventional_certificate_properties(
        &mut self,
        summaries: &[transmog_core::PublicCertificate],
    ) -> usize {
        let mut bytes = 0;
        if let Some(chain) = self.upstream_certificate_chain_mut()
            && chain.len() == summaries.len()
            && chain.iter().zip(summaries).all(|(certificate, summary)| {
                certificate.sha256.eq_ignore_ascii_case(&summary.sha256)
            })
        {
            for (certificate, summary) in chain.iter_mut().zip(summaries) {
                if certificate.recorded_fields.is_empty() {
                    certificate
                        .recorded_fields
                        .clone_from(&summary.recorded_fields);
                    bytes += certificate
                        .recorded_fields
                        .iter()
                        .map(|(key, value)| key.len() + value.len())
                        .sum::<usize>();
                }
            }
        }
        bytes
    }

    pub(crate) fn valid(&self, max_metadata_bytes: usize) -> bool {
        self.schema == 1
            && self.request_order.as_ref().is_none_or(|value| {
                value.len() <= 20
                    && value.bytes().all(|byte| byte.is_ascii_digit())
                    && value.parse::<u64>().is_ok_and(|value| value > 0)
            })
            && self
                .performance
                .valid_for_capture(max_metadata_bytes == usize::MAX)
            && self
                .native_exchange_id
                .as_ref()
                .is_none_or(|id| id.len() <= 128)
            && self
                .client_addr
                .as_ref()
                .is_none_or(|addr| addr.parse::<std::net::SocketAddr>().is_ok())
            && match &self.client_identity {
                Some(transmog_core::ClientIdentity::LocalProcess { name, .. }) => {
                    max_metadata_bytes == usize::MAX
                        || name.as_ref().is_none_or(|name| name.len() <= 4096)
                }
                _ => true,
            }
            && [&self.request_trailers, &self.response_trailers]
                .into_iter()
                .chain(self.request_headers.iter())
                .chain(self.response_headers.iter())
                .all(|fields| {
                    (max_metadata_bytes == usize::MAX || fields.len() <= MAX_EXTENDED_HEADER_FIELDS)
                        && fields.iter().all(|field| match &field.value {
                            Some(value) => transmog_core::HeaderField::from_recorded(
                                field.name.clone(),
                                value.clone(),
                            )
                            .is_ok(),
                            None => transmog_core::HeaderField::from_redacted(
                                field.name.clone(),
                                field.original_value_bytes,
                            )
                            .is_ok(),
                        })
                })
    }
}

pub(crate) fn write_sources<W: std::io::Write + std::io::Seek>(
    writer: &mut zip::ZipWriter<W>,
    capture: &transmog_capture::RecoveredCapture,
    options: zip::write::FileOptions<'_, '_, ()>,
    remaining: usize,
    metadata_bytes: usize,
) -> Result<usize, crate::SazError> {
    let mut written = 0;
    let mut certificate_ids = std::collections::BTreeSet::new();
    for record in &capture.records {
        if let transmog_capture::CaptureRecordKind::Unknown { kind, payload } = &record.kind
            && record.exchange_id == 0
            && kind == "public-certificate"
        {
            let definition: transmog_capture::CertificateDefinition =
                serde_json::from_value(payload.clone())?;
            definition
                .validate_for_capture(metadata_bytes == usize::MAX)
                .map_err(|_| crate::SazError::InvalidArchive)?;
            if !certificate_ids.insert(definition.sha256.clone()) {
                continue;
            }
            if written >= remaining {
                return Err(crate::SazError::EntryLimitExceeded);
            }
            crate::write_member(
                writer,
                &format!("transmog/certificates/{}.json", definition.sha256),
                &serde_json::to_vec(&definition)?,
                options,
            )?;
            written += 1;
        }
    }
    let sources = capture
        .records
        .iter()
        .filter_map(|record| match &record.kind {
            transmog_capture::CaptureRecordKind::Unknown { kind, payload }
                if record.exchange_id == 0 && kind == "trace-source" =>
            {
                Some(payload)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if sources.is_empty() {
        return Ok(written);
    }
    if remaining <= written {
        return Err(crate::SazError::EntryLimitExceeded);
    }
    let bytes = serde_json::to_vec(&sources)?;
    if bytes.len() > metadata_bytes {
        return Err(crate::SazError::MetadataLimitExceeded);
    }
    crate::write_member(writer, "transmog/trace-sources.json", &bytes, options)?;
    Ok(written + 1)
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_session<W: std::io::Write + std::io::Seek>(
    writer: &mut zip::ZipWriter<W>,
    session: &mut crate::Session,
    native_id: u128,
    id: usize,
    options: zip::write::FileOptions<'_, '_, ()>,
    remaining: usize,
    certificate_summaries_written: bool,
    limit: usize,
) -> Result<usize, crate::SazError> {
    if remaining == 0 {
        return Err(crate::SazError::EntryLimitExceeded);
    }
    session.evidence.schema = 1;
    session.evidence.native_exchange_id = Some(format!("{native_id:032x}"));
    session.evidence.request_headers = session
        .request
        .as_ref()
        .map(|request| request.headers.clone());
    session.evidence.response_headers = session
        .response
        .as_ref()
        .map(|response| response.headers.clone());
    if !session.evidence.valid(limit) {
        return Err(crate::SazError::InvalidArchive);
    }
    let mut compact = false;
    let mut bytes = serialize_evidence(&mut session.evidence, compact)?;
    if bytes.len() > limit {
        let compact_bytes = serialize_evidence(&mut session.evidence, true)?;
        if compact_bytes.len() < bytes.len() {
            bytes = compact_bytes;
            compact = true;
        }
    }
    if bytes.len() > limit
        && certificate_summaries_written
        && let Some(chain) = session.evidence.upstream_certificate_chain_mut()
        && chain.iter().all(|certificate| certificate.der.is_empty())
    {
        for certificate in chain {
            certificate.recorded_fields.clear();
        }
        bytes = serialize_evidence(&mut session.evidence, compact)?;
    }
    // Conventional XML already holds these annotations in full.
    if bytes.len() > limit
        && let Some(annotations) = session
            .evidence
            .provenance
            .as_mut()
            .and_then(|entry| entry.pointer_mut("/source/sazSource/annotations"))
            .and_then(serde_json::Value::as_object_mut)
        && !annotations.is_empty()
        && annotations.iter().all(|(name, value)| {
            crate::import::ANNOTATION_FLAGS.contains(&name.as_str())
                && value.as_str().is_some_and(|value| value.len() <= 4096)
        })
    {
        annotations.clear();
        bytes = serialize_evidence(&mut session.evidence, compact)?;
    }
    // Prefer structured headers and recorded timing over duplicate source
    // heads and optional metrics when the source fits only without them.
    for (path, replacement, note) in [
        (
            "/rawHeaders",
            serde_json::Value::Null,
            "Original SAZ header text exceeded the extended evidence limit. Message headers remain available.",
        ),
        (
            "/sazSource/metrics",
            serde_json::Value::Object(serde_json::Map::new()),
            "Some original SAZ metrics exceeded the extended evidence limit.",
        ),
    ] {
        if bytes.len() <= limit {
            break;
        }
        if let Some(source) = session
            .evidence
            .provenance
            .as_mut()
            .and_then(|entry| entry.get_mut("source"))
            && let Some(optional) = source.pointer_mut(path)
            && *optional != replacement
        {
            *optional = replacement;
            if let Some(notes) = source
                .get_mut("diagnostics")
                .and_then(serde_json::Value::as_array_mut)
                .filter(|notes| notes.len() < 64)
            {
                notes.push(note.into());
            }
            bytes = serialize_evidence(&mut session.evidence, compact)?;
        }
    }
    if bytes.len() > limit {
        return Err(crate::SazError::MetadataLimitExceeded);
    }
    crate::write_member(
        writer,
        &format!("transmog/session-{id}.json"),
        &bytes,
        options,
    )?;
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conventional_certificate_recovery_matches_the_digest_across_hex_casing() {
        use transmog_core::{PublicCertificate, TlsEvidence, performance::TransportObservation};

        let mut evidence = SessionEvidence::default();
        evidence.performance.transports.push(TransportObservation {
            leg: "upstream".into(),
            tls: Some(TlsEvidence {
                server_chain: vec![PublicCertificate {
                    sha256: "A1".repeat(32),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut summary = PublicCertificate {
            sha256: "b1".repeat(32),
            recorded_fields: [("fixture".into(), "synthetic".into())].into(),
            ..Default::default()
        };
        assert_eq!(
            evidence.recover_conventional_certificate_properties(std::slice::from_ref(&summary)),
            0
        );
        summary.sha256 = "a1".repeat(32);
        assert_eq!(
            evidence.recover_conventional_certificate_properties(std::slice::from_ref(&summary)),
            16
        );
        let chain = evidence.upstream_certificate_chain_mut().unwrap();
        assert_eq!(chain[0].recorded_fields, summary.recorded_fields);
    }

    #[test]
    fn both_header_encodings_preserve_redactions_and_field_order() {
        let mut evidence = SessionEvidence {
            schema: 1,
            request_headers: Some(vec![
                CapturedHeader {
                    name: b"x-fixture".to_vec(),
                    value: Some(vec![0xe9]),
                    original_value_bytes: None,
                },
                CapturedHeader {
                    name: b"x-fixture".to_vec(),
                    value: None,
                    original_value_bytes: Some(7),
                },
            ]),
            ..SessionEvidence::default()
        };
        for compact in [false, true] {
            let json = serialize_evidence(&mut evidence, compact).unwrap();
            let reopened: SessionEvidence = serde_json::from_slice(&json).unwrap();
            assert!(reopened.valid(crate::SazImportLimits::default().max_metadata_bytes));
            assert_eq!(reopened.request_headers, evidence.request_headers);
        }
    }
}
