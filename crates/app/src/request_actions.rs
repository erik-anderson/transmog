//! Full-fidelity request actions. Generators return text and never execute it.

use std::{
    borrow::Cow,
    fmt::Write as _,
    io::{Read, Write},
    path::PathBuf,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use transmog_core::{
    HeaderBlock, HttpLegVersion, RequestHead, Target, intercept::ExchangeId,
    observe::ExchangeBoundary,
};
use transmog_session::{ApplicationSessionService, SessionSnapshot, SessionTerminal};

const TRANSFER_CODING_NOTICE: &str = "Replay sends the saved transfer compression as Content-Encoding. The destination must support that coding.";

use crate::{
    AppError, BodyAvailability, BodyStore, ComposerHeader, ErrorCategory,
    inspector::parse_session_id,
};

// Windows native argv must fit its 32-KiB command line even when called from Bash.
const CURL_COMMAND_BYTES: usize = if cfg!(windows) { 30 * 1024 } else { 120 * 1024 };
const POWERSHELL_COMMAND_BYTES: usize = 32 * 1024 * 1024;
const COMPOSER_BYTES: u64 = 4 * 1024 * 1024;

/// Shell targeted by a clipboard-only request command.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequestCommandFormat {
    /// Plain cURL with POSIX shell quoting.
    Curl,
    /// Invoke-WebRequest or .NET HTTP commands for PowerShell 5.1 and 7.
    Powershell,
}

/// A generated command and explicit fidelity information for its clipboard UI.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestCommand {
    /// Clipboard text. This application never runs it.
    pub text: String,
    /// Reasons a shell/HTTP stack cannot exactly reproduce the capture.
    pub notices: Vec<String>,
    /// Whether a body path must be supplied before executing the command.
    pub body_file_required: bool,
    /// Whether a complete retained body can currently be saved.
    pub body_file_available: bool,
}

/// Complete original request data suitable for loading an editable Composer.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerSource {
    /// Original method without display truncation.
    pub method: String,
    /// Original absolute target without display truncation.
    pub url: String,
    /// Retained ordered headers, with transport framing removed.
    pub headers: Vec<ComposerHeader>,
    /// Complete encoded request bytes rendered as hex for lossless editing.
    pub body: String,
    /// True when a retained body should stream instead of entering the text editor.
    pub body_streamed: bool,
    /// Encoded retained bytes, before any decoding.
    pub body_bytes: Option<u64>,
    /// Whether the complete request body is available.
    pub body_available: bool,
    /// Redaction or missing-body information.
    pub notices: Vec<String>,
}

/// A complete original request protected from cache eviction until save/cancel.
pub struct RequestFile {
    head: RequestHead,
    version: String,
    reader: Box<dyn Read + Send>,
    bytes: u64,
    length_known: bool,
}

impl RequestFile {
    pub(crate) fn byte_length(&self) -> Option<u64> {
        self.length_known.then_some(self.bytes)
    }
    /// Generates text referencing the selected path before consuming the lease.
    ///
    /// # Errors
    /// Returns a non-text header or unsupported platform error.
    pub fn command(
        &self,
        format: RequestCommandFormat,
        path: &str,
    ) -> Result<RequestCommand, AppError> {
        generate_version(
            &self.head,
            &self.version,
            format,
            CommandBody::File(path),
            true,
        )
    }

    /// Hashes complete encoded bytes under a finite preview budget without
    /// retaining them in memory. None means the preview body budget was exceeded.
    pub(crate) fn fingerprint(
        mut self,
        max_bytes: u64,
        canceled: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<(String, u64)>, AppError> {
        use sha2::{Digest, Sha256};
        if self.bytes > max_bytes {
            return Ok(None);
        }
        let mut digest = Sha256::new();
        let mut total = 0_u64;
        let mut buffer = vec![0; 64 * 1024];
        loop {
            if canceled.load(std::sync::atomic::Ordering::Acquire) {
                return Err(unavailable("Captured page preview canceled"));
            }
            let count = self
                .reader
                .read(&mut buffer)
                .map_err(|_| unavailable("Captured request bytes could not be read"))?;
            if count == 0 {
                break;
            }
            total = total.saturating_add(count as u64);
            if total > max_bytes {
                return Ok(None);
            }
            digest.update(&buffer[..count]);
        }
        if self.length_known && total != self.bytes {
            return Err(unavailable("Captured request body is incomplete"));
        }
        Ok(Some((hex::encode(digest.finalize()), total)))
    }

    /// Stages a retained request in an anonymous, automatically removed file for
    /// streamed replay, keeping an eviction lease until copying finishes.
    ///
    /// # Errors
    /// Returns a body read, quota, incomplete-file, or worker failure.
    pub async fn into_replay_file(self) -> Result<(std::fs::File, u64), AppError> {
        self.into_replay_file_cancellable(transmog_core::intercept::ExchangeCancellation::new())
            .await
    }

    pub(crate) async fn into_replay_file_cancellable(
        mut self,
        cancellation: transmog_core::intercept::ExchangeCancellation,
    ) -> Result<(std::fs::File, u64), AppError> {
        tokio::task::spawn_blocking(move || {
            let mut file = tempfile::tempfile()
                .map_err(|_| unavailable("Replay body temporary file could not be created"))?;
            let mut copied = 0_u64;
            let mut buffer = vec![0; 65536];
            let mut reader = self.reader.by_ref().take(self.bytes.saturating_add(1));
            loop {
                crate::composer::check_canceled(&cancellation)?;
                let count = reader
                    .read(&mut buffer)
                    .map_err(|_| unavailable("Captured replay body could not be read"))?;
                if count == 0 {
                    break;
                }
                file.write_all(&buffer[..count])
                    .map_err(|_| unavailable("Captured replay body could not be retained"))?;
                copied += count as u64;
            }
            if copied > self.bytes || self.length_known && copied != self.bytes {
                return Err(unavailable("Captured replay body is incomplete"));
            }
            std::io::Seek::rewind(&mut file)
                .map_err(|_| unavailable("Replay body could not be rewound"))?;
            Ok((file, copied))
        })
        .await
        .map_err(|_| unavailable("Replay body preparation worker failed"))?
    }

    /// Saves exact original bytes, including any content coding, atomically.
    ///
    /// # Errors
    /// Returns an incomplete-read or filesystem error; preserves the destination
    /// until the new file is complete. Overwrite consent belongs to the dialog.
    pub async fn save_to(mut self, destination: PathBuf) -> Result<(), AppError> {
        tokio::task::spawn_blocking(move || {
            if !destination.is_absolute() || destination.file_name().is_none() {
                return Err(invalid("Select an absolute request-body destination"));
            }
            let parent = destination
                .parent()
                .ok_or_else(|| invalid("Select an absolute request-body destination"))?;
            let mut file = tempfile::NamedTempFile::new_in(parent)
                .map_err(|_| unavailable("Request body file could not be created"))?;
            let copied = std::io::copy(
                &mut self.reader.by_ref().take(self.bytes.saturating_add(1)),
                &mut file,
            )
            .map_err(|_| unavailable("Request body bytes could not be saved"))?;
            if self.length_known && copied != self.bytes || copied > self.bytes {
                return Err(unavailable("Retained request body is incomplete"));
            }
            file.flush()
                .and_then(|()| file.as_file().sync_all())
                .map_err(|_| unavailable("Request body file could not be flushed"))?;
            file.persist(destination)
                .map_err(|_| unavailable("Request body file could not be saved"))?;
            Ok(())
        })
        .await
        .map_err(|_| unavailable("Request body save worker failed"))?
    }
}

pub(crate) fn prepare_file(
    service: &ApplicationSessionService,
    store: Option<&BodyStore>,
    id: &str,
) -> Result<RequestFile, AppError> {
    let snapshot = snapshot(service, id)?;
    prepare_snapshot_file(&snapshot, store)
}

pub(crate) fn prepare_snapshot_file(
    snapshot: &SessionSnapshot,
    store: Option<&BodyStore>,
) -> Result<RequestFile, AppError> {
    let head = request_head(snapshot)?;
    validate_http_replay(snapshot, head)?;
    let body = original_body(snapshot, store)?;
    let head = body.replay_head(head)?.into_owned();
    Ok(RequestFile {
        version: request_protocol(snapshot).into(),
        head,
        reader: body.reader,
        bytes: body.bytes,
        length_known: body.length_known,
    })
}

pub(crate) fn command(
    service: &ApplicationSessionService,
    store: Option<&BodyStore>,
    id: &str,
    format: RequestCommandFormat,
) -> Result<RequestCommand, AppError> {
    let snapshot = snapshot(service, id)?;
    let head = request_head(&snapshot)?;
    validate_http_replay(&snapshot, head)?;
    let version = request_protocol(&snapshot);
    let Ok(body) = original_body(&snapshot, store) else {
        let mut command = generate_version(
            head,
            version,
            format,
            CommandBody::File("request-body.bin"),
            false,
        )?;
        command.notices.push("The complete request body is unavailable. Supply your own file before running this command.".into());
        return Ok(command);
    };
    let head = body.replay_head(head)?;
    let head = head.as_ref();
    if body.bytes == 0 && body.length_known {
        return generate_version(head, version, format, CommandBody::Empty, true);
    }
    let command_limit = match format {
        RequestCommandFormat::Curl => CURL_COMMAND_BYTES,
        RequestCommandFormat::Powershell => POWERSHELL_COMMAND_BYTES,
    };
    let read_limit = command_limit as u64;
    if body.bytes <= read_limit || !body.length_known {
        let mut bytes = Vec::new();
        body.reader
            .take(read_limit + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| unavailable("Request body could not be read"))?;
        if body.length_known && bytes.len() as u64 != body.bytes {
            return Err(unavailable("Retained request body is incomplete"));
        }
        if bytes.len() as u64 > read_limit {
            let mut command = generate_version(
                head,
                version,
                format,
                CommandBody::File("request-body.bin"),
                true,
            )?;
            command.notices.push("This body is too large for an inline command. Save its complete bytes and supply the file path.".into());
            return Ok(command);
        }
        if matches!(format, RequestCommandFormat::Powershell) {
            let generated =
                generate_version(head, version, format, CommandBody::Bytes(&bytes), true)?;
            if generated.text.len() <= command_limit {
                return Ok(generated);
            }
        }
        if let Ok(text) = std::str::from_utf8(&bytes)
            && !text.contains('\0')
            && (!cfg!(windows)
                || text.is_ascii()
                || matches!(format, RequestCommandFormat::Powershell))
        {
            let generated = generate_version(head, version, format, CommandBody::Text(text), true)?;
            if generated.text.len() <= command_limit {
                return Ok(generated);
            }
        }
    }
    let mut command = generate_version(
        head,
        version,
        format,
        CommandBody::File("request-body.bin"),
        true,
    )?;
    command.notices.push("This body cannot be safely passed inline in the target shell (binary bytes, Windows text encoding or command-length limits). Save its complete bytes, then replace request-body.bin with its path. Save as… also copies an updated command.".into());
    Ok(command)
}

pub(crate) fn validate_replay_target(head: &RequestHead) -> Result<(), AppError> {
    if head.target.path == "*" {
        return Err(unavailable(
            "Use Copy as cURL to send this request with its asterisk target.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_http_replay(
    snapshot: &SessionSnapshot,
    head: &RequestHead,
) -> Result<(), AppError> {
    if head.method == "CONNECT"
        && head.source_version != HttpLegVersion::Http1
        && (snapshot.metadata.websocket_requested
            || snapshot.stream.as_ref().is_some_and(|stream| {
                stream.protocol == transmog_core::stream::StreamProtocol::WebSocket
            }))
    {
        return Err(unavailable(
            "WebSocket extended CONNECT requires a WebSocket client.",
        ));
    }
    Ok(())
}

pub(crate) fn composer_source(
    service: &ApplicationSessionService,
    store: Option<&BodyStore>,
    id: &str,
) -> Result<ComposerSource, AppError> {
    let snapshot = snapshot(service, id)?;
    let head = request_head(&snapshot)?;
    validate_http_replay(&snapshot, head)?;
    validate_replay_target(head)?;
    let body = original_body(&snapshot, store);
    let head = match &body {
        Ok(body) => body.replay_head(head)?,
        Err(_) => Cow::Borrowed(head),
    };
    let mut notices = Vec::new();
    let mut headers = Vec::new();
    for field in head.headers.iter() {
        if field.is_redacted() {
            notices.push(format!(
                "{} was redacted; supply its value if needed.",
                text(field.name())?
            ));
            continue;
        }
        if framing(field) {
            continue;
        }
        headers.push(ComposerHeader {
            name: text(field.name())?.into(),
            value: text(field.value())?.into(),
        });
    }
    let mut available = false;
    let mut streamed = false;
    let mut body_bytes = None;
    let mut bytes = Vec::new();
    match body {
        Ok(body) if body.bytes <= COMPOSER_BYTES && body.length_known => {
            body_bytes = Some(body.bytes);
            body.reader
                .take(COMPOSER_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| unavailable("Request body could not be read"))?;
            available = bytes.len() as u64 == body.bytes;
            if !available {
                notices.push(
                    "The retained request body is incomplete. Supply a replacement before sending."
                        .into(),
                );
            }
        }
        Ok(body) => {
            available = true;
            streamed = true;
            body_bytes = body.length_known.then_some(body.bytes);
            notices.push("The complete captured body will stream from a temporary file. Choose a replacement file or use the body editor to change it.".into());
        }
        Err(_) => notices
            .push("The complete request body is unavailable. Supply it before sending.".into()),
    }
    if !available {
        bytes.clear();
    } else if snapshot.imported && has_transfer_compression(&head.headers) {
        notices.push(TRANSFER_CODING_NOTICE.into());
    }
    let body = bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    });
    Ok(ComposerSource {
        method: head.method.clone(),
        url: url(&head),
        headers,
        body,
        body_available: available,
        body_streamed: streamed,
        body_bytes,
        notices,
    })
}

pub(crate) fn copy_all_headers(
    service: &ApplicationSessionService,
    id: &str,
) -> Result<String, AppError> {
    let snapshot = snapshot(service, id)?;
    let head = request_head(&snapshot)?;
    let mut out = format!(
        "{} {} {}",
        head.method,
        request_target_text(head),
        snapshot
            .performance
            .protocols
            .iter()
            .find(|item| item.boundary == "client-request")
            .map_or(
                if snapshot.imported {
                    "HTTP/[unavailable]"
                } else {
                    protocol(head.source_version)
                },
                |item| item.version.as_str()
            )
    );
    append_headers(&mut out, &head.headers, snapshot.imported)?;
    let response = snapshot
        .response_heads
        .iter()
        .find(|item| item.boundary == ExchangeBoundary::ClientResponse)
        .or_else(|| snapshot.response_heads.last());
    if let Some(response) = response {
        let observed = snapshot
            .performance
            .protocols
            .iter()
            .find(|item| item.boundary == crate::inspector::boundary(response.boundary));
        let reason = observed
            .and_then(|item| item.reason.as_deref())
            .or_else(|| {
                if snapshot.imported || observed.is_some() {
                    return None;
                }
                http::StatusCode::from_u16(response.head.status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
            })
            .unwrap_or("");
        // Three CRLFs terminate the request line/block and leave two blank lines.
        write!(
            out,
            "\r\n\r\n\r\n{} {}",
            observed.map_or(
                if snapshot.imported {
                    "HTTP/[unavailable]"
                } else {
                    protocol(response.head.source_version)
                },
                |item| item.version.as_str()
            ),
            response.head.status
        )
        .expect("string write");
        if !reason.is_empty() {
            write!(out, " {reason}").expect("string write");
        }
        append_headers(&mut out, &response.head.headers, snapshot.imported)?;
    }
    Ok(out)
}

fn snapshot(service: &ApplicationSessionService, id: &str) -> Result<SessionSnapshot, AppError> {
    service
        .catalog()
        .get(ExchangeId(parse_session_id(id)?))
        .ok_or_else(|| unavailable("The selected request is no longer retained"))
}

fn request_head(snapshot: &SessionSnapshot) -> Result<&RequestHead, AppError> {
    snapshot
        .request_heads
        .iter()
        .find(|item| item.boundary == ExchangeBoundary::ClientRequest)
        .or_else(|| snapshot.request_heads.first())
        .map(|item| &item.head)
        .ok_or_else(|| unavailable("Request headers are unavailable"))
}

struct OriginalBody {
    reader: Box<dyn Read + Send>,
    bytes: u64,
    length_known: bool,
    content_codings: Vec<String>,
    project_transfer_codings: bool,
}

impl OriginalBody {
    fn replay_head<'a>(&self, head: &'a RequestHead) -> Result<Cow<'a, RequestHead>, AppError> {
        validate_replay_codings(&head.headers, &self.content_codings)?;
        if !self.project_transfer_codings {
            return Ok(Cow::Borrowed(head));
        }
        let Some(headers) = label_retained_codings(&head.headers, &self.content_codings)? else {
            return Ok(Cow::Borrowed(head));
        };
        let mut head = head.clone();
        head.headers = headers;
        Ok(Cow::Owned(head))
    }
}

pub(crate) fn validate_replay_codings(
    headers: &HeaderBlock,
    codings: &[String],
) -> Result<(), AppError> {
    if !codings.is_empty()
        && headers
            .values("connection")
            .flat_map(|value| value.split(|&byte| byte == b','))
            .any(|name| name.trim_ascii().eq_ignore_ascii_case(b"content-encoding"))
    {
        return Err(unavailable(
            "The captured Connection field prevents forwarding the saved content coding with this body.",
        ));
    }
    Ok(())
}

pub(crate) fn label_retained_codings(
    headers: &HeaderBlock,
    codings: &[String],
) -> Result<Option<HeaderBlock>, AppError> {
    // The retained entity can still carry compression originally recorded
    // under Transfer-Encoding. Preserve the wire head and label its saved bytes.
    let original = headers
        .values("content-encoding")
        .flat_map(|value| value.split(|&byte| byte == b','))
        .map(<[u8]>::trim_ascii);
    if original.eq(codings.iter().map(String::as_bytes)) {
        return Ok(None);
    }
    if headers.iter().any(|field| {
        field.name_eq("content-encoding")
            && (field.is_redacted() || std::str::from_utf8(field.value()).is_err())
    }) {
        return Err(unavailable(
            "The captured content coding cannot be represented as a replay header.",
        ));
    }
    let mut headers = headers.clone();
    headers.remove_all("content-encoding");
    if !codings.is_empty() {
        headers.push(
            transmog_core::HeaderField::try_new("Content-Encoding", codings.join(", "))
                .map_err(|_| unavailable("The retained body's content coding is invalid"))?,
        );
    }
    Ok(Some(headers))
}

pub(crate) fn projected_transfer_headers(
    headers: &HeaderBlock,
    stored: &[String],
    request: bool,
) -> Result<Option<HeaderBlock>, AppError> {
    if headers.iter().any(|field| {
        field.is_redacted()
            && (field.name_eq("content-encoding") || field.name_eq("transfer-encoding"))
    }) || transmog_content::ContentCodingStack::from_headers(
        headers,
        transmog_content::ContentLimits::default().max_coding_layers(),
    )
    .is_err()
    {
        return Ok(None);
    }
    let Some(transfer) = transmog_saz::retained_transfer_codings(headers, request) else {
        return Ok(None);
    };
    let original = crate::response_assets::asset_codings(headers);
    if !original
        .iter()
        .map(String::as_str)
        .chain(transfer)
        .eq(stored.iter().map(String::as_str))
    {
        return Ok(None);
    }
    label_retained_codings(headers, stored)
}

fn original_body(
    snapshot: &SessionSnapshot,
    store: Option<&BodyStore>,
) -> Result<OriginalBody, AppError> {
    let head = request_head(snapshot)?;
    let boundary = snapshot
        .request_heads
        .iter()
        .find(|item| item.boundary == ExchangeBoundary::ClientRequest)
        .map_or(ExchangeBoundary::UpstreamRequest, |item| item.boundary);
    let observed = snapshot
        .bodies
        .iter()
        .find(|body| body.boundary == boundary);
    let known_empty = snapshot.sequence_loss == 0
        && matches!(snapshot.terminal, Some(SessionTerminal::Completed(_)))
        && observed.is_none_or(|body| body.observed_bytes == 0 && !body.truncated)
        && head
            .headers
            .values("content-length")
            .all(|value| value == b"0")
        && head.headers.values("transfer-encoding").next().is_none();
    if let Some(store) = store {
        store
            .flush()
            .map_err(|_| unavailable("Request body metadata is unavailable"))?;
        if let Some(metadata) = store
            .metadata(snapshot.exchange_id)
            .into_iter()
            .find(|body| body.boundary == crate::inspector::boundary(boundary))
        {
            if metadata.availability != BodyAvailability::Complete {
                if known_empty && !snapshot.imported {
                    return Ok(empty_body());
                }
                return Err(unavailable("Complete request bytes are unavailable"));
            }
            let reader: Box<dyn Read + Send> = if metadata.retained_bytes == 0 {
                Box::new(std::io::Cursor::new(Vec::<u8>::new()))
            } else {
                Box::new(
                    store
                        .open_complete(snapshot.exchange_id, boundary)
                        .map_err(|_| unavailable("Complete request bytes are unavailable"))?,
                )
            };
            return Ok(OriginalBody {
                reader,
                bytes: metadata.retained_bytes,
                length_known: metadata.length_known,
                project_transfer_codings: snapshot.imported
                    && transmog_saz::retained_transfer_codings(&head.headers, true).is_some(),
                content_codings: metadata.content_codings,
            });
        }
    }
    if known_empty {
        return Ok(empty_body());
    }
    Err(unavailable("Complete request bytes are unavailable"))
}

fn empty_body() -> OriginalBody {
    OriginalBody {
        reader: Box::new(std::io::Cursor::new(Vec::<u8>::new())),
        bytes: 0,
        length_known: true,
        content_codings: Vec::new(),
        project_transfer_codings: false,
    }
}

#[derive(Clone, Copy)]
enum CommandBody<'a> {
    Empty,
    Text(&'a str),
    Bytes(&'a [u8]),
    File(&'a str),
}

#[cfg(test)]
fn generate(
    head: &RequestHead,
    format: RequestCommandFormat,
    body: CommandBody<'_>,
    available: bool,
) -> Result<RequestCommand, AppError> {
    generate_version(head, protocol(head.source_version), format, body, available)
}

pub(crate) const UNKNOWN_PROTOCOL_NOTICE: &str =
    "The request’s HTTP version is unavailable. The command uses HTTP/1.1.";

fn generate_version(
    head: &RequestHead,
    version: &str,
    format: RequestCommandFormat,
    body: CommandBody<'_>,
    available: bool,
) -> Result<RequestCommand, AppError> {
    if head.target.path == "*" && matches!(format, RequestCommandFormat::Powershell) {
        return Err(unavailable(
            "Use Copy as cURL to send this request with its asterisk target.",
        ));
    }
    if matches!(format, RequestCommandFormat::Powershell) && !cfg!(windows) {
        return Err(invalid("PowerShell generation is available on Windows"));
    }
    let mut notices = Vec::new();
    let version = if version == "Unavailable" {
        notices.push(UNKNOWN_PROTOCOL_NOTICE.into());
        "HTTP/1.1"
    } else {
        version
    };
    if head
        .headers
        .iter()
        .any(transmog_core::HeaderField::is_redacted)
    {
        notices.push("Redacted values are marked REPLACE_REDACTED_VALUE. Replace them before running the command.".into());
    }
    if head.headers.iter().any(framing) {
        notices.push("Content-Length and Transfer-Encoding are regenerated by the HTTP client for the supplied body.".into());
    }
    if available && has_transfer_compression(&head.headers) {
        notices.push(TRANSFER_CODING_NOTICE.into());
    }
    if head
        .headers
        .iter()
        .any(|field| field.name_eq("proxy-authorization"))
    {
        notices.push(if matches!(format, RequestCommandFormat::Powershell) {
            "Proxy-Authorization is omitted because .NET proxy authentication cannot reproduce that header faithfully. Configure proxy credentials explicitly if needed."
        } else {
            "Proxy-Authorization is scoped to the proxy. Supply --proxy with the intended proxy address if needed."
        }.into());
    }
    let headers = command_headers(&head.headers)?;
    let text = match format {
        RequestCommandFormat::Curl => {
            notices.push(if head.target.path == "*" {
                "Uses POSIX shell quoting. Paste into a shell such as Bash."
            } else {
                "Uses POSIX shell quoting. Paste into a shell such as Bash. Windows PowerShell 5.1 has a curl alias. Use Copy as PowerShell there."
            }.into());
            curl(head, version, &headers, &body)?
        }
        RequestCommandFormat::Powershell => {
            if let Some(reason) = webrequest_limit(head, version, &headers, &body) {
                notices.push(format!("Uses .NET HTTP commands because Invoke-WebRequest in PowerShell 5.1 cannot preserve {reason}. Header formatting may be normalized; redirects and automatic cookies are disabled. HTTP/2 and HTTP/3 use HTTP/1.1."));
                powershell(head, version, &headers, &body)
            } else {
                notices.push("Uses Invoke-WebRequest with basic parsing and redirects disabled, compatible with PowerShell 5.1 and 7. The HTTP client may normalize the URL and transport headers; HTTP errors are shown by PowerShell.".into());
                webrequest(head, &headers, &body)
            }
        }
    };
    Ok(RequestCommand {
        text,
        notices,
        body_file_required: matches!(body, CommandBody::File(_)),
        body_file_available: available,
    })
}

fn command_headers(block: &HeaderBlock) -> Result<Vec<(String, String)>, AppError> {
    block
        .iter()
        .filter(|field| !framing(field))
        .map(|field| {
            Ok((
                text(field.name())?.into(),
                if field.is_redacted() {
                    "REPLACE_REDACTED_VALUE".into()
                } else {
                    text(field.value())?.into()
                },
            ))
        })
        .collect()
}

fn framing(field: &transmog_core::HeaderField) -> bool {
    field.name_eq("content-length")
        || field.name_eq("transfer-encoding")
        || field.name_eq("trailer")
}

fn has_transfer_compression(headers: &HeaderBlock) -> bool {
    headers
        .values("transfer-encoding")
        .flat_map(|value| value.split(|&byte| byte == b','))
        .any(|token| {
            let token = token.trim_ascii();
            !token.is_empty()
                && !token.eq_ignore_ascii_case(b"identity")
                && !token.eq_ignore_ascii_case(b"chunked")
        })
        && headers.values("content-encoding").next().is_some()
}
fn request_protocol(snapshot: &SessionSnapshot) -> &str {
    if crate::composer_response::is_prepared_request(snapshot) {
        return "Unavailable";
    }
    snapshot
        .performance
        .protocols
        .iter()
        .find(|item| item.boundary == "client-request")
        .map_or_else(
            || request_head(snapshot).map_or("HTTP/1.1", |head| protocol(head.source_version)),
            |item| item.version.as_str(),
        )
}
fn curl_protocol(version: &str) -> &'static str {
    match version {
        "HTTP/1.0" => "--http1.0",
        "HTTP/2" | "HTTP/2.0" => "--http2-prior-knowledge",
        "HTTP/3" | "HTTP/3.0" => "--http3-only",
        _ => "--http1.1",
    }
}
fn protocol(version: HttpLegVersion) -> &'static str {
    match version {
        HttpLegVersion::Http1 => "HTTP/1.1",
        HttpLegVersion::Http2 => "HTTP/2",
        HttpLegVersion::Http3 => "HTTP/3",
    }
}
pub(crate) fn url(head: &RequestHead) -> String {
    target_url(&head.target)
}

pub(crate) const ASTERISK_RULE_UNAVAILABLE: &str =
    "Choose a request with a URL path to create an exact-match rule.";

pub(crate) fn request_target_text(head: &RequestHead) -> String {
    if head.target.path == "*" {
        "*".into()
    } else {
        url(head)
    }
}

pub(crate) fn target_url(target: &Target) -> String {
    let path = if target.path == "*" {
        "/"
    } else {
        &target.path
    };
    format!(
        "{}://{}{}{}",
        target.scheme,
        target.authority,
        path,
        target
            .query
            .as_ref()
            .map_or_else(String::new, |query| format!("?{query}"))
    )
}
fn text(bytes: &[u8]) -> Result<&str, AppError> {
    std::str::from_utf8(bytes).map_err(|_| unavailable("This header contains non-text bytes and cannot be represented faithfully as clipboard text"))
}
fn invalid(message: &str) -> AppError {
    AppError::new(ErrorCategory::InvalidInput, message, false)
}
fn unavailable(message: &str) -> AppError {
    AppError::new(ErrorCategory::Unavailable, message, false)
}
pub(crate) fn append_escaped_header_bytes(out: &mut String, bytes: &[u8]) {
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for byte in chunk.invalid() {
            write!(out, "\\x{byte:02x}").expect("string write");
        }
    }
}

fn append_headers(out: &mut String, block: &HeaderBlock, imported: bool) -> Result<(), AppError> {
    for field in block.iter() {
        write!(out, "\r\n{}: ", text(field.name())?).expect("string write");
        if field.is_redacted() {
            out.push_str("[redacted]");
        } else if imported {
            append_escaped_header_bytes(out, field.value());
        } else {
            out.push_str(text(field.value())?);
        }
    }
    Ok(())
}
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn curl(
    head: &RequestHead,
    version: &str,
    headers: &[(String, String)],
    body: &CommandBody<'_>,
) -> Result<String, AppError> {
    let mut parts = vec![
        "curl --disable --globoff --path-as-is".into(),
        curl_protocol(version).into(),
        format!("--request {}", sh_quote(&head.method)),
    ];
    if head.target.path == "*" {
        parts.push("--request-target '*'".into());
    }
    for (name, value) in curl_headers(headers) {
        parts.push(format!(
            "{} {}",
            if name.eq_ignore_ascii_case("proxy-authorization") {
                "--proxy-header"
            } else {
                "--header"
            },
            sh_quote(&curl_header(&name, &value, headers))
        ));
    }
    match body {
        CommandBody::Bytes(_) => return Err(invalid("Binary cURL bodies require a file")),
        CommandBody::Empty => {}
        CommandBody::Text(value) => parts.push(format!(
            "{} {}",
            if value.starts_with('@') {
                "--data-raw"
            } else {
                "--data-binary"
            },
            sh_quote(value)
        )),
        CommandBody::File(path) => {
            parts.push(format!("--data-binary {}", sh_quote(&format!("@{path}"))));
        }
    }
    parts.push(format!("--url {}", sh_quote(&url(head))));
    Ok(parts.join(" \\\n  "))
}

fn curl_header(name: &str, value: &str, headers: &[(String, String)]) -> String {
    if value.is_empty()
        && headers
            .iter()
            .any(|(field, _)| field.eq_ignore_ascii_case(name))
    {
        format!("{name};")
    } else {
        format!("{name}: {value}")
    }
}

fn curl_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut result = headers.to_vec();
    for name in ["User-Agent", "Accept", "Content-Type"] {
        if !headers
            .iter()
            .any(|(field, _)| field.eq_ignore_ascii_case(name))
        {
            result.push((name.into(), String::new()));
        }
    }
    result
}

// Select the portable 5.1/7 subset, rather than dropping fields or silently
// combining duplicate values to fit the cmdlet's dictionary input.
fn webrequest_limit(
    head: &RequestHead,
    version: &str,
    headers: &[(String, String)],
    body: &CommandBody<'_>,
) -> Option<&'static str> {
    if version == "HTTP/1.0" {
        return Some("the recorded HTTP/1.0 version");
    }
    if !["GET", "HEAD", "POST", "PUT", "DELETE", "OPTIONS", "TRACE"].contains(&head.method.as_str())
    {
        return Some("this HTTP method");
    }
    if matches!(head.method.as_str(), "GET" | "HEAD" | "TRACE")
        && !matches!(body, CommandBody::Empty)
    {
        return Some("a body on this HTTP method");
    }
    let mut names = std::collections::HashSet::new();
    for (name, value) in headers {
        let name = name.to_ascii_lowercase();
        if !names.insert(name.clone()) {
            return Some("duplicate header fields");
        }
        if [
            "connection",
            "expect",
            "date",
            "range",
            "trailer",
            "upgrade",
            "keep-alive",
        ]
        .contains(&name.as_str())
        {
            return Some("this restricted transport header");
        }
        if name == "cookie" {
            return Some("the original Cookie header");
        }
        if name == "content-type" && value.is_empty() {
            return Some("an explicitly empty Content-Type");
        }
    }
    None
}

fn webrequest(head: &RequestHead, headers: &[(String, String)], body: &CommandBody<'_>) -> String {
    let mut out = format!(
        "$requestParameters = @{{\r\n  Uri = {}\r\n  Method = {}\r\n  UseBasicParsing = $true\r\n  MaximumRedirection = 0\r\n  ErrorAction = 'Stop'\r\n  UserAgent = ''\r\n  Headers = @{{\r\n",
        ps_quote(&url(head)),
        ps_quote(&head.method)
    );
    for (name, value) in headers {
        if ["user-agent", "content-type", "proxy-authorization"]
            .iter()
            .any(|field| name.eq_ignore_ascii_case(field))
        {
            continue;
        }
        writeln!(out, "    {} = {}\r", ps_quote(name), ps_quote(value)).expect("string write");
    }
    out.push_str("  }\r\n}\r\n");
    for (name, value) in headers {
        let parameter = if name.eq_ignore_ascii_case("user-agent") {
            Some("UserAgent")
        } else if name.eq_ignore_ascii_case("content-type") {
            Some("ContentType")
        } else {
            None
        };
        if let Some(parameter) = parameter {
            writeln!(
                out,
                "$requestParameters.{parameter} = {}\r",
                ps_quote(value)
            )
            .expect("string write");
        }
    }
    match body {
        CommandBody::Empty => {}
        CommandBody::File(path) => {
            writeln!(out, "$requestParameters.InFile = {}\r", ps_quote(path))
                .expect("string write");
        }
        CommandBody::Text(value) => {
            writeln!(
                out,
                "$requestParameters.Body = [Convert]::FromBase64String('{}')\r",
                STANDARD.encode(value.as_bytes())
            )
            .expect("string write");
        }
        CommandBody::Bytes(value) => {
            writeln!(
                out,
                "$requestParameters.Body = [Convert]::FromBase64String('{}')\r",
                STANDARD.encode(value)
            )
            .expect("string write");
        }
    }
    if head.target.scheme == "http"
        && headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
    {
        out.push_str("if ($PSVersionTable.PSVersion.Major -ge 7) { $requestParameters.AllowUnencryptedAuthentication = $true }\r\n");
    }
    out.push_str("Invoke-WebRequest @requestParameters");
    out
}

fn powershell(
    head: &RequestHead,
    version: &str,
    headers: &[(String, String)],
    body: &CommandBody<'_>,
) -> String {
    let mut out = format!(
        "Add-Type -AssemblyName System.Net.Http\r\n$handler = New-Object System.Net.Http.HttpClientHandler\r\n$handler.AllowAutoRedirect = $false\r\n$handler.UseCookies = $false\r\n$handler.UseDefaultCredentials = $false\r\n$handler.AutomaticDecompression = [Net.DecompressionMethods]::None\r\n$client = New-Object System.Net.Http.HttpClient($handler)\r\n$request = New-Object System.Net.Http.HttpRequestMessage\r\n$request.Method = New-Object System.Net.Http.HttpMethod({})\r\n$request.RequestUri = {}\r\n$request.Version = [Version]'{}'\r\n$response = $null\r\n$bodyStream = $null\r\ntry {{\r\n",
        ps_quote(&head.method),
        ps_quote(&url(head)),
        if version == "HTTP/1.0" { "1.0" } else { "1.1" }
    );
    let expression = match body {
        CommandBody::Empty => "[byte[]]@()".into(),
        CommandBody::Bytes(value) => {
            format!("[Convert]::FromBase64String('{}')", STANDARD.encode(value))
        }
        CommandBody::Text(value) => format!(
            "[Convert]::FromBase64String('{}')",
            STANDARD.encode(value.as_bytes())
        ),
        CommandBody::File(_) => String::new(),
    };
    // A content object also accommodates Content-Type on an empty request.
    if let CommandBody::File(path) = body {
        writeln!(out,"  $bodyStream = [IO.File]::OpenRead({})\r\n  $request.Content = New-Object System.Net.Http.StreamContent($bodyStream)",ps_quote(path)).expect("string write");
    } else {
        writeln!(out, "  $bodyBytes = {expression}\r\n  $request.Content = New-Object System.Net.Http.ByteArrayContent(,$bodyBytes)").expect("string write");
    }
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("proxy-authorization") {
            continue;
        }
        let (name, value) = (ps_quote(name), ps_quote(value));
        writeln!(out, "  if (!$request.Headers.TryAddWithoutValidation({name}, {value})) {{\r\n    if (!$request.Content.Headers.TryAddWithoutValidation({name}, {value})) {{ throw 'A captured header could not be added' }}\r\n  }}").expect("string write");
    }
    out.push_str("  $response = $client.SendAsync($request).GetAwaiter().GetResult()\r\n  $response\r\n  $response.Content.ReadAsStringAsync().GetAwaiter().GetResult()\r\n} finally {\r\n  if ($response) { $response.Dispose() }\r\n  $request.Dispose()\r\n  if ($bodyStream) { $bodyStream.Dispose() }\r\n  $client.Dispose()\r\n  $handler.Dispose()\r\n}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use transmog_core::{HeaderField, Target};

    fn head() -> RequestHead {
        RequestHead {
            method: "POST".into(),
            target: Target {
                scheme: "https".into(),
                authority: "example.invalid".into(),
                host: "example.invalid".into(),
                port: 443,
                path: "/path".into(),
                query: Some("q=$('hostile')&x=[1]".into()),
            },
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("X-Test", "one").unwrap(),
                HeaderField::try_new("X-Test", "two'$(never)").unwrap(),
            ]),
            source_version: HttpLegVersion::Http1,
        }
    }

    #[test]
    fn shell_literals_keep_hostile_text_and_duplicates_inert() {
        let head = head();
        let result = generate(
            &head,
            RequestCommandFormat::Curl,
            CommandBody::Text("a'$(never)\nnext"),
            true,
        )
        .unwrap();
        assert!(result.text.contains("'a'\"'\"'$(never)\nnext'"));
        assert_eq!(result.text.matches("--header 'X-Test:").count(), 2);
        assert!(result.text.contains("--globoff --path-as-is"));
        assert!(!result.text.contains("--location"));
    }

    #[test]
    fn redaction_has_explicit_placeholders_and_never_leaks_values() {
        let mut head = head();
        head.headers
            .push(HeaderField::try_new("Authorization", "Bearer secret").unwrap());
        head.headers.redact_sensitive();
        let result = generate(
            &head,
            RequestCommandFormat::Curl,
            CommandBody::File("request-body.bin"),
            false,
        )
        .unwrap();
        assert!(result.body_file_required);
        assert!(!result.body_file_available);
        assert!(result.text.contains("REPLACE_REDACTED_VALUE"));
        assert!(!result.text.contains("secret"));
        assert_ne!(result.notices, [] as [std::string::String; 0]);
    }

    #[test]
    fn plain_curl_never_has_a_shell_wrapper_or_executable_suffix() {
        let generated = generate(
            &head(),
            RequestCommandFormat::Curl,
            CommandBody::Text("é\n\"test\""),
            true,
        )
        .unwrap();
        assert!(generated.text.starts_with("curl --disable"));
        assert!(!generated.text.contains("curl.exe"));
        assert!(!generated.text.contains("FromBase64String"));
        assert!(generated.text.contains("--data-binary 'é\n\"test\"'"));
    }

    #[cfg(windows)]
    #[test]
    fn powershell_works_without_version_seven_syntax_or_ambient_credentials() {
        let result = generate(
            &head(),
            RequestCommandFormat::Powershell,
            CommandBody::File("C:\\captured body's\\é.bin"),
            true,
        )
        .unwrap();
        assert!(
            result
                .text
                .contains("[IO.File]::OpenRead('C:\\captured body''s\\é.bin')")
        );
        assert!(result.text.contains("$handler.UseCookies = $false"));
        assert!(result.text.contains("$handler.AllowAutoRedirect = $false"));
        assert!(!result.text.contains("SkipCertificateCheck"));
    }

    #[test]
    fn proxy_credentials_remain_proxy_scoped_and_origin_credentials_are_preserved() {
        let mut head = head();
        head.headers
            .push(HeaderField::try_new("Proxy-Authorization", "Basic proxy-secret").unwrap());
        head.headers
            .push(HeaderField::try_new("Authorization", "Bearer origin-secret").unwrap());
        let result = generate(&head, RequestCommandFormat::Curl, CommandBody::Empty, true).unwrap();
        assert!(
            result
                .text
                .contains("--proxy-header 'Proxy-Authorization: Basic proxy-secret'")
        );
        assert!(!result.text.contains("--header 'Proxy-Authorization:"));
        assert!(
            result
                .text
                .contains("--header 'Authorization: Bearer origin-secret'")
        );
        #[cfg(windows)]
        {
            let result = generate(
                &head,
                RequestCommandFormat::Powershell,
                CommandBody::Empty,
                true,
            )
            .unwrap();
            assert!(!result.text.contains("proxy-secret"));
            assert!(result.text.contains("origin-secret"));
            assert!(
                result
                    .notices
                    .iter()
                    .any(|notice| notice.contains("Proxy-Authorization is omitted"))
            );
            assert!(!result.body_file_required);
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // One complete exchange checks shared original evidence end to end.
    async fn full_headers_binary_body_and_composer_share_original_evidence() {
        use std::sync::Arc;
        use transmog_core::{
            ConnectionId, ResponseHead, SessionId, SessionMetadata, StreamId,
            intercept::{CompletedExchange, ExchangeMetadata},
            observe::{ObservedBodyChunk, Observer, ObserverEvent, ObserverEventKind},
        };
        let root = tempfile::tempdir().unwrap();
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let store = BodyStore::new(crate::BodyStoreConfig::product_default(
            root.path().join("bodies"),
        ))
        .unwrap();
        let mut head = head();
        head.headers
            .push(HeaderField::try_new("Cookie", vec![b'a'; 5000]).unwrap());
        head.headers
            .push(HeaderField::try_new("Content-Encoding", "gzip").unwrap());
        let response = ResponseHead {
            status: 404,
            source_version: HttpLegVersion::Http1,
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("X-Response", "one").unwrap(),
                HeaderField::try_new("X-Response", "two").unwrap(),
            ]),
        };
        let metadata = Arc::new(ExchangeMetadata::from_session(
            &SessionMetadata {
                session_id: SessionId(1),
                downstream_connection_id: ConnectionId(1),
                stream_id: StreamId(1),
                client_addr: "192.0.2.1:1000".parse().unwrap(),
                client_identity: transmog_core::ClientIdentity::default(),
                proxy_addr: "127.0.0.1:8888".parse().unwrap(),
                ingress_version: HttpLegVersion::Http1,
                egress_version: Some(HttpLegVersion::Http1),
            },
            head.target.clone(),
        ));
        let bytes = b"\x1f\x8b\x00\xffraw\r\n";
        let kinds = vec![
            ObserverEventKind::ExchangeStarted {
                metadata: metadata.clone(),
            },
            ObserverEventKind::RequestHeadObserved {
                boundary: ExchangeBoundary::ClientRequest,
                head: head.clone(),
            },
            ObserverEventKind::ResponseHeadObserved {
                boundary: ExchangeBoundary::ClientResponse,
                ended_at_headers: false,
                head: response.clone(),
            },
            ObserverEventKind::BodyChunk(ObservedBodyChunk {
                boundary: ExchangeBoundary::ClientRequest,
                byte_count: bytes.len(),
                sample: Some(bytes::Bytes::copy_from_slice(bytes)),
                truncated: false,
            }),
            ObserverEventKind::Completed(CompletedExchange {
                metadata,
                request_head: head,
                response_head: response,
            }),
        ];
        for (index, kind) in kinds.into_iter().enumerate() {
            let event = ObserverEvent {
                exchange_id: ExchangeId(1),
                sequence: index as u64 + 1,
                kind,
            };
            service.catalog().apply(event.clone());
            store.on_event(event).await.unwrap();
        }
        let id = "00000000000000000000000000000001";
        let headers = copy_all_headers(&service, id).unwrap();
        assert!(
            headers
                .starts_with("POST https://example.invalid/path?q=$('hostile')&x=[1] HTTP/1.1\r\n")
        );
        assert!(headers.contains(&format!("Cookie: {}", "a".repeat(5000))));
        assert!(headers.contains("Content-Encoding: gzip\r\n\r\n\r\nHTTP/1.1 404 Not Found"));
        assert!(headers.ends_with("X-Response: one\r\nX-Response: two"));
        let generated = command(&service, Some(&store), id, RequestCommandFormat::Curl).unwrap();
        assert!(generated.body_file_required && generated.body_file_available);
        #[cfg(windows)]
        {
            let generated =
                command(&service, Some(&store), id, RequestCommandFormat::Powershell).unwrap();
            assert!(!generated.body_file_required);
            assert!(generated.text.contains(&STANDARD.encode(bytes)));
        }
        let prepared = prepare_file(&service, Some(&store), id).unwrap();
        let path = root.path().join("captured body.bin");
        prepared.save_to(path.clone()).await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        let source = composer_source(&service, Some(&store), id).unwrap();
        assert!(source.body_available);
        assert_eq!(source.body, "1f8b00ff7261770d0a");
        assert!(
            source
                .headers
                .iter()
                .any(|header| header.name == "Content-Encoding" && header.value == "gzip")
        );
        assert_eq!(
            store
                .metadata(ExchangeId(1))
                .into_iter()
                .find(|body| body.boundary == "client-request")
                .unwrap()
                .content_codings,
            ["gzip"]
        );
        let wire = store.metadata(ExchangeId(1));
        assert_eq!(
            wire.iter()
                .find(|body| body.boundary == "client-request")
                .unwrap()
                .wire_body_bytes,
            Some(bytes.len() as u64)
        );
        drop(store);
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::too_many_lines)] // Qualifies generated commands against raw local HTTP evidence.
    fn generated_commands_reach_only_a_controlled_echo_with_original_bytes() {
        use std::{
            io::{self, Read, Write},
            net::TcpListener,
            sync::mpsc::{self, RecvTimeoutError},
            time::{Duration, Instant},
        };
        let directory = tempfile::tempdir().unwrap();
        for scenario in [
            "webrequest",
            "duplicate",
            "file",
            "dotnet-file",
            "curl-text",
            "curl-file",
            "curl-unicode-file",
        ] {
            let shells: Vec<&str> = if scenario.starts_with("curl") {
                vec!["C:\\Program Files\\Git\\bin\\bash.exe"]
            } else {
                vec!["powershell.exe", "pwsh.exe"]
            };
            for shell in shells {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let address = listener.local_addr().unwrap();
                listener.set_nonblocking(true).unwrap();
                let (command_running, command_finished) = mpsc::channel::<()>();
                let server = std::thread::spawn(move || -> io::Result<Vec<u8>> {
                    let deadline = Instant::now() + Duration::from_secs(15);
                    let mut socket = loop {
                        match listener.accept() {
                            Ok((socket, _)) => break socket,
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                if Instant::now() >= deadline {
                                    return Err(io::Error::new(
                                        io::ErrorKind::TimedOut,
                                        "timed out waiting for the command to connect",
                                    ));
                                }
                                if let Err(RecvTimeoutError::Disconnected) =
                                    command_finished.recv_timeout(Duration::from_millis(10))
                                {
                                    return Err(io::Error::new(
                                        io::ErrorKind::ConnectionAborted,
                                        "command exited without connecting to the fixture",
                                    ));
                                }
                            }
                            Err(error) => return Err(error),
                        }
                    };
                    socket.set_nonblocking(false)?;
                    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
                    let mut captured = Vec::new();
                    let mut buf = [0_u8; 4096];
                    loop {
                        let count = socket.read(&mut buf)?;
                        if count == 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "request ended early",
                            ));
                        }
                        captured.extend_from_slice(&buf[..count]);
                        if let Some(offset) =
                            captured.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                        {
                            let headers = String::from_utf8_lossy(&captured[..offset]);
                            let length = headers
                                .lines()
                                .find_map(|line| {
                                    line.split_once(':')
                                        .filter(|(name, _)| {
                                            name.eq_ignore_ascii_case("content-length")
                                        })
                                        .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if captured.len() >= offset + 4 + length {
                                break;
                            }
                            if headers
                                .lines()
                                .any(|line| line.eq_ignore_ascii_case("Expect: 100-continue"))
                            {
                                socket.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
                            }
                        }
                    }
                    socket.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    )?;
                    Ok(captured)
                });
                let mut request = head();
                request.target.scheme = "http".into();
                request.target.authority = address.to_string();
                request.target.host = "127.0.0.1".into();
                request.target.port = address.port();
                request.target.query = Some("q=%27%24%28hostile%29&x=[1]".into());
                request.headers = HeaderBlock::from_fields(vec![
                    HeaderField::try_new("User-Agent", "Transmog qualification").unwrap(),
                    HeaderField::try_new("Content-Type", "application/octet-stream").unwrap(),
                    HeaderField::try_new("Authorization", "Bearer fixture-only").unwrap(),
                    HeaderField::try_new("Cookie", "fixture=one").unwrap(),
                    HeaderField::try_new("X-Literal", "two'$(never)").unwrap(),
                ]);
                if scenario == "webrequest" || scenario == "file" {
                    request.headers.remove_all("cookie");
                }
                if scenario == "duplicate" {
                    request
                        .headers
                        .push(HeaderField::try_new("X-Literal", "second").unwrap());
                }
                let bytes: &[u8] = if scenario == "curl-text" {
                    "text'$(never)\nnext".as_bytes()
                } else if scenario == "curl-unicode-file" {
                    "é\r\n".as_bytes()
                } else {
                    b"\x00\xffraw\r\n"
                };
                let path = directory.path().join("body's é.bin");
                std::fs::write(&path, bytes).unwrap();
                let file = path.to_string_lossy().replace('\\', "/");
                let body = if scenario.ends_with("file") {
                    CommandBody::File(&file)
                } else if scenario == "curl-text" {
                    CommandBody::Text(std::str::from_utf8(bytes).unwrap())
                } else {
                    CommandBody::Bytes(bytes)
                };
                let format = if scenario.starts_with("curl") {
                    RequestCommandFormat::Curl
                } else {
                    RequestCommandFormat::Powershell
                };
                let generated = generate(&request, format, body, true).unwrap();
                assert_eq!(
                    generated.text.contains("Invoke-WebRequest"),
                    scenario == "webrequest" || scenario == "file"
                );
                let script = directory.path().join(if scenario.starts_with("curl") {
                    "echo.sh"
                } else {
                    "echo.ps1"
                });
                std::fs::write(
                    &script,
                    if scenario.starts_with("curl") {
                        generated.text.clone()
                    } else {
                        format!("\u{feff}{}", generated.text)
                    },
                )
                .unwrap();
                let mut command = std::process::Command::new(shell);
                if scenario.starts_with("curl") {
                    command.arg(script.to_string_lossy().replace('\\', "/"));
                } else {
                    command
                        .args([
                            "-NoProfile",
                            "-NonInteractive",
                            "-ExecutionPolicy",
                            "Bypass",
                            "-File",
                        ])
                        .arg(&script);
                }
                let output = command
                    .env("NO_PROXY", "*")
                    .env("no_proxy", "*")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("ALL_PROXY")
                    .output();
                drop(command_running);
                let captured = server.join();
                let output = output.unwrap_or_else(|error| panic!("{scenario}/{shell}: {error}"));
                assert!(
                    output.status.success(),
                    "{scenario}/{shell}: {} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                let captured = captured
                    .expect("local fixture thread panicked")
                    .unwrap_or_else(|error| panic!("{scenario}/{shell} local fixture: {error}"));
                let offset = captured
                    .windows(4)
                    .position(|part| part == b"\r\n\r\n")
                    .unwrap();
                assert_eq!(
                    &captured[offset + 4..],
                    bytes,
                    "{scenario}/{shell} changed body bytes"
                );
                let headers = String::from_utf8_lossy(&captured[..offset]);
                assert!(
                    headers.starts_with("POST /path?q=%27%24%28hostile%29&x=[1] HTTP/1.1")
                        || !scenario.starts_with("curl")
                            && headers
                                .starts_with("POST /path?q=%27%24%28hostile%29&x=%5B1%5D HTTP/1.1"),
                    "{scenario}/{shell}: {headers}"
                );
                for field in [
                    "User-Agent: Transmog qualification",
                    "Content-Type: application/octet-stream",
                    "Authorization: Bearer fixture-only",
                    "two'$(never)",
                ] {
                    assert!(
                        headers
                            .to_ascii_lowercase()
                            .contains(&field.to_ascii_lowercase()),
                        "{scenario}/{shell} lost {field}: {headers}"
                    );
                }
                if scenario != "webrequest" && scenario != "file" {
                    assert!(
                        headers.contains("Cookie: fixture=one"),
                        "{scenario}/{shell} lost cookies: {headers}"
                    );
                }
                if scenario == "duplicate" {
                    assert!(headers.contains("second"));
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn generated_windows_scripts_parse_in_both_powershell_versions_without_execution() {
        let directory = tempfile::tempdir().unwrap();
        for format in [RequestCommandFormat::Powershell] {
            let generated =
                generate(&head(), format, CommandBody::File("C:\\body's é.bin"), true).unwrap();
            let path = directory.path().join("parse-only.ps1");
            // A BOM lets Windows PowerShell read the UTF-8 fixture correctly.
            std::fs::write(&path, format!("\u{feff}{}", generated.text)).unwrap();
            for shell in ["powershell.exe", "pwsh.exe"] {
                let output = std::process::Command::new(shell)
                    .args(["-NoProfile", "-NonInteractive", "-Command", "$tokens=$null; $parseErrors=$null; $null=[System.Management.Automation.Language.Parser]::ParseFile($env:TRANSMOG_PARSE_SCRIPT,[ref]$tokens,[ref]$parseErrors); if($parseErrors.Count) { $parseErrors | ForEach-Object { $_.Message }; exit 1 }"])
                    .env("TRANSMOG_PARSE_SCRIPT", &path).output().unwrap();
                assert!(
                    output.status.success(),
                    "{shell} rejected generated syntax: {}",
                    String::from_utf8_lossy(&output.stdout)
                );
            }
        }
    }
}
