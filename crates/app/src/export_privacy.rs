//! Export-only privacy projection; retained sessions and source files stay intact.
use serde::Deserialize;
use transmog_capture::{BREAKPOINT_LOCAL_RESPONSE_KIND, CaptureError, CaptureRecordKind};

pub(crate) fn redact(kind: &mut CaptureRecordKind) -> Result<(), CaptureError> {
    match kind {
        CaptureRecordKind::RequestHead { headers, .. }
        | CaptureRecordKind::ResponseHead { headers, .. }
        | CaptureRecordKind::Trailers { headers, .. } => {
            for field in headers {
                if sensitive(&field.name)
                    && let Some(value) = field.value.take()
                {
                    field.original_value_bytes = Some(value.len());
                }
            }
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == BREAKPOINT_LOCAL_RESPONSE_KIND => {
            // A converted file already contains serialized header fields, unlike
            // a live session. Refuse a schema we cannot safely project.
            let invalid = || CaptureError::MalformedRecord("invalid breakpoint response headers");
            if payload["version"] != 1 {
                return Err(invalid());
            }
            let headers = payload
                .get_mut("headers")
                .and_then(serde_json::Value::as_array_mut)
                .ok_or_else(invalid)?;
            for field in headers {
                let name = Vec::<u8>::deserialize(&field["name"]).map_err(|_| invalid())?;
                if sensitive(&name) && !field["value"].is_null() {
                    let size = field["value"].as_array().ok_or_else(invalid)?.len();
                    field["value"] = serde_json::Value::Null;
                    field["original_value_bytes"] = size.into();
                }
            }
        }
        CaptureRecordKind::Unknown { kind, payload } if kind == "entry-provenance" => {
            const NOTE: &str = "Raw header text omitted by export redaction.";
            // Raw SAZ header text bypasses the structured headers. Omit it rather
            // than guessing at malformed/continued fields and leaking a value.
            if let Some(source) = payload
                .get_mut("source")
                .and_then(serde_json::Value::as_object_mut)
            {
                source.insert("rawHeaders".into(), serde_json::Value::Null);
                if let Some(notes) = source
                    .get_mut("diagnostics")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    notes.retain(|note| {
                        !note.as_str().is_some_and(|note| {
                            note.starts_with("Saved ") && note.contains(" trailer: ")
                        })
                    });
                    if notes.len() < 64 && !notes.iter().any(|note| note == NOTE) {
                        notes.push(NOTE.into());
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}
pub(crate) fn sensitive(name: &[u8]) -> bool {
    transmog_core::SENSITIVE_HEADER_NAMES
        .iter()
        .any(|sensitive| name.eq_ignore_ascii_case(sensitive.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use transmog_capture::CapturedHeader;
    #[test]
    fn headers_trailers_and_raw_evidence_are_redacted_without_losing_size() {
        let mut kind = CaptureRecordKind::Trailers {
            boundary: transmog_core::observe::ExchangeBoundary::ClientResponse,
            headers: vec![CapturedHeader {
                name: b"Set-Cookie".to_vec(),
                value: Some(b"secret".to_vec()),
                original_value_bytes: None,
            }],
        };
        redact(&mut kind).unwrap();
        let CaptureRecordKind::Trailers { headers, .. } = kind else {
            panic!()
        };
        assert_eq!(headers[0].value, None);
        assert_eq!(headers[0].original_value_bytes, Some(6));
        let mut raw = CaptureRecordKind::Unknown {
            kind: "entry-provenance".into(),
            payload: serde_json::json!({"source":{"rawHeaders":"Cookie: secret", "diagnostics":[]}}),
        };
        redact(&mut raw).unwrap();
        redact(&mut raw).unwrap();
        let CaptureRecordKind::Unknown { payload, .. } = raw else {
            panic!()
        };
        assert!(!payload.to_string().contains("secret"));
        assert_eq!(
            payload["source"]["diagnostics"].as_array().unwrap().len(),
            1
        );
    }
}
