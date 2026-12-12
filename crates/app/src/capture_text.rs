//! Desktop disclosures page the original value independently of its preview.

use crate::{AppError, Application, ErrorCategory, traces::TEXT_PAGE_BYTES};
use crate::{TraceInspection, TraceMetadataView};
use std::{
    io::{self, Write},
    sync::Arc,
};

/// A contiguous text range. Advance by the UTF-8 length unless the page supplies a source offset.
#[derive(Debug, serde::Serialize)]
pub struct CaptureTextPage {
    /// Text for this page.
    pub text: String,
    /// Additional bytes follow this page.
    pub truncated: bool,
    /// Byte offset in the original body when its encoding can differ from UTF-8.
    #[serde(rename = "nextOffset", skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

fn invalid_page() -> AppError {
    AppError::new(
        ErrorCategory::InvalidInput,
        "This capture text page is unavailable",
        false,
    )
}

// The file inspector has no Traffic source. Keep just its last oversized result,
// scoped to this window, so paging never reopens a path or needs a password.
#[derive(Default)]
pub(super) struct InspectionCache {
    revision: u64,
    details: Option<Arc<InspectionDetails>>,
}

#[derive(serde::Serialize)]
struct InspectionDetails {
    context: serde_json::Value,
    sources: Vec<TraceMetadataView>,
    notes: Vec<String>,
}

impl Application {
    /// Prepare a read-only inspection for the desktop, preserving oversized
    /// details for later access even if the source changes.
    ///
    /// # Errors
    /// The inspection must be serializable.
    pub fn desktop_inspection_preview(
        &self,
        mut inspection: TraceInspection,
    ) -> Result<TraceInspection, AppError> {
        let details = InspectionDetails {
            context: inspection.context,
            sources: inspection.sources,
            notes: inspection.notes,
        };
        let page = metadata_page(&details, 0)?;
        let mut cache = self
            .inspection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.revision = cache.revision.wrapping_add(1);
        if page.truncated {
            inspection.inspection_id = Some(cache.revision.to_string());
            let mut preview = page.text;
            preview.truncate(preview.floor_char_boundary(32 * 1024));
            preview.push('…');
            inspection.preview = Some(preview);
            inspection.context = serde_json::Value::Null;
            inspection.sources = Vec::new();
            inspection.notes = vec!["Capture information is shortened in the preview.".into()];
            cache.details = Some(Arc::new(details));
        } else {
            cache.details = None;
            inspection.inspection_id = None;
            inspection.preview = None;
            inspection.context = details.context;
            inspection.sources = details.sources;
            inspection.notes = details.notes;
        }
        Ok(inspection)
    }

    /// Read a page from the inspector's original snapshot.
    ///
    /// # Errors
    /// The snapshot must still be current and the offset must be a UTF-8 boundary.
    pub fn inspection_metadata_page(
        &self,
        id: &str,
        offset: usize,
    ) -> Result<CaptureTextPage, AppError> {
        let details = {
            let cache = self
                .inspection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.revision.to_string() != id {
                return Err(invalid_page());
            }
            cache.details.clone().ok_or_else(invalid_page)?
        };
        metadata_page(&*details, offset)
    }

    /// Reads original capture information without sending the full JSON tree to the webview.
    ///
    /// # Errors
    /// The source must still exist and the offset must be a valid UTF-8 boundary.
    pub fn capture_metadata_page(
        &self,
        id: &str,
        offset: usize,
    ) -> Result<CaptureTextPage, AppError> {
        let context = self.trace_metadata(id)?.context;
        metadata_page(&context, offset)
    }

    /// Reads a page of the original address for one retained request boundary.
    ///
    /// # Errors
    /// The request and boundary must exist and the byte offset must be valid.
    pub fn capture_url_page(
        &self,
        id: &str,
        boundary: &str,
        offset: usize,
    ) -> Result<CaptureTextPage, AppError> {
        let url = self.copy_message_url(id, boundary)?;
        text_page(&url, offset)
    }

    /// Read beyond the text preview without widening the body decoder's
    /// safety limits. Unencoded bodies are read one source range at a time.
    ///
    /// # Errors
    /// The boundary must still be available and its contents valid Unicode.
    pub async fn capture_body_page(
        &self,
        id: String,
        boundary: String,
        decoded: bool,
        offset: usize,
    ) -> Result<CaptureTextPage, AppError> {
        use crate::inspector;
        if decoded {
            let body = self
                .inspect_body(inspector::BodyInspectionRequest {
                    session_id: id,
                    boundary,
                    representation: inspector::BodyRepresentation::OriginalText,
                    decode_content: true,
                    offset: 0,
                    max_bytes: Some(crate::body_store::MAX_BODY_READ_BYTES),
                })
                .await?;
            if !body.decoded || body.representation != "original-text" || body.truncated {
                return Err(invalid_page());
            }
            return text_page(&body.display, offset);
        }
        let store = self.inspection_body_store(&id).ok_or_else(invalid_page)?;
        let exchange = transmog_core::intercept::ExchangeId(inspector::parse_session_id(&id)?);
        let stage = inspector::parse_boundary(&boundary)?;
        tokio::task::spawn_blocking(move || {
            let metadata = store
                .metadata(exchange)
                .into_iter()
                .find(|item| item.boundary == boundary)
                .ok_or_else(invalid_page)?;
            let size = store.range_read_limit().min(TEXT_PAGE_BYTES);
            let page = store
                .read_paged_range(exchange, stage, offset as u64, size)
                .map_err(|_| invalid_page())?;
            let mut bytes = page.bytes;
            let length = bytes.len();
            if offset != 0 {
                // Only the beginning of the body determines the encoding. A
                // byte order mark inside the data is an ordinary character.
                let prefix = store
                    .read_paged_range(exchange, stage, 0, 4)
                    .map_err(|_| invalid_page())?;
                let encoding =
                    inspector::detect_unicode_encoding(&prefix.bytes, metadata.charset.as_deref())
                        .ok_or_else(invalid_page)?;
                let mark: &[u8] = match encoding.trim_end_matches("-bom") {
                    "utf-16le" => &[255, 254],
                    "utf-16be" => &[254, 255],
                    "utf-32le" => &[255, 254, 0, 0],
                    "utf-32be" => &[0, 0, 254, 255],
                    "utf-8" => &[239, 187, 191],
                    _ => &[],
                };
                bytes.splice(..0, mark.iter().copied());
            }
            let end = offset.checked_add(length).ok_or_else(invalid_page)?;
            let truncated = (end as u64) < page.retained_bytes;
            let tail = if truncated {
                3.min(length.saturating_sub(1))
            } else {
                0
            };
            // A page can end part way through a Unicode scalar. Leave those
            // source bytes for the next read and advance in source units.
            for trim in 0..=tail {
                if let Some(text) = inspector::decode_unicode(
                    &bytes[..bytes.len() - trim],
                    metadata.charset.as_deref(),
                ) {
                    return Ok(CaptureTextPage {
                        text,
                        truncated,
                        next_offset: truncated.then_some(end - trim),
                    });
                }
            }
            Err(AppError::new(
                ErrorCategory::Unavailable,
                "The retained body contains non-text bytes. Open Hex to read the original bytes.",
                false,
            ))
        })
        .await
        .map_err(|_| invalid_page())?
    }

    /// Read the original name and retained value of a shortened field.
    ///
    /// # Errors
    /// The request, boundary and field must still be retained.
    pub fn capture_header_page(
        &self,
        id: &str,
        boundary: &str,
        index: usize,
        offset: usize,
    ) -> Result<CaptureTextPage, AppError> {
        self.capture_field_page(id, offset, |snapshot| {
            crate::inspector::full_header(snapshot, boundary, index)
        })
    }

    /// Reads one page of the original Raw data fields with inspector redactions.
    ///
    /// # Errors
    /// The exchange and requested text page must still exist.
    pub fn capture_raw_page(&self, id: &str, offset: usize) -> Result<CaptureTextPage, AppError> {
        use crate::inspector;
        let data = if let Some(response) = self.composer.response(id) {
            let mut data = inspector::raw_data(&response.snapshot, false);
            response.append_origin(&mut data.composer_source, &mut data.diagnostics);
            data
        } else {
            let snapshot = self
                .service
                .catalog()
                .get(transmog_core::intercept::ExchangeId(
                    inspector::parse_session_id(id)?,
                ))
                .ok_or_else(invalid_page)?;
            let mut data = inspector::raw_data(&snapshot, false);
            if let Some(entry) = self.traces.entry(id) {
                data.diagnostics.extend(entry.diagnostics);
            }
            data
        };
        metadata_page(&data, offset)
    }

    /// Reads the recorded method at the selected request stage.
    ///
    /// # Errors
    /// The request and stage must still be retained.
    pub fn capture_method_page(
        &self,
        id: &str,
        boundary: &str,
        offset: usize,
    ) -> Result<CaptureTextPage, AppError> {
        let stage = crate::inspector::parse_boundary(boundary)?;
        self.capture_field_page(id, offset, |snapshot| {
            snapshot
                .request_heads
                .iter()
                .find(|head| head.boundary == stage)
                .map(|head| head.head.method.clone())
                .ok_or_else(invalid_page)
        })
    }

    fn capture_field_page(
        &self,
        id: &str,
        offset: usize,
        read: impl FnOnce(&transmog_session::SessionSnapshot) -> Result<String, AppError>,
    ) -> Result<CaptureTextPage, AppError> {
        use crate::inspector;
        let field = if let Some(response) = self.composer.response(id) {
            read(&response.snapshot)?
        } else {
            let snapshot = self
                .service
                .catalog()
                .get(transmog_core::intercept::ExchangeId(
                    inspector::parse_session_id(id)?,
                ))
                .ok_or_else(invalid_page)?;
            read(&snapshot)?
        };
        text_page(&field, offset)
    }
}

fn text_page(text: &str, offset: usize) -> Result<CaptureTextPage, AppError> {
    let tail = text.get(offset..).ok_or_else(invalid_page)?;
    let end = tail.floor_char_boundary(TEXT_PAGE_BYTES);
    Ok(CaptureTextPage {
        next_offset: None,
        text: tail[..end].to_owned(),
        truncated: end < tail.len(),
    })
}

// Discard earlier bytes as serde emits them, and stop as soon as another
// page is known to exist. Pretty printing can be much larger than the source.
struct PageWriter {
    skip: usize,
    bytes: Vec<u8>,
}

impl Write for PageWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let skip = self.skip.min(buf.len());
        self.skip -= skip;
        let take = (TEXT_PAGE_BYTES + 1 - self.bytes.len()).min(buf.len() - skip);
        self.bytes.extend_from_slice(&buf[skip..skip + take]);
        if self.bytes.len() > TEXT_PAGE_BYTES {
            return Err(io::Error::other("Page complete"));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn metadata_page(
    context: &impl serde::Serialize,
    offset: usize,
) -> Result<CaptureTextPage, AppError> {
    let mut writer = PageWriter {
        skip: offset,
        bytes: Vec::new(),
    };
    let result = serde_json::to_writer_pretty(&mut writer, context);
    let truncated = writer.bytes.len() > TEXT_PAGE_BYTES;
    if !truncated && (result.is_err() || writer.skip > 0) {
        return Err(invalid_page());
    }
    writer.bytes.truncate(TEXT_PAGE_BYTES);
    if truncated
        && let Err(error) = std::str::from_utf8(&writer.bytes)
        && error.error_len().is_none()
    {
        writer.bytes.truncate(error.valid_up_to());
    }
    Ok(CaptureTextPage {
        next_offset: None,
        text: String::from_utf8(writer.bytes).map_err(|_| invalid_page())?,
        truncated,
    })
}

#[test]
fn metadata_pages_preserve_utf8_and_json_escaping() {
    let context = serde_json::json!(["😊".repeat(TEXT_PAGE_BYTES / 2), "quotes \" and \n"]);
    let mut text = String::new();
    loop {
        let page = metadata_page(&context, text.len()).unwrap();
        assert!(!page.text.is_empty() && page.text.len() <= TEXT_PAGE_BYTES);
        text.push_str(&page.text);
        if !page.truncated {
            break;
        }
    }
    assert_eq!(text, serde_json::to_string_pretty(&context).unwrap());
    assert!(metadata_page(&context, text.len() + 1).is_err());
}
