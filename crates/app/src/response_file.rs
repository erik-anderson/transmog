use std::{
    io::{Read, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use bytes::Bytes;
use serde::Serialize;
use transmog_content::{ContentCodingStack, ContentDecoder, ContentLimits};
use transmog_core::{HeaderBlock, HeaderField, intercept::ExchangeId, observe::ExchangeBoundary};
use transmog_session::ApplicationSessionService;

use crate::{
    AppError, BodyAvailability, BodyStore, ErrorCategory, StoredBodyMetadata,
    inspector::parse_session_id, response_filename::suggested_filename,
};

/// A complete response body protected from cache eviction while Save as is open.
pub struct ResponseFile {
    name: String,
    metadata: StoredBodyMetadata,
    reader: Box<dyn Read + Send>,
}

/// Confirmation of an explicitly selected response-file destination.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseFileResult {
    /// The selected filename, without its directory.
    pub file_name: String,
    /// Original decoded body bytes written.
    pub bytes: u64,
}

impl ResponseFile {
    /// Advisory filename from Content-Disposition, the URL, or the media type.
    pub fn suggested_name(&self) -> &str {
        &self.name
    }

    /// Saves the original content-decoded bytes at an explicitly chosen path.
    ///
    /// Uses a temporary file beside the destination, then atomically replaces
    /// it only after complete decoding and successful writes. The caller owns
    /// any overwrite confirmation, such as the native Save as dialog.
    ///
    /// # Errors
    /// Returns read, coding or filesystem failures.
    pub async fn save_to(self, destination: PathBuf) -> Result<ResponseFileResult, AppError> {
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || runtime.block_on(self.write_to(&destination, u64::MAX)))
            .await
            .map_err(|_| unavailable("Response save worker failed"))?
    }

    pub(crate) async fn write_to(
        self,
        destination: &Path,
        limit: u64,
    ) -> Result<ResponseFileResult, AppError> {
        self.write_to_cancellable(
            destination,
            limit,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .await
    }

    pub(crate) fn preview(bytes: Vec<u8>, content_codings: Vec<String>) -> Self {
        Self {
            name: String::new(),
            metadata: StoredBodyMetadata {
                exchange_id: String::new(),
                boundary: "client-response",
                length_known: true,
                observed_bytes: bytes.len() as u64,
                retained_bytes: bytes.len() as u64,
                wire_body_bytes: Some(bytes.len() as u64),
                availability: BodyAvailability::Complete,
                media_type: None,
                charset: None,
                content_codings,
                sha256: None,
                reason: None,
            },
            reader: Box::new(std::io::Cursor::new(bytes)),
        }
    }

    pub(crate) async fn preview_bytes(
        self,
        canceled: &std::sync::atomic::AtomicBool,
    ) -> Result<std::sync::Arc<[u8]>, AppError> {
        let mut bytes = Vec::new();
        self.decode(&mut bytes, u64::MAX, canceled).await?;
        Ok(bytes.into())
    }

    async fn decode(
        mut self,
        output: &mut (impl Write + Send),
        limit: u64,
        canceled: &std::sync::atomic::AtomicBool,
    ) -> Result<u64, AppError> {
        let expected = self
            .metadata
            .length_known
            .then_some(self.metadata.retained_bytes);
        // Saving an empty response still creates an empty file. Inspection
        // must validate the declared coding even when no bytes were retained.
        decode_into(
            self.reader.as_mut(),
            output,
            if expected == Some(0) {
                &[]
            } else {
                &self.metadata.content_codings
            },
            expected,
            limit,
            canceled,
        )
        .await
    }

    async fn write_to_cancellable(
        self,
        destination: &Path,
        limit: u64,
        canceled: &std::sync::atomic::AtomicBool,
    ) -> Result<ResponseFileResult, AppError> {
        if !destination.is_absolute() || destination.file_name().is_none() {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "Select an absolute response-file destination",
                false,
            ));
        }
        let parent = destination
            .parent()
            .ok_or_else(|| unavailable("Response destination is unavailable"))?;
        let mut output = tempfile::NamedTempFile::new_in(parent)
            .map_err(|_| unavailable("Response file could not be created"))?;
        let decoded_bytes = self.decode(&mut output, limit, canceled).await?;
        crate::staged_file::StagedFile::finish(output)
            .map_err(|_| unavailable("Response file could not be flushed"))?
            .replace(destination)
            .map_err(|_| {
                unavailable("Response file could not be saved at the selected destination")
            })?;
        Ok(ResponseFileResult {
            file_name: destination
                .file_name()
                .expect("validated filename")
                .to_string_lossy()
                .into_owned(),
            bytes: decoded_bytes,
        })
    }
}

pub(crate) fn prepare(
    service: &ApplicationSessionService,
    store: Option<&BodyStore>,
    session_id: &str,
    boundary: &str,
) -> Result<ResponseFile, AppError> {
    let snapshot = service
        .catalog()
        .get(ExchangeId(parse_session_id(session_id)?));
    prepare_with_path(
        store,
        session_id,
        boundary,
        snapshot.as_ref().map_or("", |snapshot| {
            snapshot.metadata.original_target.as_target().path.as_str()
        }),
    )
}

pub(crate) fn prepare_with_path(
    store: Option<&BodyStore>,
    session_id: &str,
    boundary: &str,
    request_path: &str,
) -> Result<ResponseFile, AppError> {
    let exchange_id = ExchangeId(parse_session_id(session_id)?);
    let boundary_id = match boundary {
        "client-response" => ExchangeBoundary::ClientResponse,
        "upstream-response" => ExchangeBoundary::UpstreamResponse,
        _ => {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "Select a response body to save",
                false,
            ));
        }
    };
    let store = store.ok_or_else(|| unavailable("Response body retention is not configured"))?;
    store
        .flush()
        .map_err(|_| unavailable("Response body metadata is unavailable"))?;
    let metadata = store
        .metadata(exchange_id)
        .into_iter()
        .find(|body| body.boundary == boundary)
        .ok_or_else(|| unavailable("No response body was retained at this message stage"))?;
    if metadata.availability != BodyAvailability::Complete {
        return Err(unavailable(format!(
            "Only complete response bodies can be saved: {}",
            metadata
                .reason
                .as_deref()
                .unwrap_or("body is still being captured or is unavailable")
        )));
    }
    // A retained body can be backed by an imported archive of any size.
    // Consumers with a quota check their input and decoded output at write time.
    let reader: Box<dyn Read + Send> = if metadata.retained_bytes == 0 {
        Box::new(std::io::Cursor::new(Vec::<u8>::new()))
    } else {
        Box::new(
            store
                .open_complete(exchange_id, boundary_id)
                .map_err(|_| unavailable("Complete response bytes are unavailable"))?,
        )
    };
    let head = store.response_head(exchange_id, boundary_id);
    let dispositions = head.as_ref().map_or_default(|head| {
        head.headers
            .values("content-disposition")
            .collect::<Vec<_>>()
    });
    let disposition = if dispositions.len() == 1 {
        std::str::from_utf8(dispositions[0]).ok()
    } else {
        None
    };
    let name = suggested_filename(disposition, request_path, metadata.media_type.as_deref());
    Ok(ResponseFile {
        name,
        metadata,
        reader,
    })
}

const DECODE_CHUNK: usize = 16 * 1024;

/// Process the complete stream, retaining the decoder's work, ratio, window
/// and layer protections independently of the destination's byte budget.
pub(crate) async fn decode_into(
    reader: &mut (dyn Read + Send),
    output: &mut (impl Write + Send),
    codings: &[String],
    expected: Option<u64>,
    limit: u64,
    canceled: &std::sync::atomic::AtomicBool,
) -> Result<u64, AppError> {
    decode(
        reader,
        Destination::Writer(output),
        codings,
        expected,
        limit,
        canceled,
    )
    .await
}

// The streaming destination applies backpressure while the other side of a
// comparison catches up. Both paths share all codec and length validation.
pub(crate) enum Destination<'a> {
    Writer(&'a mut (dyn Write + Send)),
    Stream(tokio::io::DuplexStream),
}

pub(crate) async fn decode(
    reader: &mut (dyn Read + Send),
    mut output: Destination<'_>,
    codings: &[String],
    expected: Option<u64>,
    limit: u64,
    canceled: &std::sync::atomic::AtomicBool,
) -> Result<u64, AppError> {
    let mut decoders = response_decoders(codings, limit)?;
    let (mut encoded_bytes, mut decoded_bytes) = (0_u64, 0_u64);
    let mut buffer = vec![0_u8; DECODE_CHUNK];
    loop {
        if canceled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(unavailable("Body decoding canceled"));
        }
        // For an unknown length, one extra byte is enough to detect overflow.
        let remaining = limit.saturating_sub(encoded_bytes).saturating_add(1);
        let read_len = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let count = reader
            .read(&mut buffer[..read_len])
            .map_err(|_| unavailable("Retained response bytes could not be read"))?;
        if count == 0 {
            break;
        }
        encoded_bytes = encoded_bytes.saturating_add(count as u64);
        if encoded_bytes > limit {
            return Err(AppError::new(
                ErrorCategory::Limit,
                "Encoded body exceeds the byte limit",
                false,
            ));
        }
        if expected.is_some_and(|length| encoded_bytes > length) {
            return Err(unavailable("Retained response length changed"));
        }
        decode_frames(
            &mut decoders,
            Some(Bytes::copy_from_slice(&buffer[..count])),
            &mut output,
            &mut decoded_bytes,
            limit,
            canceled,
        )
        .await?;
    }
    if expected.is_some_and(|length| encoded_bytes != length) {
        return Err(unavailable("Retained response is incomplete"));
    }
    for index in 0..decoders.len() {
        decode_frames(
            &mut decoders[index..],
            None,
            &mut output,
            &mut decoded_bytes,
            limit,
            canceled,
        )
        .await?;
    }
    Ok(decoded_bytes)
}

fn response_decoders(codings: &[String], limit: u64) -> Result<Vec<ContentDecoder>, AppError> {
    if codings.is_empty() {
        return Ok(Vec::new());
    }
    let bound = NonZeroUsize::new(usize::try_from(limit).unwrap_or(usize::MAX))
        .expect("nonzero file limit");
    let defaults = ContentLimits::default();
    let limits = ContentLimits::new(
        bound,
        bound,
        bound,
        defaults.max_decoder_window_bytes(),
        defaults.max_expansion_ratio(),
        defaults.expansion_slack_bytes(),
        defaults.max_coding_layers(),
    );
    let field = HeaderField::try_new("content-encoding", codings.join(", "))
        .map_err(|_| unavailable("Stored content-coding metadata is invalid"))?;
    let stack = ContentCodingStack::from_headers(
        &HeaderBlock::from_fields(vec![field]),
        limits.max_coding_layers(),
    )
    .map_err(|error| unavailable(error.to_string()))?;
    stack
        .decode_order()
        .map(|coding| {
            ContentDecoder::with_options(
                coding,
                limits,
                crate::inspector::INSPECTION_DECODER_OPTIONS,
            )
            .map_err(|error| decode_error(&error))
        })
        .collect()
}

// Drain depth first. A highly compressible layer can emit much more than
// one input chunk. Feeding that whole expansion into the next layer would
// multiply the intermediate allocation for every stacked content coding.
async fn decode_frames(
    decoders: &mut [ContentDecoder],
    input: Option<Bytes>,
    output: &mut Destination<'_>,
    count: &mut u64,
    limit: u64,
    canceled: &std::sync::atomic::AtomicBool,
) -> Result<(), AppError> {
    if canceled.load(std::sync::atomic::Ordering::Acquire) {
        return Err(unavailable("Body decoding canceled"));
    }
    if let Some((decoder, rest)) = decoders.split_first_mut() {
        let mut chunks = decoder
            .chunks(input)
            .map_err(|error| decode_error(&error))?;
        while let Some(mut bytes) = chunks
            .next_chunk()
            .await
            .map_err(|error| decode_error(&error))?
        {
            while !bytes.is_empty() {
                let piece = bytes.split_to(bytes.len().min(DECODE_CHUNK));
                Box::pin(decode_frames(
                    rest,
                    Some(piece),
                    output,
                    count,
                    limit,
                    canceled,
                ))
                .await?;
            }
        }
    } else if let Some(bytes) = input {
        *count = count.saturating_add(bytes.len() as u64);
        if *count > limit {
            return Err(AppError::new(
                ErrorCategory::Limit,
                "Decoded response exceeds the file size limit",
                false,
            ));
        }
        match output {
            Destination::Writer(writer) => writer.write_all(&bytes),
            Destination::Stream(stream) => {
                tokio::io::AsyncWriteExt::write_all(stream, &bytes).await
            }
        }
        .map_err(|_| unavailable("Decoded response could not be written"))?;
    }
    Ok(())
}

fn decode_error(error: &transmog_content::ContentCodecError) -> AppError {
    use transmog_content::{ContentCodecError, ContentLimitError};
    // Only absolute byte limits correspond to the caller's size setting.
    let category = match error {
        ContentCodecError::Limit(
            ContentLimitError::EncodedBytes { .. }
            | ContentLimitError::DecodedBytes { .. }
            | ContentLimitError::OutputBytes { .. },
        ) => ErrorCategory::Limit,
        _ => ErrorCategory::Unavailable,
    };
    AppError::new(
        category,
        format!("Response content decoding failed: {error}"),
        false,
    )
}
fn unavailable(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCategory::Unavailable, message, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppConfig, Application, BodyStoreConfig};
    use transmog_core::{
        ClientIdentity, ConnectionId, HttpLegVersion, RequestHead, ResponseHead, SessionId,
        SessionMetadata, StreamId, Target,
        intercept::{CompletedExchange, ExchangeMetadata},
        observe::{ObservedBodyChunk, Observer, ObserverEvent, ObserverEventKind},
    };

    fn metadata(length: usize, codings: Vec<String>) -> StoredBodyMetadata {
        StoredBodyMetadata {
            length_known: true,
            exchange_id: format!("{:032x}", 1),
            boundary: "client-response",
            observed_bytes: length as u64,
            wire_body_bytes: Some(length as u64),
            retained_bytes: length as u64,
            availability: BodyAvailability::Complete,
            media_type: Some("image/webp".to_owned()),
            charset: None,
            content_codings: codings,
            sha256: None,
            reason: None,
        }
    }

    #[tokio::test]
    async fn unknown_length_stops_after_one_overflow_byte() {
        let mut reader = std::io::Cursor::new([0; 2048]);
        let error = decode_into(
            &mut reader,
            &mut std::io::sink(),
            &[],
            None,
            100,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .await
        .unwrap_err();
        assert_eq!(error.category, ErrorCategory::Limit);
        assert_eq!(reader.position(), 101);
    }

    #[tokio::test]
    async fn empty_evidence_does_not_bypass_content_coding_validation() {
        let codings = vec!["compress".to_string()];
        let canceled = std::sync::atomic::AtomicBool::new(false);
        assert!(
            decode_into(
                &mut std::io::empty(),
                &mut std::io::sink(),
                &codings,
                Some(0),
                u64::MAX,
                &canceled
            )
            .await
            .is_err()
        );
        let root = tempfile::tempdir().unwrap();
        let response = ResponseFile {
            name: "empty.bin".to_owned(),
            metadata: metadata(0, codings),
            reader: Box::new(std::io::empty()),
        };
        let path = root.path().join("empty.bin");
        response.save_to(path.clone()).await.unwrap();
        assert_eq!(std::fs::metadata(path).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn saves_exact_original_bytes_across_codings_and_chunks() {
        let root = tempfile::tempdir().unwrap();
        let mut entropy = 0x1234_5678_u32;
        let payload: Vec<u8> = (0..128 * 1024)
            .map(|_| {
                entropy ^= entropy << 13;
                entropy ^= entropy >> 17;
                entropy ^= entropy << 5;
                u8::try_from(entropy & 255).unwrap()
            })
            .collect();
        for codings in [
            vec![],
            vec!["gzip"],
            vec!["deflate"],
            vec!["br"],
            vec!["zstd"],
            vec!["gzip", "br"],
        ] {
            let codings: Vec<String> = codings.into_iter().map(str::to_owned).collect();
            let encoded = crate::inspector::encode_content(&codings, payload.clone())
                .await
                .unwrap();
            let response = ResponseFile {
                name: "original.webp".to_owned(),
                metadata: metadata(encoded.len(), codings),
                reader: Box::new(std::io::Cursor::new(encoded)),
            };
            let result = response
                .save_to(root.path().join("original.webp"))
                .await
                .unwrap();
            assert_eq!(result.file_name, "original.webp");
            assert_eq!(result.bytes, payload.len() as u64);
            assert_eq!(
                std::fs::read(root.path().join("original.webp")).unwrap(),
                payload
            );
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn one_compressed_frame_drains_in_bounded_chunks_before_validation() {
        let mut payload: Vec<_> = (0..500_000_u32).flat_map(u32::to_le_bytes).collect();
        payload.extend(std::iter::repeat_n(b'a', 4 * 1024 * 1024));
        let codings = vec!["gzip".to_owned()];
        let encoded = crate::inspector::encode_content(&codings, payload.clone())
            .await
            .unwrap();
        let mut decoder = response_decoders(&codings, u64::MAX).unwrap().remove(0);
        let mut remaining = payload.as_slice();
        for input in [Some(Bytes::from(encoded)), None] {
            let mut chunks = decoder.chunks(input).unwrap();
            while let Some(bytes) = chunks.next_chunk().await.unwrap() {
                assert!(bytes.len() <= 64 * 1024);
                assert!(remaining.starts_with(&bytes));
                remaining = &remaining[bytes.len()..];
            }
        }
        assert_eq!(remaining, &[] as &[u8]);
        assert!(decoder.chunks(None).is_err());
    }

    #[tokio::test]
    async fn saves_raw_deflate_response_bytes() {
        let root = tempfile::tempdir().unwrap();
        let encoded = vec![0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
        let response = ResponseFile {
            name: "response.txt".into(),
            metadata: metadata(encoded.len(), vec!["deflate".into()]),
            reader: Box::new(std::io::Cursor::new(encoded)),
        };
        let destination = root.path().join("response.txt");
        response.save_to(destination.clone()).await.unwrap();
        assert_eq!(std::fs::read(destination).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn a_failed_decode_or_read_keeps_the_existing_destination() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("response.txt");
        std::fs::write(&destination, b"existing file").unwrap();
        for metadata in [metadata(7, vec!["gzip".to_owned()]), metadata(8, vec![])] {
            let response = ResponseFile {
                name: "response.txt".to_owned(),
                metadata,
                reader: Box::new(std::io::Cursor::new(b"invalid".to_vec())),
            };
            assert!(response.save_to(destination.clone()).await.is_err());
            assert_eq!(std::fs::read(&destination).unwrap(), b"existing file");
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }

    async fn captured_response(application: &Application, sequence_gap: bool) {
        let target = Target {
            scheme: "https".to_owned(),
            authority: "example.test".to_owned(),
            host: "example.test".to_owned(),
            port: 443,
            path: "/download.php".to_owned(),
            query: None,
        };
        let metadata = std::sync::Arc::new(ExchangeMetadata::from_session_at(
            &SessionMetadata {
                session_id: SessionId(1),
                downstream_connection_id: ConnectionId(2),
                stream_id: StreamId(3),
                client_addr: "127.0.0.1:1000".parse().unwrap(),
                client_identity: ClientIdentity::default(),
                proxy_addr: "127.0.0.1:2000".parse().unwrap(),
                ingress_version: HttpLegVersion::Http2,
                egress_version: Some(HttpLegVersion::Http2),
            },
            target.clone(),
            std::time::SystemTime::UNIX_EPOCH,
        ));
        let head = ResponseHead {
            status: 200,
            source_version: HttpLegVersion::Http2,
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("content-type", "image/webp").unwrap(),
                HeaderField::try_new(
                    "content-disposition",
                    "inline;filename*=UTF-8''Jack_of_the_United_States.svg.webp",
                )
                .unwrap(),
            ]),
        };
        let gap = u64::from(sequence_gap);
        for (sequence, kind) in [
            (
                1,
                ObserverEventKind::ExchangeStarted {
                    metadata: metadata.clone(),
                },
            ),
            (
                2,
                ObserverEventKind::ResponseHeadObserved {
                    boundary: ExchangeBoundary::ClientResponse,
                    ended_at_headers: false,
                    head: head.clone(),
                },
            ),
            (
                3 + gap,
                ObserverEventKind::BodyChunk(ObservedBodyChunk {
                    boundary: ExchangeBoundary::ClientResponse,
                    byte_count: 4,
                    sample: Some(Bytes::from_static(b"body")),
                    truncated: false,
                }),
            ),
            (
                4 + gap,
                ObserverEventKind::Completed(CompletedExchange {
                    metadata,
                    request_head: RequestHead {
                        method: "GET".to_owned(),
                        target,
                        source_version: HttpLegVersion::Http2,
                        headers: HeaderBlock::default(),
                    },
                    response_head: head,
                }),
            ),
        ] {
            let event = ObserverEvent {
                exchange_id: ExchangeId(1),
                sequence,
                kind,
            };
            application.service.catalog().apply(event.clone());
            application
                .body_store()
                .unwrap()
                .on_event(event)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn preparation_uses_original_headers_and_protects_bytes_until_save_or_cancel() {
        let root = tempfile::tempdir().unwrap();
        let application = Application::new(AppConfig {
            body_store: Some(BodyStoreConfig::product_default(root.path().join("cache"))),
            ..AppConfig::default()
        })
        .unwrap();
        captured_response(&application, false).await;
        let response = application
            .prepare_response_file(&format!("{:032x}", 1), "client-response")
            .unwrap();
        assert_eq!(
            response.suggested_name(),
            "Jack_of_the_United_States.svg.webp"
        );
        assert_eq!(
            application.body_store().unwrap().purge_terminal().unwrap(),
            0
        );
        response
            .save_to(root.path().join("saved.webp"))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("saved.webp")).unwrap(),
            b"body"
        );
        let cancelled = application
            .prepare_response_file(&format!("{:032x}", 1), "client-response")
            .unwrap();
        drop(cancelled);
        assert_eq!(
            application.body_store().unwrap().purge_terminal().unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn incomplete_bodies_are_rejected_before_a_destination_is_requested() {
        let root = tempfile::tempdir().unwrap();
        let application = Application::new(AppConfig {
            body_store: Some(BodyStoreConfig::product_default(root.path().join("cache"))),
            ..AppConfig::default()
        })
        .unwrap();
        captured_response(&application, true).await;
        match application.prepare_response_file(&format!("{:032x}", 1), "client-response") {
            Err(error) => assert!(error.message.contains("observer delivery sequence gap")),
            Ok(_) => panic!("incomplete body was accepted for saving"),
        }
    }
}
