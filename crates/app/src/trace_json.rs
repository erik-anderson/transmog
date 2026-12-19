//! JSON archives map to the existing traffic, header and original-timing models.
use super::{
    AppError, Arc, AtomicBool, BTreeMap, BodySnapshot, ClientIdentity, Duration, ExchangeBoundary,
    ExchangeId, HashMap, HeaderBlock, HeaderField, HttpLegVersion, ImportData, ImportLimits,
    ImportedBody, Ordering, RequestHeadGaps, ResponseHead, SavedBodySource, SessionSnapshot,
    SessionTerminal, SourceReader, SystemTime, TraceEntry, Value, archive_request, empty_snapshot,
    invalid, metadata, timestamp, unavailable,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::io::{self, Read, Seek, SeekFrom, Write};
use transmog_capture::BreakpointPreviewEffects;
use transmog_core::performance::{ProtocolObservation, TransportObservation};

#[path = "trace_netlog.rs"]
mod netlog;
#[path = "trace_netlog_archive.rs"]
mod netlog_archive;
#[path = "trace_netlog_events.rs"]
mod netlog_events;
#[path = "trace_netlog_lines.rs"]
mod netlog_lines;
#[path = "trace_netlog_store.rs"]
pub(crate) mod netlog_store;

const JSON_READ_CHUNK_BYTES: usize = 64 * 1024;

struct CancelReader<'a, R> {
    reader: R,
    canceled: &'a AtomicBool,
}
impl<R: Read> Read for CancelReader<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        self.reader.read(bytes)
    }
}
impl<R: Seek> Seek for CancelReader<'_, R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.check()?;
        self.reader.seek(position)
    }
}
impl<R> CancelReader<'_, R> {
    fn check(&self) -> io::Result<()> {
        if self.canceled.load(Ordering::Acquire) {
            Err(io::Error::other("Trace import canceled"))
        } else {
            Ok(())
        }
    }
}

fn read_buffered_json<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    canceled: &AtomicBool,
) -> serde_json::Result<T> {
    if bytes.len() <= JSON_READ_CHUNK_BYTES {
        serde_json::from_slice(bytes)
    } else {
        serde_json::from_reader(io::BufReader::with_capacity(
            JSON_READ_CHUNK_BYTES,
            CancelReader {
                reader: bytes,
                canceled,
            },
        ))
    }
}
fn without_fields(value: &Value, excluded: &[&str]) -> Value {
    Value::Object(value.as_object().map_or_default(|map| {
        map.iter()
            .filter(|(key, _)| !excluded.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }))
}

fn read_json_input(reader: impl Read, canceled: &AtomicBool) -> Result<impl Read, AppError> {
    let mut reader = CancelReader { reader, canceled };
    let mut start = Vec::with_capacity(3);
    (&mut reader)
        .take(3)
        .read_to_end(&mut start)
        .map_err(|_| json_error(canceled, "JSON trace is unreadable"))?;
    if start == [0xef, 0xbb, 0xbf] {
        start.clear();
    }
    Ok(io::BufReader::new(io::Cursor::new(start).chain(reader)))
}

fn json_error(canceled: &AtomicBool, message: &str) -> AppError {
    if canceled.load(Ordering::Acquire) {
        unavailable("Trace import canceled")
    } else {
        invalid(message)
    }
}

struct NetlogDocument {
    document: netlog_lines::Document,
    records: Option<netlog_store::Records>,
}

fn decode_netlog(
    reader: impl Read,
    canceled: &AtomicBool,
    mut records: Option<netlog_store::Records>,
) -> Result<NetlogDocument, AppError> {
    let document = netlog_lines::read(
        read_json_input(reader, canceled)?,
        canceled,
        &mut |stream, offset, raw| {
            if let Some(records) = &mut records {
                records.append(stream, offset, raw)?;
            }
            Ok(())
        },
    )?;
    Ok(NetlogDocument { document, records })
}

#[derive(Default)]
pub(super) struct SourceOptions<'a> {
    pub(super) limits: ImportLimits,
    pub(super) member: Option<&'a str>,
    pub(super) expected_digest: Option<&'a [u8; 32]>,
    pub(super) choices: Option<&'a mut Vec<ValidatedArchiveMember>>,
    pub(super) required: Option<&'a AtomicBool>,
    pub(super) netlog_disk_allowed: bool,
}

pub(super) struct ValidatedArchiveMember {
    pub(super) name: String,
    pub(super) digest: [u8; 32],
}

pub(super) fn import_selected(
    reader: SourceReader,
    prefix: u64,
    trace_id: &str,
    format: crate::TraceFormat,
    selection: SourceOptions<'_>,
    canceled: &AtomicBool,
    progress: &dyn Fn(u64, u64),
) -> Result<ImportData, AppError> {
    match format {
        crate::TraceFormat::Har => {
            if selection.member.is_some() {
                return Err(invalid("The selected browser log requires a ZIP archive"));
            }
            let document = serde_json::from_reader(read_json_input(reader, canceled)?)
                .map_err(|_| json_error(canceled, "The trace is not valid JSON"))?;
            if canceled.load(Ordering::Acquire) {
                return Err(unavailable("Trace import canceled"));
            }
            har(
                &document,
                prefix,
                trace_id,
                selection.limits,
                canceled,
                progress,
            )
        }
        crate::TraceFormat::Netlog => {
            let writer = netlog_store::import_slot(canceled)?;
            let (decoded, container) = netlog_archive::read(reader, selection, canceled)?;
            if canceled.load(Ordering::Acquire) {
                return Err(unavailable("Trace import canceled"));
            }
            let mut imported = netlog::import(
                decoded.records.expect("selected import retains records"),
                &decoded.document,
                prefix,
                trace_id,
                canceled,
                progress,
            )?;
            imported.context["partial"] = Value::Bool(!decoded.document.notes.is_empty());
            imported.notes.extend(decoded.document.notes);
            container.record(&mut imported.context);
            imported.netlog_import_slot = Some(writer);
            Ok(imported)
        }
        _ => Err(invalid("Unsupported JSON trace")),
    }
}

fn empty(format: &'static str, context: Value) -> ImportData {
    ImportData {
        unbounded: true,
        sealed_native: false,
        native_loss: Arc::default(),
        source_keys: HashMap::new(),
        artifact: None,
        stream_index_bytes: 0,
        index_bytes: 0,
        sources: BTreeMap::new(),
        format,
        sessions: vec![],
        entries: HashMap::new(),
        bodies: vec![],
        context,
        notes: vec![],
        issues: vec![],
        netlog_evidence: None,
        netlog_import_slot: None,
    }
}
fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}
fn version(text: &str) -> HttpLegVersion {
    if text.starts_with("HTTP/2") || text == "h2" {
        HttpLegVersion::Http2
    } else if text.starts_with("HTTP/3") || text.starts_with("h3") {
        HttpLegVersion::Http3
    } else {
        HttpLegVersion::Http1
    }
}
fn protocol(
    snapshot: &mut SessionSnapshot,
    boundary: ExchangeBoundary,
    text: &str,
    reason: Option<String>,
) {
    if !text.is_empty() {
        snapshot.performance.protocols.push(ProtocolObservation {
            boundary: crate::inspector::boundary(boundary),
            version: text.into(),
            reason,
        });
    }
}
fn headers(value: &Value) -> Result<HeaderBlock, AppError> {
    let fields = value
        .as_array()
        .ok_or_else(|| invalid("HAR headers must be an array"))?;
    Ok(HeaderBlock::from_fields(
        fields
            .iter()
            .map(|field| {
                let name = field["name"]
                    .as_str()
                    .ok_or_else(|| invalid("HAR header name is missing"))?;
                let value = field["value"]
                    .as_str()
                    .ok_or_else(|| invalid("HAR header value is missing"))?;
                HeaderField::from_recorded(name, value)
                    .map_err(|_| invalid("HAR contains an invalid header"))
            })
            .collect::<Result<Vec<_>, _>>()?,
    ))
}

fn normalized_har_content_type(mime_type: &str, headers: &HeaderBlock) -> HeaderField {
    let original_types = headers
        .values("content-type")
        .filter_map(|value| std::str::from_utf8(value).ok());
    std::iter::once(mime_type)
        .chain(original_types)
        .filter_map(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| {
            // HTTP field names and media type components use the same token grammar.
            value.split_once('/').is_some_and(|(media, subtype)| {
                HeaderField::from_recorded(media, "").is_ok()
                    && HeaderField::from_recorded(subtype, "").is_ok()
            })
        })
        .chain(["text/plain"])
        .find_map(|value| {
            HeaderField::try_new("Content-Type", format!("{value}; charset=utf-8")).ok()
        })
        .expect("static UTF-8 content type")
}

fn charge(result: &mut ImportData, value: &Value) -> Result<(), AppError> {
    result.index_bytes = result.index_bytes.saturating_add(
        serde_json::to_vec(value)
            .map_err(|_| invalid("Invalid trace metadata"))?
            .len(),
    );
    Ok(())
}

/// Imported JSON body bytes are retained by their source lease.
#[derive(Debug, Clone)]
enum JsonBodyStorage {
    Empty,
    Disk {
        file: Arc<tempfile::NamedTempFile>,
        _directory: Option<Arc<tempfile::TempDir>>,
    },
    Memory(netlog_store::MemoryBytes),
}

#[derive(Debug)]
struct JsonBody {
    storage: JsonBodyStorage,
    offset: u64,
    bytes: u64,
}

impl SavedBodySource for JsonBody {
    fn open(&self) -> io::Result<Box<dyn Read + Send>> {
        self.open_at(0)
    }
    fn open_at(&self, offset: u64) -> io::Result<Box<dyn Read + Send>> {
        if offset > self.bytes {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let position = self.offset + offset;
        let bytes = self.bytes - offset;
        match &self.storage {
            JsonBodyStorage::Empty => Ok(Box::new(io::empty())),
            JsonBodyStorage::Disk { file, .. } => {
                let mut source = SourceReader::new(file.reopen()?)?;
                source.seek(SeekFrom::Start(position))?;
                Ok(Box::new(source.take(bytes)))
            }
            JsonBodyStorage::Memory(data) => {
                let mut cursor = io::Cursor::new(data.clone());
                cursor.set_position(position);
                Ok(Box::new(cursor.take(bytes)))
            }
        }
    }
    fn length(&self) -> Option<u64> {
        Some(self.bytes)
    }
}

enum BodyOutput {
    Disk(tempfile::NamedTempFile),
    Memory(Vec<u8>),
}

struct BodySpool {
    output: BodyOutput,
    directory: Option<Arc<tempfile::TempDir>>,
    pieces: Vec<(usize, u64, u64)>,
}
#[derive(Debug)]
struct PendingBody;
impl SavedBodySource for PendingBody {
    fn open(&self) -> std::io::Result<Box<dyn Read + Send>> {
        Err(std::io::Error::other("Body import is not published"))
    }
    fn length(&self) -> Option<u64> {
        None
    }
}
impl BodySpool {
    #[cfg(test)]
    fn resident_bytes(&self) -> u64 {
        match &self.output {
            BodyOutput::Disk(_) => 0,
            BodyOutput::Memory(buffer) => buffer.capacity() as u64,
        }
    }

    fn reserve_recovered_body(&mut self, bytes: u64) -> Result<(), AppError> {
        if let BodyOutput::Memory(buffer) = &mut self.output {
            let bytes = usize::try_from(bytes)
                .map_err(|_| invalid("Recovered browser response body exceeds its length limit"))?;
            buffer
                .try_reserve_exact(bytes)
                .map_err(|_| unavailable("Imported bodies could not be held in memory"))?;
        }
        Ok(())
    }

    fn in_capture(directory: Option<Arc<tempfile::TempDir>>) -> Result<Self, AppError> {
        let output = if let Some(directory) = &directory {
            BodyOutput::Disk(
                tempfile::NamedTempFile::new_in(directory.path())
                    .map_err(|_| unavailable("Imported body cache could not be created"))?,
            )
        } else {
            BodyOutput::Memory(Vec::new())
        };
        Ok(Self {
            output,
            directory,
            pieces: Vec::new(),
        })
    }

    fn position(&mut self) -> Result<u64, AppError> {
        match &mut self.output {
            BodyOutput::Disk(file) => file
                .as_file_mut()
                .stream_position()
                .map_err(|_| unavailable("Imported body cache failed")),
            BodyOutput::Memory(buffer) => Ok(buffer.len() as u64),
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), AppError> {
        match &mut self.output {
            BodyOutput::Disk(file) => file
                .write_all(bytes)
                .map_err(|_| unavailable("Imported body cache is full or unavailable")),
            BodyOutput::Memory(buffer) => {
                buffer
                    .try_reserve(bytes.len())
                    .map_err(|_| unavailable("Imported bodies could not be held in memory"))?;
                buffer.extend_from_slice(bytes);
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn publish(
        &mut self,
        result: &mut ImportData,
        snapshot: &mut SessionSnapshot,
        boundary: ExchangeBoundary,
        headers: HeaderBlock,
        response: Option<ResponseHead>,
        offset: u64,
        bytes: u64,
        observed: u64,
        complete: bool,
    ) {
        self.pieces.push((result.bodies.len(), offset, bytes));
        add_json_body(
            result,
            snapshot,
            ImportedBody {
                id: snapshot.exchange_id,
                boundary,
                headers,
                response,
                source: Arc::new(PendingBody),
                observed,
                complete,
            },
        );
    }

    fn finish(self, result: &mut ImportData) -> u64 {
        let (storage, memory_bytes) = match self.output {
            BodyOutput::Disk(file) => (
                JsonBodyStorage::Disk {
                    file: Arc::new(file),
                    _directory: self.directory,
                },
                0,
            ),
            BodyOutput::Memory(mut buffer) => {
                buffer.shrink_to_fit();
                let capacity = buffer.capacity() as u64;
                (
                    JsonBodyStorage::Memory(netlog_store::MemoryBytes(Arc::new(buffer))),
                    capacity,
                )
            }
        };
        for (position, offset, bytes) in self.pieces {
            result.bodies[position].source = Arc::new(JsonBody {
                storage: if bytes == 0 {
                    JsonBodyStorage::Empty
                } else {
                    storage.clone()
                },
                offset,
                bytes,
            });
        }
        memory_bytes
    }
}

fn add_json_body(result: &mut ImportData, snapshot: &mut SessionSnapshot, body: ImportedBody) {
    snapshot.bodies.push(BodySnapshot {
        boundary: body.boundary,
        observed_bytes: body.observed,
        retained_prefix: bytes::Bytes::new(),
        truncated: !body.complete,
        trailers: None,
    });
    result.bodies.push(body);
}

fn add_har_body(
    result: &mut ImportData,
    snapshot: &mut SessionSnapshot,
    boundary: ExchangeBoundary,
    headers: HeaderBlock,
    response: Option<ResponseHead>,
    bytes: Option<Vec<u8>>,
    observed: u64,
) {
    // HAR already supplies one decoded allocation per body. Move it into the
    // source so removing a request can release its bytes independently.
    let complete = bytes.is_some();
    let bytes = bytes.unwrap_or_default();
    if !result.unbounded {
        // Account for retained payloads in the shared inspection memory budget.
        result.index_bytes = result.index_bytes.saturating_add(bytes.capacity());
    }
    let source = JsonBody {
        offset: 0,
        bytes: bytes.len() as u64,
        storage: if bytes.is_empty() {
            JsonBodyStorage::Empty
        } else {
            JsonBodyStorage::Memory(netlog_store::MemoryBytes(Arc::new(bytes)))
        },
    };
    add_json_body(
        result,
        snapshot,
        ImportedBody {
            id: snapshot.exchange_id,
            boundary,
            headers,
            response,
            source: Arc::new(source),
            observed,
            complete,
        },
    );
}

#[allow(clippy::too_many_lines)]
fn har(
    document: &Value,
    prefix: u64,
    trace_id: &str,
    limits: ImportLimits,
    canceled: &AtomicBool,
    progress: &dyn Fn(u64, u64),
) -> Result<ImportData, AppError> {
    let log = document
        .get("log")
        .ok_or_else(|| invalid("HAR log is missing"))?;
    if !string(log, "version").starts_with("1.") {
        return Err(invalid("Unsupported HAR version; expected HAR 1.x"));
    }
    let entries = log["entries"]
        .as_array()
        .ok_or_else(|| invalid("HAR entries must be an array"))?;
    if entries.len() > limits.sessions() {
        return Err(invalid("HAR exceeds the viewer session limit"));
    }
    let transmog_har =
        log.get("_transmogCertificates").is_some() && string(&log["creator"], "name") == "Transmog";
    let capture_context = without_fields(log, &["entries", "_transmogCertificates"]);
    let mut certificates = HashMap::<String, Arc<[u8]>>::new();
    let mut certificate_bytes = 0_usize;
    if let Some(definitions) = log.get("_transmogCertificates") {
        let definitions: Vec<transmog_capture::CertificateDefinition> =
            serde_json::from_value(definitions.clone())
                .map_err(|_| invalid("Invalid HAR public certificate dictionary"))?;
        for definition in definitions {
            definition
                .validate_for_capture(limits == ImportLimits::Local)
                .map_err(|_| invalid("Invalid HAR public certificate"))?;
            certificate_bytes = certificate_bytes.saturating_add(definition.der.len());
            if certificate_bytes > limits.index()
                || certificates
                    .insert(definition.sha256, definition.der.into())
                    .is_some()
            {
                return Err(invalid("Excessive or duplicate HAR certificates"));
            }
        }
    }
    let mut result = empty("har", capture_context);
    result.unbounded = limits == ImportLimits::Local;
    result.index_bytes = certificate_bytes;
    for (position, entry) in entries.iter().enumerate() {
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        let mut evidence = without_fields(entry, &["request", "response"]);
        evidence["request"] =
            without_fields(&entry["request"], &["postData", "_transmogBodyBase64"]);
        evidence["response"] = without_fields(&entry["response"], &["content"]);
        charge(&mut result, &evidence)?;
        if result.index_bytes > limits.index() || result.sessions.len() >= limits.sessions() {
            return Err(invalid("Trace exceeds the viewer index limit"));
        }
        let id = ExchangeId(u128::from(prefix) << 64 | (position as u128 + 1));
        let req = &entry["request"];
        let resp = &entry["response"];
        let request_headers = headers(&req["headers"])?;
        let mut request = archive_request(string(req, "method"), string(req, "url"), vec![])?;
        if transmog_har
            && req["_transmogRequestTarget"].as_str() == Some("*")
            && request.method == "OPTIONS"
            && request.target.path == "/"
            && request.target.query.is_none()
        {
            request.target.path = "*".into();
        }
        request.headers = request_headers;
        request.source_version = version(string(req, "httpVersion"));
        let status = resp["status"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| invalid("Invalid HAR response status"))?;
        let response = (status != 0).then(|| ResponseHead {
            status,
            headers: headers(&resp["headers"]).unwrap_or_default(),
            source_version: version(string(resp, "httpVersion")),
        });
        // Validate headers even for failed requests with status 0.
        let response_headers = headers(&resp["headers"])?;
        let started = timestamp(string(entry, "startedDateTime"))
            .ok_or_else(|| invalid("Invalid HAR startedDateTime"))?;
        let duration = entry["time"]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .ok_or_else(|| invalid("Invalid HAR elapsed time"))?;
        let ended = started.checked_add(
            Duration::try_from_secs_f64(duration / 1000.0)
                .map_err(|_| invalid("HAR elapsed time exceeds its range"))?,
        );
        let mut meta = metadata(
            id,
            request.target.clone(),
            "127.0.0.1:0".parse().expect("constant endpoint"),
            ClientIdentity::default(),
            request.source_version,
            started,
        );
        if transmog_har
            && req["_transmogExtendedWebSocket"].as_bool() == Some(true)
            && request.method == "CONNECT"
            && request.source_version != HttpLegVersion::Http1
        {
            Arc::make_mut(&mut meta).websocket_requested = true;
        }
        let mut snapshot = empty_snapshot(meta, Some(request.clone()), response.clone(), ended);
        protocol(
            &mut snapshot,
            ExchangeBoundary::ClientRequest,
            string(req, "httpVersion"),
            None,
        );
        protocol(
            &mut snapshot,
            ExchangeBoundary::ClientResponse,
            string(resp, "httpVersion"),
            Some(string(resp, "statusText").into()),
        );
        if let Some(peer) = entry["serverIPAddress"].as_str() {
            snapshot.performance.transports.push(TransportObservation {
                leg: "upstream".into(),
                connection_id: string(entry, "connection").into(),
                peer: Some(peer.into()),
                ..TransportObservation::default()
            });
        }
        if let Some(saved) = entry.get("_transmogPerformance") {
            let mut performance: transmog_core::performance::PerformanceEvidence =
                serde_json::from_value(saved.clone())
                    .map_err(|_| invalid("Invalid HAR transport evidence"))?;
            if !performance.valid_for_capture(result.unbounded) {
                return Err(invalid("HAR transport evidence exceeds its limits"));
            }
            for certificate in performance
                .transports
                .iter_mut()
                .filter_map(|transport| transport.tls.as_mut())
                .flat_map(|tls| tls.server_chain.iter_mut().chain(&mut tls.client_chain))
            {
                if let Some(der) = certificates.get(&certificate.sha256) {
                    certificate.der = der.clone();
                }
            }
            snapshot.performance.merge_recorded(&performance);
        }
        if req["_transmogPreparedRequest"].as_bool() == Some(true) {
            crate::composer_response::mark_prepared_request(&mut snapshot);
        }
        if entry.get("_transmogPerformance").is_none()
            && let Some(security) = entry
                .get("_securityDetails")
                .or_else(|| resp.get("_securityDetails"))
        {
            let mut tls = transmog_core::TlsEvidence {
                server_name: Some(request.target.host.clone()),
                ..transmog_core::TlsEvidence::default()
            };
            if let Some(fields) = security.as_object() {
                for (name, value) in fields {
                    if result.unbounded || name.len() <= 252 && tls.details.len() < 64 {
                        let text = value
                            .as_str()
                            .map_or_else(|| value.to_string(), str::to_owned);
                        if result.unbounded || text.len() <= 4096 {
                            tls.details.insert(format!("HAR {name}"), text);
                        }
                    }
                }
            }
            if !tls.details.is_empty() {
                let transport = if let Some(transport) = snapshot.performance.transports.last_mut()
                {
                    transport
                } else {
                    snapshot.performance.transports.push(TransportObservation {
                        leg: "upstream".into(),
                        connection_id: string(entry, "connection").into(),
                        ..TransportObservation::default()
                    });
                    snapshot
                        .performance
                        .transports
                        .last_mut()
                        .expect("inserted transport")
                };
                transport.tls_version = security["protocol"]
                    .as_str()
                    .filter(|value| result.unbounded || value.len() <= 512)
                    .map(str::to_owned);
                transport.cipher = security["cipher"]
                    .as_str()
                    .filter(|value| result.unbounded || value.len() <= 512)
                    .map(str::to_owned);
                transport.tls = Some(tls);
            }
        }
        let mut timings = BTreeMap::new();
        for key in [
            "startedDateTime",
            "time",
            "pageref",
            "connection",
            "serverIPAddress",
            "comment",
            "cache",
        ] {
            if let Some(value) = entry.get(key) {
                timings.insert(
                    format!("HAR {key}"),
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned),
                );
            }
        }
        if let Some(fields) = entry["timings"].as_object() {
            for (key, value) in fields {
                timings.insert(
                    format!("HAR {key} (ms)"),
                    if value.as_f64() == Some(-1.0) {
                        "Unavailable".into()
                    } else {
                        value.to_string()
                    },
                );
            }
        }
        let (request_body, request_body_utf8, reconstructed_request_body) =
            if transmog_har && req["_transmogBodyUnavailable"].as_bool() == Some(true) {
                (None, false, false)
            } else if let Some(text) = req["_transmogBodyBase64"].as_str() {
                let bytes = STANDARD
                    .decode(text)
                    .map_err(|_| invalid("Invalid saved binary request body"))?;
                (Some(bytes), false, false)
            } else if let Some(text) = req["postData"]["text"].as_str() {
                // Older Transmog exports placed exact request bytes in the JSON string.
                let representation = string(req, "_transmogRequestBodyRepresentation");
                (
                    Some(text.as_bytes().to_vec()),
                    !transmog_har || !representation.is_empty(),
                    representation == "reconstructed-form",
                )
            } else if req["bodySize"].as_i64() == Some(0) {
                (Some(vec![]), false, false)
            } else if string(&req["postData"], "mimeType") == "application/x-www-form-urlencoded"
                && let Some(fields) = req["postData"]["params"].as_array()
            {
                let mut serializer = url::form_urlencoded::Serializer::new(String::new());
                for field in fields {
                    serializer.append_pair(string(field, "name"), string(field, "value"));
                }
                (Some(serializer.finish().into_bytes()), true, true)
            } else {
                (None, false, false)
            };
        // Multipart params do not contain framing bytes; retain metadata, not invented bodies.
        if req.get("postData").is_some() {
            timings.insert("HAR post data metadata".into(), serde_json::json!({"mimeType":req["postData"]["mimeType"],"params":req["postData"]["params"]}).to_string());
        }
        let request_observed = req["bodySize"]
            .as_u64()
            .unwrap_or_else(|| request_body.as_ref().map_or(0, |b| b.len() as u64));
        let mut request_body_headers = request.headers.clone();
        if request_body_utf8 {
            for name in [
                "content-type",
                "content-encoding",
                "content-length",
                "transfer-encoding",
            ] {
                request_body_headers.remove_all(name);
            }
            request_body_headers.push(normalized_har_content_type(
                string(&req["postData"], "mimeType"),
                &request.headers,
            ));
        }
        add_har_body(
            &mut result,
            &mut snapshot,
            ExchangeBoundary::ClientRequest,
            request_body_headers,
            None,
            request_body,
            request_observed,
        );
        let content = &resp["content"];
        let response_body_utf8 = content["text"].is_string()
            && (string(content, "encoding").is_empty()
                || transmog_har
                    && string(content, "_transmogResponseBodyRepresentation") == "normalized-text");
        let body = match content["text"].as_str() {
            None if transmog_har && content["_transmogBodyUnavailable"].as_bool() == Some(true) => {
                None
            }
            Some(text) if string(content, "encoding") == "base64" => Some(
                STANDARD
                    .decode(text)
                    .map_err(|_| invalid("Invalid HAR base64 response body"))?,
            ),
            Some(text) if string(content, "encoding").is_empty() => Some(text.as_bytes().to_vec()),
            Some(_) => return Err(invalid("Unsupported HAR response content encoding")),
            None if content["size"].as_u64() == Some(0)
                || req["method"] == "HEAD"
                || matches!(status, 204 | 304) =>
            {
                Some(vec![])
            }
            None => None,
        };
        let mut body_headers = response_headers;
        body_headers.remove_all("content-encoding");
        body_headers.remove_all("transfer-encoding");
        body_headers.remove_all("content-length");
        if let Some(bytes) = &body {
            body_headers.push(
                HeaderField::try_new("Content-Length", bytes.len().to_string())
                    .expect("decimal length"),
            );
        }
        if response_body_utf8 {
            let content_type =
                normalized_har_content_type(string(content, "mimeType"), &body_headers);
            body_headers.remove_all("content-type");
            body_headers.push(content_type);
        }
        let observed = resp["bodySize"]
            .as_u64()
            .unwrap_or_else(|| body.as_ref().map_or(0, |b| b.len() as u64));
        let storage_response = response.clone().map(|mut head| {
            head.headers = body_headers.clone();
            head
        });
        add_har_body(
            &mut result,
            &mut snapshot,
            ExchangeBoundary::ClientResponse,
            body_headers,
            storage_response,
            body,
            observed,
        );
        let mut saz_source = entry
            .get("_transmogSazPipeReuse")
            .filter(|reuse| transmog_har && reuse.is_object())
            .and_then(|reuse| serde_json::from_value::<super::SazSource>(reuse.clone()).ok())
            .map(|source| source.pipe_reuse_only());
        if transmog_har
            && string(req, "method") == "CONNECT"
            && let Some(blind) = entry["_transmogSazBlindConnect"].as_bool()
        {
            saz_source
                .get_or_insert_with(Default::default)
                .blind_connect = Some(blind);
        }
        if saz_source.is_some()
            && request.method == "CONNECT"
            && status == 502
            && snapshot.performance.transports.iter().any(|transport| {
                transport.leg == "upstream"
                    && transport.outcome == transmog_core::performance::TransportOutcome::DnsFailed
            })
        {
            snapshot.terminal = Some(super::saved_failure(
                snapshot.metadata.clone(),
                Some("Route"),
                Some("A DNS lookup failure was recorded while establishing the CONNECT tunnel."),
            ));
        }
        result.entries.insert(
            format!("{:032x}", id.0),
            TraceEntry {
                marker_anchor: None,
                started_authority: None,
                trace_id: trace_id.into(),
                original_id: (position + 1).to_string(),
                original_number: None,
                saz_source,
                raw_headers: None,
                timings,
                protocol_known: !string(req, "httpVersion").is_empty(),
                target_known: true,
                request_head_gaps: RequestHeadGaps::default(),
                request_body_utf8,
                response_body_utf8,
                saz_response_flattened: false,
                request_ended_before_breakpoints: false,
                breakpoint_effects: BreakpointPreviewEffects {
                    request_body_changed: reconstructed_request_body,
                    ..BreakpointPreviewEffects::default()
                },
                client_ip: None,
                diagnostics: vec![],
            },
        );
        result.sessions.push(snapshot);
        progress(position as u64 + 1, entries.len() as u64);
    }
    if result.index_bytes > limits.index() {
        return Err(invalid("Trace exceeds the viewer index limit"));
    }
    result.notes.push("HAR body text is decoded content. Original headers and wire sizes are preserved; unavailable and multipart-only body data are not reconstructed.".into());
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppConfig, Application, BodyStoreConfig, TraceImportRequest, TraceSaveOptions};
    use serde_json::json;

    #[test]
    fn netlog_waits_for_an_import_slot_before_reading_records() {
        let mut valid = tempfile::NamedTempFile::new().unwrap();
        valid.write_all(br#"{"constants":{},"events":[]}"#).unwrap();
        let staged = import_selected(
            SourceReader::new(valid.reopen().unwrap()).unwrap(),
            1,
            "staged-import",
            crate::TraceFormat::Netlog,
            SourceOptions::default(),
            &AtomicBool::default(),
            &|_, _| {},
        )
        .unwrap();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"invalid JSON").unwrap();
        let reader = SourceReader::new(file.reopen().unwrap()).unwrap();
        let canceled = AtomicBool::default();
        let (finished, done) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let cancel = &canceled;
            let worker = scope.spawn(move || {
                let result = import_selected(
                    reader,
                    1,
                    "queued-import",
                    crate::TraceFormat::Netlog,
                    SourceOptions::default(),
                    cancel,
                    &|_, _| {},
                );
                finished.send(()).unwrap();
                result.err().unwrap()
            });
            let early_result = done.recv_timeout(std::time::Duration::from_millis(150));
            canceled.store(true, Ordering::Release);
            let error = worker.join().unwrap();
            assert_eq!(
                early_result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            );
            assert_eq!(error.message, "Trace import canceled");
        });
        drop(staged);
    }

    #[test]
    fn netlog_memory_body_spool_reserves_the_validated_body_length() {
        let mut spool = BodySpool::in_capture(None).unwrap();
        for chunks in [5, 7] {
            spool.reserve_recovered_body(chunks * 768).unwrap();
            let capacity = spool.resident_bytes();
            for _ in 0..chunks {
                spool.append(&[0; 768]).unwrap();
            }
            assert_eq!(spool.resident_bytes(), capacity);
        }
        assert_eq!(spool.position().unwrap(), 12 * 768);
    }

    #[tokio::test]
    async fn netlog_imports_oversized_jsonl_records_and_keeps_following_offsets() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("oversized.jsonl");
        let payload = "x".repeat(2 * 1024 * 1024);
        let later = r#"{"type":"SOCKET_ALIVE","source":{"id":2,"type":"SOCKET"}}"#;
        std::fs::write(
            &path,
            format!(
                "\u{feff}{{\"type\":\"constants\",\"constants\":{{\"clientInfo\":{{\"name\":\"{payload}\"}}}}}}\r\n\
                 {{\"type\":\"event\",\"ev\\u0065nt\" : {{\"type\":\"SOCKET_ALIVE\",\"source\":{{\"id\":1,\"type\":\"SOCKET\"}},\"params\":{{\"details\":\"{payload}\"}}}} ,\"extra\":true}}\r\n\
                 {{\"type\":\"event\",\"event\":{later}}}\r\n\
                 {{\"type\":\"end\"}}\r\n"
            ),
        )
        .unwrap();

        let trace = import_trace(&app, path, "oversized-jsonl").await.trace;
        assert_eq!(trace.context["constants"]["clientInfo"]["name"], payload);
        assert_eq!(trace.context["partial"], false);
        let preview = app.trace_metadata_preview(&trace.id).unwrap();
        assert!(preview.context.get("constants").is_none());
        assert_eq!(preview.context["netlog"]["eventCount"], 2);
        assert!(
            preview
                .notes
                .iter()
                .any(|note| note.contains("shortened in the preview"))
        );
        assert_eq!(app.trace_metadata_previews()[0].context, preview.context);
        assert_eq!(
            app.trace_metadata(&trace.id).unwrap().context,
            trace.context
        );
        let first = app.netlog_raw_event(&trace.id, 0).unwrap();
        assert!(first.truncated);
        assert!(preview.context_truncated);
        let mut json = String::new();
        loop {
            let page = app
                .netlog_event_page(trace.id.clone(), 0, Some(json.len()), None)
                .await
                .unwrap();
            json.push_str(&page.json);
            if !page.truncated {
                break;
            }
        }
        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap()["params"]["details"],
            payload
        );
        assert!(
            app.netlog_event_page(trace.id.clone(), 0, Some(json.len() + 1), None)
                .await
                .is_err()
        );
        assert!(first.json.starts_with(r#"{"type":"SOCKET_ALIVE""#));
        assert_eq!(app.netlog_raw_event(&trace.id, 1).unwrap().json, later);
    }

    #[tokio::test]
    async fn netlog_large_source_ids_round_trip_through_the_event_query() {
        use crate::netlog_evidence::NetlogEventQuery;

        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("wide-source-ids.netlog");
        let id = "9007199254740993";
        let neighbor = 9_007_199_254_740_992_u64;
        let document = json!({"constants":{},"events":[
            {"source":{"id":neighbor,"type":"SOCKET"},"type":"SOCKET_ALIVE","time":1},
            {"source":{"id":id,"type":"SOCKET"},"type":"SOCKET_ALIVE","time":2,
             "params":{"source_dependency":{"id":neighbor,"type":"SOCKET"}}}
        ]});
        std::fs::write(&path, document.to_string()).unwrap();
        let trace = import_trace(&app, path, "wide-source-ids").await.trace;
        let connections = &trace.context["netlog"]["connections"];
        assert_eq!(connections[1]["sourceId"], id);
        let query: NetlogEventQuery = serde_json::from_value(json!({ "sourceId": id })).unwrap();
        let page = app.netlog_events(&trace.id, &query).unwrap();
        assert_eq!(page.events.len(), 1);
        let row = serde_json::to_value(&page.events[0]).unwrap();
        assert_eq!(row["sourceId"], id);
        assert_eq!(row["index"], 1);
        assert_eq!(row["dependencies"][0]["sourceId"], neighbor.to_string());
    }

    fn application(root: &std::path::Path) -> Application {
        Application::new(AppConfig {
            body_store: Some(BodyStoreConfig::product_default(root.join("cache"))),
            ..AppConfig::default()
        })
        .unwrap()
    }
    #[test]
    fn har_retains_independent_ranges_and_charges_restricted_inspections() {
        let document = har_fixture();
        let read = |limits| {
            har(
                &document,
                1,
                "fixture",
                limits,
                &AtomicBool::new(false),
                &|_, _| {},
            )
            .unwrap()
        };
        let mut local = read(ImportLimits::Local);
        let restricted = read(ImportLimits::Restricted);
        assert!(restricted.index_bytes >= local.index_bytes + 4);
        let source = local.bodies.pop().unwrap().source;
        let mut tail = source.open_at(2).unwrap();
        let mut beginning = source.open().unwrap();
        drop((source, local));
        let mut bytes = Vec::new();
        tail.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, [2, 255]);
        bytes.clear();
        beginning.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, [0, 1, 2, 255]);
    }

    fn har_fixture() -> Value {
        json!({"log":{"version":"1.2","creator":{"name":"Placeholder","version":"1"},"entries":[{"startedDateTime":"2026-01-01T00:00:00.000Z","time":6.5,"request":{"method":"GET","url":"https://placeholder.invalid:443/resource?placeholder=value","httpVersion":"HTTP/2","headers":[{"name":"X-Placeholder","value":"placeholder"}],"cookies":[],"queryString":[{"name":"placeholder","value":"value"}],"headersSize":-1,"bodySize":0},"response":{"status":200,"statusText":"","httpVersion":"HTTP/2","headers":[{"name":"Content-Encoding","value":"gzip"},{"name":"Content-Type","value":"application/octet-stream"}],"cookies":[],"headersSize":-1,"bodySize":24,"redirectURL":"","content":{"size":4,"mimeType":"application/octet-stream","encoding":"base64","text":"AAEC/w=="}},"cache":{},"timings":{"send":1,"wait":3.5,"receive":2,"dns":-1},"serverIPAddress":"192.0.2.1","connection":"placeholder"}]}})
    }
    async fn import_trace(
        application: &Application,
        path: std::path::PathBuf,
        operation: &str,
    ) -> crate::TraceImportResult {
        application
            .import_trace(
                TraceImportRequest {
                    path,
                    operation_id: operation.into(),
                    password: None,
                    max_file_bytes: u64::MAX,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap()
    }
    async fn load(application: &Application, path: std::path::PathBuf, operation: &str) -> String {
        let result = import_trace(application, path, operation).await;
        assert_eq!(result.trace.sessions, 1);
        application
            .session_service()
            .catalog()
            .project_retained(|s| format!("{:032x}", s.exchange_id.0))
            .last()
            .unwrap()
            .clone()
    }
    fn read(application: &Application, id: &str) -> Vec<u8> {
        let id = ExchangeId(u128::from_str_radix(id, 16).unwrap());
        let mut body = application
            .body_store()
            .unwrap()
            .open_complete(id, ExchangeBoundary::ClientResponse)
            .unwrap();
        let mut bytes = vec![];
        body.read_to_end(&mut bytes).unwrap();
        bytes
    }
    #[tokio::test]
    async fn browser_produced_archives_preserve_http_heads_and_response_content() {
        let archives =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/browser");
        for format in ["har", "netlog", "jsonl"] {
            let root = tempfile::tempdir().unwrap();
            let app = application(root.path());
            app.import_trace(
                TraceImportRequest {
                    path: archives.join(format!("placeholder.{format}")),
                    operation_id: format.into(),
                    password: None,
                    max_file_bytes: u64::MAX,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
            let requests = app
                .session_service()
                .catalog()
                .project_retained(Clone::clone)
                .into_iter()
                .filter(|s| s.metadata.original_target.as_target().host == "placeholder.invalid")
                .collect::<Vec<_>>();
            assert!(requests.len() >= 2);
            for request in requests {
                let head = &request.response_heads.last().unwrap().head;
                assert_eq!(head.status, 200);
                assert_eq!(
                    head.headers.values("x-placeholder").next(),
                    Some(b"placeholder".as_slice())
                );
                let target = request.metadata.original_target.as_target();
                assert_eq!(target.port, 8080);
                let expected = if target.path == "/style.css" {
                    assert_eq!(target.query.as_deref(), Some("placeholder=value"));
                    b"body { color: rgb(10, 20, 30); }".as_slice()
                } else {
                    assert_eq!(target.path, "/");
                    b"<!doctype html><link rel=\"stylesheet\" href=\"/style.css?placeholder=value\"><h1>Placeholder</h1>".as_slice()
                };
                let id = format!("{:032x}", request.exchange_id.0);
                assert_eq!(read(&app, &id), expected, "{format}: {}", target.path);
            }
        }
    }
    #[tokio::test]
    async fn chromium_jsonl_bom_interruption_and_invalid_tail_preserve_atomic_imports() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let source = include_bytes!("../tests/fixtures/browser/placeholder.jsonl");
        let path = root.path().join("browser.data");
        let mut full = vec![0xef, 0xbb, 0xbf];
        full.extend_from_slice(source);
        std::fs::write(&path, &full).unwrap();
        let request = |path: std::path::PathBuf, operation: &str| TraceImportRequest {
            path,
            password: None,
            operation_id: operation.into(),
            max_file_bytes: u64::MAX,
        };
        let complete = app
            .import_trace(request(path, "complete"), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(complete.trace.sessions, 2);
        assert!(
            complete
                .trace
                .notes
                .iter()
                .all(|note| !note.contains("no end marker"))
        );
        let end = std::str::from_utf8(source)
            .unwrap()
            .rfind("{\"type\":\"end\"}")
            .unwrap();
        let mut interrupted = vec![0xef, 0xbb, 0xbf];
        interrupted.extend_from_slice(&source[..end]);
        interrupted.extend_from_slice(b"{\"type\":\"event\",\"event\":");
        let partial = root.path().join("partial.jsonl");
        std::fs::write(&partial, interrupted).unwrap();
        let recovered = app
            .import_trace(request(partial, "interrupted"), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(recovered.trace.sessions, 2);
        assert!(
            recovered
                .trace
                .notes
                .iter()
                .any(|note| note.contains("incomplete tail"))
        );
        let retained = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .retained_count;
        let bad = root.path().join("invalid.jsonl");
        full.extend_from_slice(b"{\"type\":\"event\",\"event\":{}}\n");
        std::fs::write(&bad, full).unwrap();
        assert!(
            app.import_trace(request(bad, "invalid"), Arc::new(|_| {}))
                .await
                .is_err()
        );
        assert_eq!(
            app.query_sessions(crate::SessionQueryInput::default())
                .unwrap()
                .retained_count,
            retained
        );
        let saved = root.path().join("jsonl.tmcap");
        app.save_traffic_trace(saved.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let reopened = application(&root.path().join("reopened"));
        assert_eq!(
            reopened
                .import_trace(request(saved, "native"), Arc::new(|_| {}))
                .await
                .unwrap()
                .trace
                .sessions,
            4
        );
    }

    #[tokio::test]
    async fn clear_and_close_release_imported_sources_and_metadata() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("placeholder.har");
        std::fs::write(&path, serde_json::to_vec(&har_fixture()).unwrap()).unwrap();
        let id = load(&app, path.clone(), "clear").await;
        let cleared = app.clear_traffic().await.unwrap();
        assert_eq!(cleared.ids, vec![id.clone()]);
        assert!(cleared.undoable);
        assert_eq!(
            app.remove_traffic_entries(&cleared.ids, true)
                .await
                .unwrap(),
            vec![id.clone()]
        );
        app.discard_traffic().unwrap();
        assert!(app.traces.list().is_empty());
        assert_eq!(
            app.body_store()
                .unwrap()
                .metadata(ExchangeId(u128::from_str_radix(&id, 16).unwrap())),
            [] as [crate::StoredBodyMetadata; 0]
        );
        assert_eq!(
            app.session_service()
                .catalog()
                .project_retained(|s| s.exchange_id),
            [] as [transmog_core::intercept::ExchangeId; 0]
        );
        assert!(
            path.exists(),
            "Releasing an imported source must preserve the user's file"
        );
    }
    #[tokio::test]
    async fn har_text_retains_long_mime_tokens_without_a_content_type_header() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("long-type.har");
        let mut document = har_fixture();
        let response = &mut document["log"]["entries"][0]["response"];
        let mime = format!("text/{}", "x".repeat(70_000));
        response["headers"] = json!([]);
        response["content"] = json!({"mimeType":mime, "text":"a", "size":1});
        response["bodySize"] = 1.into();
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let verify = |viewer: &crate::Application, id: &str| {
            let detail = viewer.session_detail(id).unwrap();
            let body = detail
                .stored_bodies
                .iter()
                .find(|b| b.boundary == "client-response")
                .unwrap();
            assert_eq!(body.media_type.as_deref(), Some(mime.as_str()));
        };
        let id = load(&app, path, "long-type").await;
        verify(&app, &id);
        for (name, format) in [
            ("mime.tmcap", crate::TraceSaveFormat::Native),
            ("mime.har", crate::TraceSaveFormat::Har),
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
            let viewer = application(root.path());
            let reopened = load(&viewer, saved, name).await;
            verify(&viewer, &reopened);
        }
        assert_eq!(
            normalized_har_content_type(&format!("{mime} invalid"), &HeaderBlock::default())
                .value(),
            b"text/plain; charset=utf-8"
        );
    }

    #[tokio::test]
    async fn one_byte_preview_can_expand_from_the_first_unicode_character() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("tiny-preview.har");
        let mut document = har_fixture();
        let response = &mut document["log"]["entries"][0]["response"];
        let expected = "😊end";
        response["headers"] = json!([]);
        response["content"] =
            json!({"mimeType":"text/plain","text":expected,"size":expected.len()});
        response["bodySize"] = expected.len().into();
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let id = load(&app, path, "tiny-preview").await;
        for representation in [
            crate::BodyRepresentation::Auto,
            crate::BodyRepresentation::OriginalText,
        ] {
            let preview = app
                .inspect_body(crate::BodyInspectionRequest {
                    session_id: id.clone(),
                    boundary: "client-response".into(),
                    representation,
                    decode_content: true,
                    offset: 0,
                    max_bytes: Some(1),
                })
                .await
                .unwrap();
            assert!(preview.truncated);
            assert_eq!(preview.representation, "original-text");
            assert_eq!(preview.display_bytes, 0);
            assert_eq!(preview.next_offset, None);
        }
        let page = app
            .capture_body_page(id, "client-response".into(), false, 0)
            .await
            .unwrap();
        assert_eq!(page.text, expected);
    }

    #[tokio::test]
    async fn retained_text_pages_keep_unicode_across_the_range_boundary() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("text.har");
        let mut document = har_fixture();
        let response = &mut document["log"]["entries"][0]["response"];
        let expected = format!(
            "\"{}😊end\"",
            "a".repeat(crate::traces::TEXT_PAGE_BYTES - 2)
        );
        response["headers"] = json!([]);
        response["content"] =
            json!({"mimeType":"application/json","text":expected,"size":expected.len()});
        response["bodySize"] = expected.len().into();
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let id = load(&app, path, "text").await;
        for representation in [
            crate::BodyRepresentation::Auto,
            crate::BodyRepresentation::Formatted,
            crate::BodyRepresentation::OriginalText,
        ] {
            let preview = app
                .inspect_body(crate::BodyInspectionRequest {
                    session_id: id.clone(),
                    boundary: "client-response".into(),
                    representation,
                    decode_content: true,
                    offset: 0,
                    max_bytes: Some(crate::traces::TEXT_PAGE_BYTES),
                })
                .await
                .unwrap();
            assert!(preview.truncated);
            assert_eq!(preview.representation, "original-text");
            assert_eq!(
                preview.display,
                &expected[..crate::traces::TEXT_PAGE_BYTES - 1]
            );
        }
        let first = app
            .capture_body_page(id.clone(), "client-response".into(), false, 0)
            .await
            .unwrap();
        assert!(first.truncated);
        let second = app
            .capture_body_page(
                id,
                "client-response".into(),
                false,
                first.next_offset.unwrap(),
            )
            .await
            .unwrap();
        assert!(!second.truncated);
        assert_eq!(first.text + &second.text, expected);
    }

    #[tokio::test]
    async fn large_har_fields_survive_native_and_extended_saz_reopening() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("large.har");
        let mut document = har_fixture();
        let mut nested = serde_json::json!(0);
        for _ in 0..125 {
            nested = Value::Array(vec![nested]);
        }
        document["log"]["_custom"] = nested.clone();
        let entry = &mut document["log"]["entries"][0];
        let url = format!(
            "https://{}.invalid/{}?q=1",
            "a".repeat(70_000),
            "x".repeat(70_000)
        );
        let method = "M".repeat(70_000);
        entry["request"]["method"] = method.clone().into();
        let issuer = "recorded issuer".repeat(400);
        let cipher = "cipher".repeat(100);
        let long_key = "property".repeat(40);
        let mut security = json!({"protocol": "TLS 1.3", "cipher": cipher, "issuer": issuer});
        for n in 0..70 {
            security[format!("{long_key}{n}")] = "recorded".into();
        }
        entry["_securityDetails"] = security;
        entry["request"]["url"] = url.clone().into();
        entry["comment"] = "large".repeat(4000).into();
        entry["connection"] = "connection".repeat(100).into();
        entry["response"]["httpVersion"] = "HTTP/1.1".into();
        entry["response"]["statusText"] = "Recorded reason".repeat(100).into();
        entry["response"]["content"]["mimeType"] =
            format!("application/{}", "x".repeat(18000)).into();
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        load(&app, path, "large").await;
        for (name, format) in [
            ("native.tmcap", crate::TraceSaveFormat::Native),
            ("extended.saz", crate::TraceSaveFormat::SazExtended),
        ] {
            let saved = root.path().join(name);
            app.save_traffic_trace(
                saved.clone(),
                TraceSaveOptions {
                    format,
                    ..TraceSaveOptions::default()
                },
            )
            .await
            .unwrap();
            let reopened = application(root.path());
            let id = load(&reopened, saved, name).await;
            assert_eq!(reopened.copy_message_url(&id, "original").unwrap(), url);
            let detail = reopened.session_detail(&id).unwrap();
            let transport = detail
                .performance
                .transports
                .iter()
                .find(|t| t.tls.is_some())
                .unwrap();
            let facts = &transport.tls.as_ref().unwrap().details;
            assert_eq!(facts["HAR issuer"], issuer);
            assert_eq!(facts[&format!("HAR {long_key}69")], "recorded");
            assert_eq!(transport.cipher.as_ref(), Some(&cipher));
            reopened.inspect_certificates(&id).unwrap();
            let head = &detail.requests[0];
            assert!(head.method_truncated && head.target_truncated);
            assert_eq!(
                reopened
                    .capture_method_page(&id, &head.boundary, 0)
                    .unwrap()
                    .text,
                method
            );
            assert_eq!(
                reopened
                    .capture_url_page(&id, &head.boundary, 0)
                    .unwrap()
                    .text,
                url
            );
            let trace_id = reopened.traces.entry(&id).unwrap().trace_id;
            assert_eq!(
                reopened.trace_metadata(&trace_id).unwrap().context["_custom"],
                nested
            );
            assert_eq!(read(&reopened, &id), [0, 1, 2, 255]);
        }
    }

    #[tokio::test]
    async fn compliant_har_preserves_decoded_binary_heads_and_foreign_timers_across_saves() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("placeholder.data");
        std::fs::write(&path, serde_json::to_vec(&har_fixture()).unwrap()).unwrap();
        let id = load(&app, path, "har").await;
        assert_eq!(read(&app, &id), [0, 1, 2, 255]);
        Box::pin(
            app.prepare_response_file(&id, "client-response")
                .unwrap()
                .write_to(&root.path().join("placeholder.bin"), u64::MAX),
        )
        .await
        .unwrap();
        let detail = app.session_detail(&id).unwrap();
        assert!(
            detail.responses[0]
                .headers
                .iter()
                .any(|h| h.name == "Content-Encoding" && h.value == "gzip")
        );
        assert_eq!(detail.saved_evidence["HAR dns (ms)"], "Unavailable");
        let native = root.path().join("placeholder.tmcap");
        app.save_traffic_trace(native.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let reopened = application(root.path());
        let saved = load(&reopened, native.clone(), "native").await;
        assert_eq!(read(&reopened, &saved), [0, 1, 2, 255]);
        let saz = root.path().join("placeholder.saz");
        app.export_capture(crate::ExportRequest {
            source_password: None,
            password: None,
            redact_sensitive_headers: false,
            source: native,
            destination: saz.clone(),
            format: crate::ExportFormat::SazExtended,
            max_source_bytes: u64::MAX,
        })
        .await
        .unwrap();
        let converted = application(root.path());
        let converted_id = load(&converted, saz, "converted").await;
        let output = root.path().join("converted.bin");
        Box::pin(
            converted
                .prepare_response_file(&converted_id, "client-response")
                .unwrap()
                .write_to(&output, u64::MAX),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(output).unwrap(), [0, 1, 2, 255]);
        let har = root.path().join("placeholder.har");
        app.save_traffic_trace(
            har.clone(),
            TraceSaveOptions {
                format: crate::TraceSaveFormat::Har,
                ..TraceSaveOptions::default()
            },
        )
        .await
        .unwrap();
        let exported: Value = serde_json::from_slice(&std::fs::read(&har).unwrap()).unwrap();
        assert_eq!(exported["log"]["entries"][0]["time"], 6.5);
        assert_eq!(
            exported["log"]["entries"][0]["response"]["content"]["text"],
            "AAEC/w=="
        );
        let reimported = application(root.path());
        let id = load(&reimported, har, "har-again").await;
        assert_eq!(read(&reimported, &id), [0, 1, 2, 255]);
    }
    #[tokio::test]
    async fn netlog_numeric_constants_map_http_heads_errors_and_original_clock() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("placeholder.data");
        let log = json!({"constants":{"logSourceType":{"URL_REQUEST":1},"logEventTypes":{"URL_REQUEST_START_JOB":1,"HTTP_TRANSACTION_SEND_REQUEST_HEADERS":2,"HTTP_TRANSACTION_READ_RESPONSE_HEADERS":3,"URL_REQUEST_JOB_BYTES_READ":4},"logEventPhase":{"PHASE_NONE":0,"PHASE_BEGIN":1,"PHASE_END":2},"timeTickOffset":"1767225600000"},"events":[{"source":{"id":1,"type":1},"type":1,"phase":1,"time":"100","params":{"url":"https://placeholder.invalid/resource","method":"GET"}},{"source":{"id":1,"type":1},"type":2,"phase":0,"time":"101","params":{"line":"GET /resource HTTP/1.1","headers":["X-Placeholder: placeholder"]}},{"source":{"id":1,"type":1},"type":3,"phase":0,"time":"102","params":{"headers":["HTTP/1.1 200 Placeholder","Content-Type: text/plain"]}},{"source":{"id":1,"type":1},"type":4,"phase":0,"time":"104","params":{"byte_count":4}}]});
        std::fs::write(&path, serde_json::to_vec(&log).unwrap()).unwrap();
        let id = load(&app, path, "netlog").await;
        let detail = app.session_detail(&id).unwrap();
        assert_eq!(detail.requests[0].method.as_deref(), Some("GET"));
        assert_eq!(detail.responses[0].status, Some(200));
        assert_eq!(
            detail.performance.points,
            [] as [transmog_core::performance::TimingPoint; 0]
        );
        assert_eq!(detail.saved_evidence["NetLog elapsed (ms)"], "4");
        assert_eq!(detail.bodies[1].observed_bytes, 4);
    }

    #[tokio::test]
    async fn netlog_multiplexed_responses_use_the_matching_outbound_protocol() {
        const HTTP1_SEND: &str = "HTTP_TRANSACTION_SEND_REQUEST_HEADERS";
        const HTTP2_SEND: &str = "HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS";
        const QUIC_SEND: &str = "HTTP_TRANSACTION_QUIC_SEND_REQUEST_HEADERS";
        let cases: [(&str, &[&str], &str); 5] = [
            ("/h2", &[HTTP2_SEND], "HTTP/2"),
            ("/h3", &[QUIC_SEND], "HTTP/3"),
            ("/fallback", &[HTTP2_SEND, HTTP1_SEND], "HTTP/1.1"),
            (
                "/retried",
                &[QUIC_SEND, "HTTP_TRANSACTION_RESTART_AFTER_ERROR"],
                "HTTP/1.1",
            ),
            ("/no-matching-send", &[], "HTTP/1.1"),
        ];
        let mut events = Vec::new();
        for (index, &(path, before_response, _)) in cases.iter().enumerate() {
            let mut add = |kind: &str, phase: &str, params: Value| {
                events.push(json!({
                    "source":{"id":index + 1,"type":"URL_REQUEST"},
                    "type":kind,"phase":phase,"time":events.len() + 1,"params":params,
                }));
            };
            add(
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                json!({"url":format!("https://example.invalid{path}"),"method":"GET"}),
            );
            for &kind in before_response {
                let params = match kind {
                    HTTP1_SEND => json!({"line":format!("GET {path} HTTP/1.1"),"headers":[]}),
                    HTTP2_SEND => json!({"headers":[":method: GET"]}),
                    QUIC_SEND => json!({"headers":[":method: GET"],"quic_stream_id":0}),
                    _ => json!({"net_error":-101}),
                };
                add(kind, "PHASE_NONE", params);
            }
            add(
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "PHASE_NONE",
                json!({"headers":["HTTP/1.1 204","X-Test: original"]}),
            );
            if before_response.is_empty() {
                add(
                    HTTP2_SEND,
                    "PHASE_NONE",
                    json!({"headers":[":method: GET"]}),
                );
            }
            add("REQUEST_ALIVE", "PHASE_END", Value::Null);
        }
        let original = events[2].to_string();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("response-protocols.netlog");
        std::fs::write(&path, json!({"constants":{},"events":events}).to_string()).unwrap();
        let app = application(root.path());
        let trace = import_trace(&app, path, "response-protocols").await.trace;
        assert_eq!(app.netlog_raw_event(&trace.id, 2).unwrap().json, original);

        let copy = root.path().join("response-protocols.tmcap");
        app.save_traffic_trace(copy.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let reopened = application(&root.path().join("reopened"));
        import_trace(&reopened, copy, "response-protocols-copy").await;
        for app in [&app, &reopened] {
            let rows = app
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap()
                .sessions;
            assert_eq!(rows.len(), cases.len());
            for (path, _, protocol) in cases {
                let row = rows.iter().find(|row| row.path == path).unwrap();
                let detail = app.session_detail(&row.id).unwrap();
                assert_eq!(detail.responses[0].status, Some(204), "{path}");
                assert_eq!(detail.responses[0].protocol, protocol, "{path}");
            }
        }
    }

    #[tokio::test]
    async fn netlog_discarded_response_does_not_hide_the_retry_failure() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("failed-retry.netlog");
        let log = json!({"constants":{},"events":[
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":1,"params":{"url":"https://example.invalid/retried","method":"GET"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS","time":2,"params":{"headers":[":method: GET"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":3,"params":{"headers":["HTTP/1.1 421 Misdirected Request"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_RESTART_MISDIRECTED_REQUEST","time":4},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_STREAM_REQUEST_STARTED_JOB","time":5,"params":{"source_dependency":{"id":2,"type":"HTTP_STREAM_JOB"}}},
            {"source":{"id":2,"type":"HTTP_STREAM_JOB"},"type":"SOCKET_POOL_BOUND_TO_SOCKET","time":6,"params":{"source_dependency":{"id":3,"type":"SOCKET"}}},
            {"source":{"id":3,"type":"SOCKET"},"type":"SSL_CONNECT","phase":"PHASE_END","time":7,"params":{"net_error":-107}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"FAILED","time":8,"params":{"net_error":-107}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":9}
        ]});
        std::fs::write(&path, log.to_string()).unwrap();
        let trace = import_trace(&app, path, "failed-retry").await.trace;
        let rows = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions;
        assert_eq!(rows[0].status, None);
        assert_eq!(rows[0].protocol, "Unavailable");
        let context = app
            .load_netlog_request_context(trace.id.clone(), "1:1".into(), rows[0].id.clone(), None)
            .await
            .unwrap();
        let outcome = context.outcome.unwrap();
        assert_eq!(outcome.title, "The browser recorded a request failure.");
        assert_eq!(outcome.records, [7]);
        assert!(context.connections.iter().any(|finding| {
            finding.title == "Request retried after HTTP 421" && finding.records == [3]
        }));
        assert!(
            context.connections.iter().any(|finding| {
                finding.title == "TLS handshake failed" && finding.records == [6]
            })
        );
        let original: Value =
            serde_json::from_str(&app.netlog_raw_event(&trace.id, 2).unwrap().json).unwrap();
        assert_eq!(original, log["events"][2]);
    }

    #[tokio::test]
    async fn netlog_quic_distinguishes_wire_version_and_certificate_outcomes() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("quic-evidence.netlog");
        let leaf = include_str!("../tests/fixtures/certificates/leaf.pem");
        let log = json!({"constants":{},"events":[
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":1,"params":{"url":"https://example.invalid/quic","method":"GET"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_STREAM_REQUEST_STARTED_JOB","time":2,"params":{"source_dependency":{"id":10,"type":"HTTP_STREAM_JOB"}}},
            {"source":{"id":10,"type":"HTTP_STREAM_JOB"},"type":"BOUND","time":3,"params":{"source_dependency":{"id":21,"type":"QUIC_SESSION"}}},
            {"source":{"id":21,"type":"QUIC_SESSION"},"type":"QUIC_SESSION_CERTIFICATE_VERIFY_FAILED","time":4},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_STREAM_REQUEST_BOUND_TO_JOB","time":5,"params":{"source_dependency":{"id":11,"type":"HTTP_STREAM_JOB"}}},
            {"source":{"id":11,"type":"HTTP_STREAM_JOB"},"type":"BOUND","time":6,"params":{"source_dependency":{"id":22,"type":"QUIC_SESSION"}}},
            {"source":{"id":22,"type":"QUIC_SESSION"},"type":"QUIC_SESSION_VERSION_NEGOTIATED","time":7,"params":{"version":"RFCv1"}},
            {"source":{"id":22,"type":"QUIC_SESSION"},"type":"CERT_VERIFY_PROC","phase":"PHASE_END","time":7.5,"params":{"net_error":-202,"verified_cert":{"certificates":[leaf]}}},
            {"source":{"id":22,"type":"QUIC_SESSION"},"type":"QUIC_SESSION_CERTIFICATE_VERIFIED","time":8},
            {"source":{"id":22,"type":"QUIC_SESSION"},"type":"QUIC_SESSION_CRYPTO_HANDSHAKE_COMPLETE","time":9},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_QUIC_SEND_REQUEST_HEADERS","time":10,"params":{"headers":[":method: GET"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":11,"params":{"headers":["HTTP/1.1 200 OK"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":12}
        ]});
        std::fs::write(&path, log.to_string()).unwrap();
        let trace = import_trace(&app, path, "quic-evidence").await.trace;
        let rows = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions;
        let context = app
            .load_netlog_request_context(trace.id, "1:1".into(), rows[0].id.clone(), None)
            .await
            .unwrap();
        for (title, record) in [
            ("QUIC certificate verification failed", 3),
            ("QUIC certificate verified", 8),
        ] {
            assert!(
                context
                    .certificates
                    .iter()
                    .any(|finding| { finding.title == title && finding.records == [record] })
            );
        }
        assert!(context.connections.iter().any(|finding| {
            finding.title == "QUIC version negotiated"
                && finding.detail.contains("QUIC version RFCv1")
                && finding.records == [6]
        }));
        let detail = app.session_detail(&rows[0].id).unwrap();
        assert_eq!(detail.responses[0].protocol, "HTTP/3");
        let [failed, established] = detail.performance.transports.as_slice() else {
            panic!("expected two QUIC session observations");
        };
        assert_eq!(failed.connection_id, "21");
        assert_eq!(
            failed.outcome,
            transmog_core::performance::TransportOutcome::TlsFailed
        );
        assert_eq!(established.connection_id, "22");
        assert_eq!(
            established.outcome,
            transmog_core::performance::TransportOutcome::Connected
        );
        assert_eq!(established.tls_version, None);
        assert!(matches!(
            established.tls.as_ref().unwrap().verification,
            Some(transmog_core::VerificationResult::Rejected {
                error_code: -202,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn netlog_interrupted_log_keeps_the_recorded_response_read_failure() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("read-failed.netlog");
        std::fs::write(
            &path,
            r#"{"constants":{"timeTickOffset":"1767225600000"},"events":[
                {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":100,"params":{"url":"https://example.invalid/download","method":"GET"}},
                {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","phase":"PHASE_NONE","time":102,"params":{"headers":["HTTP/1.1 200 OK","Content-Length: 10"]}},
                {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_JOB_FILTERED_BYTES_READ","phase":"PHASE_NONE","time":105,"params":{"byte_count":3,"bytes":"YWJj"}},
                {"source":{"id":1,"type":"URL_REQUEST"},"type":"FAILED","phase":"PHASE_NONE","time":107,"params":{"net_error":-354}},
                {"#,
        )
        .unwrap();
        let id = load(&app, path, "read-failed").await;
        let detail = app.session_detail(&id).unwrap();
        assert_eq!(detail.terminal_state, "failed");
        assert_eq!(detail.responses[0].status, Some(200));
        assert_eq!(detail.saved_evidence["NetLog network error"], "-354");
        assert_eq!(detail.saved_evidence["NetLog elapsed (ms)"], "7");
        let trace = app.trace_metadata_list().pop().unwrap();
        assert_eq!(trace.context["partial"], true);
        let context = app
            .load_netlog_request_context(trace.id, "1:1".into(), id, None)
            .await
            .unwrap();
        let outcome = context.outcome.unwrap();
        assert_eq!(outcome.title, "The browser recorded a request failure.");
        assert_eq!(outcome.records, [3]);
        assert_eq!(context.observations["outcome"]["networkError"], -354);
    }

    #[tokio::test]
    async fn netlog_capture_started_mid_response_does_not_publish_the_suffix() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("active-requests.netlog");
        let document = json!({"constants":{},"events":[
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_BEGIN","time":100,"params":{"url":"https://example.invalid/mid-response","is_pending":true}},
            {"source":{"id":2,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_BEGIN","time":101,"params":{"url":"https://example.invalid/before-response","is_pending":true}},
            {"source":{"id":2,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":102,"params":{"headers":["HTTP/1.1 200 OK","Content-Length: 5"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_JOB_FILTERED_BYTES_READ","time":103,"params":{"byte_count":5,"bytes":"d29ybGQ="}},
            {"source":{"id":2,"type":"URL_REQUEST"},"type":"URL_REQUEST_JOB_FILTERED_BYTES_READ","time":104,"params":{"byte_count":5,"bytes":"aGVsbG8="}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":105},
            {"source":{"id":2,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":106}
        ]});
        std::fs::write(&path, document.to_string()).unwrap();
        let trace = import_trace(&app, path, "active-requests").await.trace;
        assert_eq!(trace.sessions, 2);
        assert_eq!(
            trace.context["netlog"]["captureStartMs"].as_f64(),
            Some(102.0)
        );
        assert_eq!(trace.context["netlog"]["earlierEventCount"], 2);
        let sessions = app
            .session_service()
            .catalog()
            .project_retained(Clone::clone);
        assert!(sessions[0].bodies.iter().any(|body| {
            body.boundary == ExchangeBoundary::ClientResponse
                && body.observed_bytes == 5
                && body.truncated
        }));
        let bodies = app.body_store().unwrap();
        assert!(
            bodies
                .open_complete(sessions[0].exchange_id, ExchangeBoundary::ClientResponse)
                .is_err()
        );
        assert!(
            bodies
                .open_complete(sessions[1].exchange_id, ExchangeBoundary::ClientResponse)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn netlog_cancelled_response_prefix_stays_incomplete_in_a_saved_copy() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("read-cancelled.netlog");
        let document = json!({"constants":{"timeTickOffset":"1767225600000"},"events":[
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":100,"params":{"url":"https://example.invalid/start","method":"GET"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","phase":"PHASE_NONE","time":102,"params":{"headers":["HTTP/1.1 302 Found","Location: /download"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_REDIRECTED","phase":"PHASE_NONE","time":103,"params":{"location":"https://example.invalid/download"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":104,"params":{"url":"https://example.invalid/download","method":"GET"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","phase":"PHASE_NONE","time":106,"params":{"headers":["HTTP/1.1 200 OK","Content-Length: 10"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_JOB_FILTERED_BYTES_READ","phase":"PHASE_NONE","time":108,"params":{"byte_count":3,"bytes":"YWJj"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"CANCELLED","phase":"PHASE_NONE","time":109},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":110}
        ]});
        std::fs::write(&path, document.to_string()).unwrap();
        let trace = import_trace(&app, path, "read-cancelled").await.trace;
        assert_eq!(trace.sessions, 2);
        let rows = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions;
        let cancelled = rows.iter().find(|row| row.path == "/download").unwrap();
        let context = app
            .load_netlog_request_context(trace.id, "1:2".into(), cancelled.id.clone(), None)
            .await
            .unwrap();
        let outcome = context.outcome.unwrap();
        assert_eq!(outcome.title, "The browser canceled the request.");
        assert_eq!(outcome.records, [6]);

        let copy = root.path().join("read-cancelled.tmcap");
        app.save_traffic_trace(copy.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let restored = application(root.path());
        assert_eq!(
            import_trace(&restored, copy, "read-cancelled-copy")
                .await
                .trace
                .sessions,
            2
        );
        for app in [&app, &restored] {
            let source = app
                .trace_metadata_list()
                .into_iter()
                .find(|source| source.context["netlog"].is_object())
                .unwrap();
            let requests = &source.context["netlog"]["requests"];
            assert_eq!(requests["1:1"]["outcome"]["status"], 302);
            assert!(requests["1:1"]["outcome"]["cancelled"].is_null());
            assert_eq!(requests["1:2"]["outcome"]["eventIndex"], 6);
            assert_eq!(requests["1:2"]["outcome"]["cancelled"], true);
            assert!(requests["1:2"]["outcome"]["networkError"].is_null());

            let requests = app
                .session_service()
                .catalog()
                .project_retained(Clone::clone);
            let first = &requests[0];
            let second = &requests[1];
            assert_eq!(first.state(), "completed");
            assert_eq!(second.state(), "cancelled");
            assert_eq!(second.response_heads[0].head.status, 200);
            assert!(second.bodies.iter().any(|body| {
                body.boundary == ExchangeBoundary::ClientResponse
                    && body.observed_bytes == 3
                    && body.truncated
            }));
            assert!(
                app.body_store()
                    .unwrap()
                    .open_complete(second.exchange_id, ExchangeBoundary::ClientResponse)
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn netlog_retried_request_keeps_only_the_delivered_body() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("retry.netlog");
        let mut events = vec![];
        let mut push = |kind: &str, phase: &str, params: Value| {
            events.push(json!({
                "source":{"id":1,"type":"URL_REQUEST"}, "type":kind,
                "phase":phase, "time":events.len(), "params":params
            }));
        };
        push(
            "URL_REQUEST_START_JOB",
            "PHASE_BEGIN",
            json!({"url":"https://example.invalid/retry","method":"GET"}),
        );
        push("HTTP_CACHE_READ_DATA", "PHASE_END", json!({}));
        push(
            "URL_REQUEST_JOB_BYTES_READ",
            "PHASE_NONE",
            json!({"byte_count":6}),
        );
        push(
            "URL_REQUEST_JOB_FILTERED_BYTES_READ",
            "PHASE_NONE",
            json!({"byte_count":6,"bytes":"c3RhbGUh"}),
        );
        push(
            "HTTP_TRANSACTION_RESTART_AFTER_ERROR",
            "PHASE_NONE",
            json!({}),
        );
        push(
            "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
            "PHASE_NONE",
            json!({"headers":["HTTP/1.1 200 OK"]}),
        );
        push(
            "URL_REQUEST_JOB_FILTERED_BYTES_READ",
            "PHASE_NONE",
            json!({"byte_count":3,"bytes":"YWJj"}),
        );
        push("REQUEST_ALIVE", "PHASE_END", json!({}));
        std::fs::write(&path, json!({"constants":{},"events":events}).to_string()).unwrap();
        let id = load(&app, path, "retry-body").await;
        let row = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions
            .remove(0);
        assert!(!row.browser_cached);
        assert_eq!(row.response_bytes, 3);
        assert_eq!(
            app.session_detail(&id).unwrap().saved_evidence["NetLog filtered bytes"],
            "3"
        );
        assert_eq!(read(&app, &id), b"abc");
    }

    fn netlog_cache_fixture() -> Value {
        let mut events = vec![];
        for (id, name) in [
            (1, "network"),
            (2, "cache"),
            (3, "cancelled"),
            (4, "lookup"),
            (5, "unfinished"),
            (6, "revalidated"),
            (7, "multiplexed"),
        ] {
            let mut push = |kind: &str, phase: &str, params: Value| {
                events.push(json!({"source":{"id":id,"type":"URL_REQUEST"},"type":kind,"phase":phase,"time":72_000_000+events.len(),"params":params}));
            };
            push(
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                json!({"url":format!("https://example.invalid/{name}"),"method":"GET"}),
            );
            push("HTTP_CACHE_READ_INFO", "PHASE_END", json!({}));
            if id == 1 || id == 6 {
                let head = if id == 1 {
                    "HTTP/1.1 200 OK"
                } else {
                    "HTTP/1.1 304 Not Modified"
                };
                push(
                    "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                    "PHASE_NONE",
                    json!({"headers":[head]}),
                );
            }
            if id == 7 {
                push(
                    "HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS",
                    "PHASE_NONE",
                    json!({"headers":[":method: GET"]}),
                );
            }
            if id != 4 {
                push(
                    "URL_REQUEST_DELEGATE_RESPONSE_STARTED",
                    "PHASE_END",
                    json!({}),
                );
                if id != 1 {
                    push("HTTP_CACHE_READ_DATA", "PHASE_END", json!({}));
                }
                push(
                    "URL_REQUEST_JOB_FILTERED_BYTES_READ",
                    "PHASE_NONE",
                    json!({"byte_count":11}),
                );
            }
            if id == 3 {
                push("CANCELLED", "PHASE_NONE", json!({}));
            }
            if id != 5 {
                push("REQUEST_ALIVE", "PHASE_END", json!({}));
            }
        }
        json!({"constants":{"logCaptureMode":"Default","timeTickOffset":"1767225600000"},"events":events})
    }

    fn netlog_cached_redirects() -> Value {
        let mut events = vec![];
        for (id, name) in [
            (1, "followed"),
            (2, "truncated"),
            (3, "cancelled"),
            (4, "mismatch"),
            (5, "sent"),
            (6, "miss"),
        ] {
            let mut push = |kind: &str, phase: &str, params: Value| {
                events.push(json!({"source":{"id":id,"type":"URL_REQUEST"},"type":kind,"phase":phase,"time":events.len(),"params":params}));
            };
            push(
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                json!({"url":format!("https://example.invalid/{name}"),"method":"GET"}),
            );
            push(
                "HTTP_CACHE_READ_INFO",
                "PHASE_END",
                if id == 6 {
                    json!({"net_error":-2})
                } else {
                    json!({})
                },
            );
            if id == 5 {
                push("HTTP_TRANSACTION_SEND_REQUEST", "PHASE_BEGIN", json!({}));
            }
            push(
                "URL_REQUEST_REDIRECTED",
                "PHASE_NONE",
                json!({"location":"https://example.invalid/landed"}),
            );
            if id == 3 {
                push("CANCELLED", "PHASE_NONE", json!({}));
            }
            push("URL_REQUEST_START_JOB", "PHASE_END", json!({}));
            if id != 2 {
                let url = if id == 4 {
                    "https://example.invalid/different"
                } else {
                    "https://example.invalid/landed"
                };
                push(
                    "URL_REQUEST_START_JOB",
                    "PHASE_BEGIN",
                    json!({"url":url,"method":"GET"}),
                );
                push(
                    "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                    "PHASE_NONE",
                    json!({"headers":["HTTP/1.1 200 OK"]}),
                );
                push("REQUEST_ALIVE", "PHASE_END", json!({}));
            }
        }
        json!({"constants":{"timeTickOffset":"1767225600000"},"events":events})
    }

    #[tokio::test]
    async fn netlog_cached_redirect_requires_a_followed_hop_and_survives_a_saved_copy() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("cached-redirect.netlog");
        std::fs::write(&path, netlog_cached_redirects().to_string()).unwrap();
        let trace = import_trace(&app, path, "redirect").await.trace;
        let rows = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions;
        let hop = rows.iter().find(|row| row.path == "/followed").unwrap();
        let outcome = app
            .load_netlog_request_context(trace.id, "1:1".into(), hop.id.clone(), None)
            .await
            .unwrap()
            .outcome
            .unwrap();
        assert_eq!(outcome.title, "The browser followed a cached redirect.");
        assert_eq!(outcome.records, [2]);
        let copy = root.path().join("cached-redirect.tmcap");
        app.save_traffic_trace(copy.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let restored = application(root.path());
        import_trace(&restored, copy, "redirect-copy").await;
        for app in [&app, &restored] {
            let rows = app
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap()
                .sessions;
            let hop = rows.iter().find(|row| row.path == "/followed").unwrap();
            assert_eq!(hop.status, None);
            assert_eq!(hop.terminal, "completed");
            assert!(hop.browser_cached);
            assert_eq!(rows.iter().filter(|row| row.browser_cached).count(), 1);
            assert_eq!(
                app.session_detail(&hop.id).unwrap().saved_evidence["NetLog completion"],
                "Browser followed a cached redirect"
            );
            assert_eq!(
                rows.iter()
                    .find(|r| r.path == "/truncated")
                    .unwrap()
                    .terminal,
                "incomplete"
            );
            assert_eq!(
                rows.iter()
                    .find(|r| r.path == "/cancelled")
                    .unwrap()
                    .terminal,
                "cancelled"
            );
            assert_eq!(
                rows.iter()
                    .filter(|r| r.path == "/landed" && r.status == Some(200))
                    .count(),
                4
            );
        }
    }

    #[tokio::test]
    async fn netlog_cache_delivery_without_headers_survives_a_saved_copy() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("cache.netlog");
        std::fs::write(&path, netlog_cache_fixture().to_string()).unwrap();
        let trace = import_trace(&app, path, "cache").await.trace;
        let cache = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions
            .into_iter()
            .find(|row| row.path == "/cache")
            .unwrap();
        let outcome = app
            .load_netlog_request_context(trace.id, "2:1".into(), cache.id, None)
            .await
            .unwrap()
            .outcome
            .unwrap();
        assert!(outcome.title.contains("Served from browser cache"));
        let copy = root.path().join("cache.tmcap");
        app.save_traffic_trace(copy.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let restored = application(root.path());
        import_trace(&restored, copy, "cache-copy").await;
        // The per-request outcome and byte counts must survive independently
        // of the optional browser summary, including on a second save.
        let stripped = root.path().join("without-context.tmcap");
        restored
            .save_traffic_trace(
                stripped.clone(),
                TraceSaveOptions {
                    include_original_context: false,
                    ..TraceSaveOptions::default()
                },
            )
            .await
            .unwrap();
        let reopened = application(root.path());
        import_trace(&reopened, stripped, "without-context").await;
        for app in [&app, &restored, &reopened] {
            let rows = app
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap()
                .sessions;
            let row = |name: &str| rows.iter().find(|row| row.path == name).unwrap();
            assert_eq!(row("/network").status, Some(200));
            assert_eq!(row("/cache").status, None);
            assert_eq!(row("/cache").response_bytes, 11);
            assert_eq!(row("/cache").terminal, "completed");
            assert_eq!(row("/lookup").terminal, "completed");
            assert_eq!(row("/cancelled").terminal, "cancelled");
            assert_eq!(row("/unfinished").terminal, "incomplete");
            assert_eq!(row("/revalidated").status, Some(304));
            assert_eq!(row("/revalidated").response_bytes, 0);
            let revalidated = app.session_detail(&row("/revalidated").id).unwrap();
            assert_eq!(revalidated.saved_evidence["NetLog filtered bytes"], "11");
            assert_eq!(
                revalidated.saved_evidence["NetLog response body"],
                "No body expected"
            );
            assert!(row("/cache").browser_cached);
            let detail = app.session_detail(&row("/cache").id).unwrap();
            assert!(detail.browser_cached);
            assert_eq!(
                detail.saved_evidence["NetLog response body"],
                "Byte counts only"
            );
            assert_eq!(detail.saved_evidence["NetLog filtered bytes"], "11");
            assert_eq!(rows.iter().filter(|row| row.browser_cached).count(), 1);
        }
    }

    #[tokio::test]
    async fn netlog_delegate_cancellation_keeps_the_later_job_error() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("delegate-cancelled.netlog");
        let document = json!({"constants":{"timeTickOffset":"1767225600000"},"events":[
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":100,"params":{"url":"https://example.invalid/start","method":"HEAD"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","phase":"PHASE_NONE","time":101,"params":{"headers":["HTTP/1.1 302 Found","Location: /blocked"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_REDIRECTED","phase":"PHASE_NONE","time":102,"params":{"location":"https://example.invalid/blocked"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_END","time":103},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"NETWORK_DELEGATE_BEFORE_URL_REQUEST","phase":"PHASE_BEGIN","time":104},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":105,"params":{"url":"https://example.invalid/blocked","method":"HEAD"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","phase":"PHASE_NONE","time":106,"params":{"headers":["HTTP/1.1 200 OK"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"CANCELLED","phase":"PHASE_NONE","time":107,"params":{"source":"delegate"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_END","time":108,"params":{"net_error":-20}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":109,"params":{"net_error":-20}}
        ]});
        std::fs::write(&path, document.to_string()).unwrap();
        let trace = import_trace(&app, path, "delegate-cancelled").await.trace;
        assert_eq!(trace.sessions, 2);
        let requests = app
            .session_service()
            .catalog()
            .project_retained(Clone::clone);
        let first = &requests[0];
        let blocked = &requests[1];
        assert_eq!(first.state(), "completed");
        assert_eq!(blocked.state(), "cancelled");
        assert!(
            app.body_store()
                .unwrap()
                .open_complete(blocked.exchange_id, ExchangeBoundary::ClientResponse)
                .is_err()
        );
        let context = app
            .load_netlog_request_context(
                trace.id,
                "1:2".into(),
                format!("{:032x}", blocked.exchange_id.0),
                None,
            )
            .await
            .unwrap();
        let outcome = context.outcome.unwrap();
        assert_eq!(
            outcome.title,
            "The browser canceled the request. Chromium network error -20."
        );
        assert_eq!(outcome.records, [7, 8]);

        let copy = root.path().join("delegate-cancelled.tmcap");
        app.save_traffic_trace(copy.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let restored = application(root.path());
        import_trace(&restored, copy, "delegate-cancelled-copy").await;
        let source = restored
            .trace_metadata_list()
            .into_iter()
            .find(|source| source.context["netlog"].is_object())
            .unwrap();
        let outcomes = &source.context["netlog"]["requests"];
        assert_eq!(outcomes["1:1"]["outcome"]["status"], 302);
        assert!(outcomes["1:1"]["outcome"]["networkError"].is_null());
        assert_eq!(outcomes["1:2"]["outcome"]["cancelled"], true);
        assert_eq!(outcomes["1:2"]["outcome"]["eventIndex"], 7);
        assert_eq!(outcomes["1:2"]["outcome"]["networkError"], -20);
        assert_eq!(outcomes["1:2"]["outcome"]["networkErrorEventIndex"], 8);
    }

    #[tokio::test]
    async fn netlog_missing_times_preserve_heads_and_remain_unavailable_in_copies() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("untimed.netlog");
        std::fs::write(
            &path,
            r#"{"constants":{"timeTickOffset":"1767225600000"},"events":[
                {"source":{"type":"URL_REQUEST","id":1},"type":"URL_REQUEST_START_JOB","params":{"url":"https://example.invalid/missing-start"}},
                {"source":{"type":"URL_REQUEST","id":1},"type":"BOUND","time":102,"params":{"source_dependency":{"id":3}}},
                {"source":{"type":"SOCKET","id":3},"type":"TCP_CONNECT","time":102,"params":{"remote_address":"192.0.2.1:443"}},
                {"source":{"type":"URL_REQUEST","id":1},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":103,"params":{"headers":["HTTP/1.1 200 OK"]}},
                {"source":{"type":"URL_REQUEST","id":1},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":104},
                {"source":{"type":"URL_REQUEST","id":2},"type":"URL_REQUEST_START_JOB","time":105,"params":{"url":"https://example.invalid/missing-end"}},
                {"source":{"type":"URL_REQUEST","id":2},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","params":{"headers":["HTTP/1.1 204 No Content"]}},
                {"source":{"type":"URL_REQUEST","id":2},"type":"REQUEST_ALIVE","phase":"PHASE_END"}]}"#,
        )
        .unwrap();
        assert_eq!(import_trace(&app, path, "untimed").await.trace.sessions, 2);
        let copy = root.path().join("untimed.tmcap");
        app.save_traffic_trace(copy.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let restored = application(root.path());
        assert_eq!(
            import_trace(&restored, copy, "untimed-copy")
                .await
                .trace
                .sessions,
            2
        );
        for app in [&app, &restored] {
            for snapshot in app
                .session_service()
                .catalog()
                .project_retained(Clone::clone)
            {
                let id = format!("{:032x}", snapshot.exchange_id.0);
                let detail = app.session_detail(&id).unwrap();
                let connection = app.inspect_certificates(&id).unwrap();
                assert_eq!(detail.saved_evidence["NetLog elapsed (ms)"], "Unavailable");
                match snapshot.metadata.original_target.as_target().path.as_str() {
                    "/missing-start" => {
                        assert_eq!(
                            detail.saved_evidence["NetLog start (monotonic ms)"],
                            "Unavailable"
                        );
                        assert_eq!(snapshot.metadata.started_at, SystemTime::UNIX_EPOCH);
                        assert_eq!(detail.responses[0].status, Some(200));
                        assert!(
                            connection.connections[0]
                                .title
                                .starts_with("Browser → server · ")
                        );
                    }
                    "/missing-end" => {
                        assert_eq!(detail.saved_evidence["NetLog start (monotonic ms)"], "105");
                        assert_eq!(snapshot.terminal_at, None);
                        assert_eq!(detail.responses[0].status, Some(204));
                        assert!(connection.connections.is_empty());
                    }
                    other => panic!("Unexpected request {other}"),
                }
            }
        }
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "Follow one redirect chain through import and TMCap reopen"
    )]
    async fn netlog_followed_http_redirects_keep_recorded_completion_in_copies() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("redirects.netlog");
        let document = json!({"constants":{"timeTickOffset":"1767225600000"},"events":[
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","time":100,"params":{"url":"http://example.invalid/upgrade"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_FAKE_RESPONSE_HEADERS_CREATED","time":101,"params":{"headers":["HTTP/1.1 307 Internal Redirect","Location: https://example.invalid/redirect","Non-Authoritative-Reason: HSTS"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_REDIRECTED","time":102,"params":{"location":"https://example.invalid/redirect"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","time":104,"params":{"url":"https://example.invalid/redirect"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":106,"params":{"headers":["HTTP/1.1 302 Found","Location: https://example.invalid/landed"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_REDIRECTED","time":107,"params":{"location":"https://example.invalid/landed"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_SET_PRIORITY","time":108},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","time":109,"params":{"url":"https://example.invalid/landed"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":111,"params":{"headers":["HTTP/1.1 204 No Content"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":113},
            {"source":{"id":2,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","time":114,"params":{"url":"https://example.invalid/deferred"}},
            {"source":{"id":2,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":115,"params":{"headers":["HTTP/1.1 302 Found","Location: https://example.invalid/unseen"]}},
            {"source":{"id":2,"type":"URL_REQUEST"},"type":"URL_REQUEST_REDIRECTED","time":116,"params":{"location":"https://example.invalid/unseen"}}
        ]});
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert_eq!(
            import_trace(&app, path, "redirects").await.trace.sessions,
            4
        );
        let copy = root.path().join("redirects.tmcap");
        app.save_traffic_trace(copy.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let restored = application(root.path());
        assert_eq!(
            import_trace(&restored, copy, "redirects-copy")
                .await
                .trace
                .sessions,
            4
        );

        for app in [&app, &restored] {
            let source = app
                .trace_metadata_list()
                .into_iter()
                .find(|source| source.context["netlog"].is_object())
                .unwrap();
            let upgrade = &source.context["netlog"]["requests"]["1:1"]["redirects"][0];
            assert_eq!(upgrade["kind"], "browser-https-upgrade");
            assert_eq!(upgrade["status"], 307);
            let snapshots = app
                .session_service()
                .catalog()
                .project_retained(Clone::clone);
            assert_eq!(snapshots.len(), 4);
            for snapshot in snapshots {
                let id = format!("{:032x}", snapshot.exchange_id.0);
                let detail = app.session_detail(&id).unwrap();
                let (path, status, elapsed, end_tick) =
                    match snapshot.metadata.original_target.as_target().path.as_str() {
                        "/upgrade" => ("", None, "2", Some(102)),
                        "/redirect" => ("/landed", Some(302), "3", Some(107)),
                        "/landed" => ("", Some(204), "4", Some(113)),
                        "/deferred" => ("/unseen", Some(302), "2", None),
                        other => panic!("Unexpected imported path {other}"),
                    };
                assert_eq!(
                    detail.responses.first().and_then(|head| head.status),
                    status
                );
                assert_eq!(detail.saved_evidence["NetLog elapsed (ms)"], elapsed);
                assert_eq!(
                    matches!(snapshot.terminal, Some(SessionTerminal::Completed(_))),
                    end_tick.is_some() && status.is_some()
                );
                assert_eq!(
                    snapshot.terminal_at,
                    end_tick.map(|tick| {
                        SystemTime::UNIX_EPOCH
                            + std::time::Duration::from_millis(1_767_225_600_000 + tick)
                    })
                );
                if end_tick.is_some() && matches!(status, Some(302) | None) {
                    assert_eq!(
                        detail.saved_evidence["NetLog completion"],
                        "Browser followed the redirect"
                    );
                }
                if status.is_none() {
                    assert!(matches!(
                        snapshot.terminal,
                        Some(SessionTerminal::BrowserLocalRedirect)
                    ));
                    assert_eq!(snapshot.state(), "completed");
                    assert_eq!(detail.terminal_state, "completed");
                    assert_eq!(detail.terminal, "The browser followed a local redirect.");
                    let traffic = app
                        .query_sessions(crate::SessionQueryInput::default())
                        .unwrap();
                    let row = traffic.sessions.iter().find(|row| row.id == id).unwrap();
                    assert_eq!(row.terminal, "completed");
                    assert!(row.status.is_none());
                }
                if !path.is_empty() {
                    assert_eq!(
                        snapshot.response_heads[0]
                            .head
                            .headers
                            .values("location")
                            .next(),
                        Some(format!("https://example.invalid{path}").as_bytes())
                    );
                    assert!(snapshot.bodies.iter().any(|body| {
                        body.boundary == ExchangeBoundary::ClientResponse && body.truncated
                    }));
                }
            }
        }
    }

    #[tokio::test]
    async fn netlog_rejects_overflowing_body_counts_before_publishing() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("counts.netlog");
        for kind in ["UPLOAD_DATA_STREAM_READ", "URL_REQUEST_JOB_BYTES_READ"] {
            let event = |time, count| {
                json!({"source":{"id":1,"type":"URL_REQUEST"},"type":kind,
                    "time":time,"params":{"byte_count":count}})
            };
            let document = json!({"constants":{},"events":[
                {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB",
                    "time":1,"params":{"url":"https://example.invalid/"}},
                event(2,u64::MAX),
                event(3,1),
            ]});
            std::fs::write(&path, document.to_string()).unwrap();
            let error = app
                .import_trace(
                    TraceImportRequest {
                        path: path.clone(),
                        password: None,
                        operation_id: kind.into(),
                        max_file_bytes: u64::MAX,
                    },
                    Arc::new(|_| {}),
                )
                .await
                .unwrap_err();
            assert!(error.message.contains("body byte count"), "{error:?}");
            assert!(app.trace_metadata_list().is_empty());
            assert_eq!(
                app.session_service().catalog().ordered_visible_ids(),
                [] as [ExchangeId; 0]
            );
        }
    }

    #[test]
    fn netlog_transport_ignores_shared_socket_owners_and_other_requests() {
        let event = |id, source_type, kind, time, params: Value| json!({"source":{"id":id,"type":source_type},"type":kind,"time":time,"params":params});
        let link = |id| json!({"source_dependency":{"id":id}});
        for (kind, id) in [("SOCKET_IN_USE", 20), ("TEST_LINK", 2)] {
            let document = json!({"constants":{},"events":[
                event(1,"URL_REQUEST","URL_REQUEST_START_JOB",1,json!({"url":"https://example.invalid/one"})),
                event(1,"URL_REQUEST","TEST_BIND",2,link(10)),
                event(2,"URL_REQUEST","URL_REQUEST_START_JOB",3,json!({"url":"https://example.invalid/two"})),
                event(2,"URL_REQUEST","TEST_BIND",4,link(20)),
                event(20,"HTTP_STREAM_JOB","TEST_BIND",5,link(30)),
                event(10,"SOCKET","TCP_CONNECT",6,json!({"remote_address":"192.0.2.1:443"})),
                event(10,"SOCKET",kind,7,link(id)),
                event(30,"SOCKET","TCP_CONNECT",8,json!({"remote_address":"192.0.2.2:443"})),
            ]});
            let data = netlog::import_fixture(
                &document,
                1,
                "source",
                &AtomicBool::new(false),
                &|_, _| {},
                false,
            )
            .unwrap();
            assert_eq!(data.sessions.len(), 2);
            assert_eq!(
                data.sessions[0].performance.transports[0].peer.as_deref(),
                Some("192.0.2.1:443"),
                "{kind}"
            );
            assert_eq!(
                data.sessions[1].performance.transports[0].peer.as_deref(),
                Some("192.0.2.2:443"),
                "{kind}"
            );
        }
    }

    #[tokio::test]
    async fn chromium_trace_events_import_scoped_netlog_requests_without_a_wall_clock() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("placeholder.data");
        std::fs::write(
            &path,
            r#"{"traceEvents":[
                {"cat":"netlog","ph":"b","name":"URL_REQUEST_START_JOB","id2":{"local":"0x4"},"pid":1,"ts":1000,"args":{"source_type":"URL_REQUEST","params":{"url":"https://example.invalid/one","method":"GET"}}},
                {"cat":"netlog","ph":"b","name":"URL_REQUEST_START_JOB","id2":{"local":"0x4"},"pid":2,"ts":2000,"args":{"source_type":"URL_REQUEST","params":{"url":"https://example.invalid/two","method":"HEAD"}}},
                {"cat":"netlog","ph":"n","name":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","id2":{"local":"0x4"},"pid":1,"ts":2250,"args":{"params":{"headers":["HTTP/1.1 200 OK","X-Test: one"]}}},
                {"cat":"netlog","ph":"X","name":"HTTP_TRANSACTION_SEND_REQUEST_HEADERS","id2":{"local":"0x4"},"pid":2,"ts":2500,"dur":500,"args":{"params":{"headers":["X-Test: sent"]}}},
                {"cat":"netlog","ph":"n","name":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","id2":{"local":"0x4"},"pid":2,"ts":3000,"args":{"params":{"headers":["HTTP/1.1 404 Not Found","X-Test: two"]}}},
                {"cat":"netlog","ph":"e","name":"REQUEST_ALIVE","id2":{"local":"0x4"},"pid":1,"ts":4250},
                {"cat":"netlog","ph":"e","name":"REQUEST_ALIVE","id2":{"local":"0x4"},"pid":2,"ts":4750}
            ],"displayTimeUnit":"ns"}"#,
        )
        .unwrap();
        let result = app
            .import_trace(
                TraceImportRequest {
                    path,
                    password: None,
                    operation_id: "trace-events".into(),
                    max_file_bytes: u64::MAX,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        assert_eq!(result.trace.sessions, 2);
        assert_eq!(result.trace.context["fileFormat"], "traceEvents");
        assert_eq!(result.trace.context["partial"], false);
        assert_eq!(
            result.trace.context["constants"]["traceEventTimestampUnit"],
            "microseconds"
        );
        assert!(
            result.trace.context["constants"]
                .get("timeTickOffset")
                .is_none()
        );
        let snapshots = app
            .session_service()
            .catalog()
            .project_retained(Clone::clone);
        for snapshot in snapshots {
            let path = snapshot.metadata.original_target.as_target().path.as_str();
            let expected = match path {
                "/one" => (200, "3.25"),
                "/two" => (404, "2.75"),
                _ => panic!("Unexpected imported path {path}"),
            };
            let detail = app
                .session_detail(&format!("{:032x}", snapshot.exchange_id.0))
                .unwrap();
            assert_eq!(detail.responses[0].status, Some(expected.0));
            assert_eq!(detail.saved_evidence["NetLog elapsed (ms)"], expected.1);
            if path == "/two" {
                assert_eq!(
                    snapshot.request_heads[0]
                        .head
                        .headers
                        .values("x-test")
                        .next(),
                    Some(b"sent".as_slice())
                );
                assert_eq!(
                    detail.saved_evidence["NetLog HTTP_TRANSACTION_SEND_REQUEST_HEADERS (ms)"],
                    "0.5"
                );
            }
        }
    }

    #[test]
    fn netlog_request_order_uses_request_evidence_instead_of_source_ids() {
        let document = json!({"constants":{},"events":[
            {"source":{"id":2,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":"20","params":{"url":"https://example.invalid/later"}},
            {"source":{"id":90,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":"10","params":{"url":"https://example.invalid/earlier"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","params":{"url":"https://example.invalid/unknown"}}
        ]});
        let data = netlog::import_fixture(
            &document,
            1,
            "source",
            &AtomicBool::new(false),
            &|_, _| {},
            false,
        )
        .unwrap();
        assert_eq!(
            data.sessions
                .iter()
                .map(|row| row.metadata.original_target.as_target().path.as_str())
                .collect::<Vec<_>>(),
            ["/earlier", "/later", "/unknown"]
        );
        assert!(data.notes.iter().any(|note| note.contains("inferred")));
        assert!(
            data.entries
                .values()
                .all(|entry| entry.original_number.is_none())
        );
    }
    #[tokio::test]
    async fn har_security_summaries_are_visible_without_inventing_certificate_bytes() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("summary.har");
        let document = json!({"log":{"version":"1.2","entries":[{"startedDateTime":"2026-10-10T12:00:00Z","time":1,"request":{"method":"GET","url":"https://localhost/test","httpVersion":"HTTP/2","headers":[]},"response":{"status":200,"httpVersion":"HTTP/2","headers":[],"content":{"text":""}},"_securityDetails":{"protocol":"TLS 1.3","issuer":"Recorded issuer","subjectName":"localhost"}}]}});
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let id = load(&app, path, "har-security").await;
        let inspection = app.inspect_certificates(&id).unwrap();
        assert!(inspection.certificates.is_empty());
        assert!(
            inspection.connections[0]
                .diagnostic_fields
                .iter()
                .any(|field| field.label == "HAR issuer" && field.value == "Recorded issuer")
        );
        assert!(
            inspection.connections[0]
                .fields
                .iter()
                .any(|field| field.label == "TLS version" && field.value == "TLS 1.3")
        );
        assert!(
            inspection.connections[0]
                .fields
                .iter()
                .any(|field| field.label == "Recorded verification"
                    && field.value.starts_with("Not recorded"))
        );
    }

    #[tokio::test]
    async fn netlog_maps_nested_certificate_paths_client_counts_and_verification_errors() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("tls-netlog.json");
        let leaf = include_str!("../tests/fixtures/certificates/leaf.pem");
        let issuer = include_str!("../tests/fixtures/certificates/root.pem");
        let source = |id, kind| json!({"id":id,"type":kind});
        let log = json!({"constants":{"logSourceType":{"URL_REQUEST":1,"SOCKET":2,"CERT_VERIFIER_JOB":3},"logEventTypes":{"URL_REQUEST_START_JOB":1,"HTTP_TRANSACTION_SEND_REQUEST_HEADERS":2,"BOUND":3,"SSL_CERTIFICATES_RECEIVED":4,"CERT_VERIFIER_JOB":5,"SSL_CLIENT_CERT_PROVIDED":6,"SSL_HANDSHAKE_ERROR":7},"logEventPhase":{"PHASE_NONE":0,"PHASE_BEGIN":1,"PHASE_END":2}},"events":[
            {"source":source(1,1),"type":1,"phase":1,"time":"1","params":{"url":"https://localhost/test","method":"GET"}},
            {"source":source(1,1),"type":2,"phase":0,"time":"2","params":{"line":"GET /test HTTP/2","headers":["Accept: */*"]}},
            {"source":source(1,1),"type":3,"phase":0,"time":"3","params":{"source_dependency":{"id":2}}},
            {"source":source(2,2),"type":4,"phase":0,"time":"4","params":{"certificates":[leaf]}},
            {"source":source(2,2),"type":6,"phase":0,"time":"5","params":{"cert_count":1}},
            {"source":source(2,2),"type":3,"phase":0,"time":"6","params":{"source_dependency":{"id":3}}},
            {"source":source(3,3),"type":5,"phase":2,"time":"7","params":{"net_error":-202,"cert_status":4,"verified_cert":{"certificates":[leaf,issuer]}}},
            {"source":source(2,2),"type":7,"phase":0,"time":"8","params":{"net_error":-202,"ssl_lib_error":123}}
        ]});
        std::fs::write(&path, serde_json::to_vec(&log).unwrap()).unwrap();
        let id = load(&app, path, "netlog-tls").await;
        let view = app.inspect_certificates(&id).unwrap();
        assert_eq!(view.certificates.len(), 2);
        let connection = &view.connections[0];
        assert!(connection.title.starts_with("Browser → server · "));
        assert_eq!(connection.server_chain.len(), 2);
        assert_eq!(connection.client_chain, [] as [std::string::String; 0]);
        assert!(
            connection
                .diagnostic_fields
                .iter()
                .any(|field| field.label == "Chromium client certificate count"
                    && field.value == "1")
        );
        assert!(
            connection
                .fields
                .iter()
                .any(|field| field.value.contains("Rejected (code -202"))
        );
        assert!(
            connection
                .errors
                .iter()
                .any(|error| error.contains("SSL_HANDSHAKE_ERROR"))
        );
        assert!(
            view.certificates
                .iter()
                .all(|certificate| !certificate.der_base64.is_empty())
        );
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Keep related socket leases in event order"
    )]
    fn tls_read_socket_lease_log() -> Value {
        let event = |id, source, kind, phase, time, params| {
            json!({
                "source": {"id": id, "type": source}, "type": kind,
                "phase": phase, "time": time, "params": params,
            })
        };
        let socket = |kind, phase, time, params| event(26, "SOCKET", kind, phase, time, params);
        let dependency = |id, kind| json!({"source_dependency": {"id": id, "type": kind}});
        let checkout = |job, id, source, time| {
            event(
                job,
                "HTTP_STREAM_JOB",
                "SOCKET_POOL_BOUND_TO_SOCKET",
                "PHASE_NONE",
                time,
                dependency(id, source),
            )
        };
        let take = |job, id, source, time| {
            event(
                id,
                source,
                "SOCKET_IN_USE",
                "PHASE_BEGIN",
                time,
                dependency(job, "HTTP_STREAM_JOB"),
            )
        };
        let release =
            |id, source, time| event(id, source, "SOCKET_IN_USE", "PHASE_END", time, json!({}));
        let tls_version = |id, source, time, version| {
            event(
                id,
                source,
                "SSL_CONNECT",
                "PHASE_END",
                time,
                json!({"version": version}),
            )
        };
        let read_error = |id, source, time, net_error, ssl_lib_error| {
            event(
                id,
                source,
                "SSL_READ_ERROR",
                "PHASE_NONE",
                time,
                json!({"net_error": net_error, "ssl_lib_error": ssl_lib_error}),
            )
        };
        let start = |id, time, path| {
            event(
                id,
                "URL_REQUEST",
                "URL_REQUEST_START_JOB",
                "PHASE_BEGIN",
                time,
                json!({"url": format!("https://example.invalid/{path}"), "method": "GET"}),
            )
        };
        let bind = |id, job, time| {
            event(
                id,
                "URL_REQUEST",
                "HTTP_STREAM_REQUEST_BOUND_TO_JOB",
                "PHASE_NONE",
                time,
                dependency(job, "HTTP_STREAM_JOB"),
            )
        };
        let send = |id, time, path| {
            event(
                id,
                "URL_REQUEST",
                "HTTP_TRANSACTION_SEND_REQUEST_HEADERS",
                "PHASE_NONE",
                time,
                json!({"line": format!("GET /{path} HTTP/1.1"), "headers": []}),
            )
        };
        let headers = |id, time| {
            event(
                id,
                "URL_REQUEST",
                "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
                "PHASE_NONE",
                time,
                json!({"headers": ["HTTP/1.1 200 OK"]}),
            )
        };
        let fail = |id, time| {
            event(
                id,
                "URL_REQUEST",
                "REQUEST_ALIVE",
                "PHASE_END",
                time,
                json!({"net_error": -107}),
            )
        };
        json!({"constants": {}, "events": [
            start(1, 1, "first"),
            socket("SSL_CONNECT", "PHASE_END", 2, json!({"version": "TLS 1.3", "cipher_suite":4865, "key_exchange_group":4588, "is_resumed":false})),
            event(21, "HTTP_STREAM_JOB", "SOCKET_POOL_BOUND_TO_SOCKET", "PHASE_NONE", 3,
                dependency(26, "SOCKET")),
            socket("SOCKET_IN_USE", "PHASE_BEGIN", 4, dependency(21, "HTTP_STREAM_JOB")),
            bind(1, 21, 5),
            send(1, 5, "first"),
            headers(1, 6),
            socket("SSL_READ_ERROR", "PHASE_NONE", 7, json!({"net_error": -104, "ssl_lib_error": 111})),
            socket("SOCKET_IN_USE", "PHASE_END", 8, json!({})),
            start(2, 9, "second"),
            event(22, "HTTP_STREAM_JOB", "SOCKET_POOL_BOUND_TO_SOCKET", "PHASE_NONE", 10,
                dependency(26, "SOCKET")),
            socket("SOCKET_IN_USE", "PHASE_BEGIN", 11, dependency(22, "HTTP_STREAM_JOB")),
            bind(2, 22, 12),
            send(2, 12, "second"),
            headers(2, 13),
            socket("SSL_READ_ERROR", "PHASE_NONE", 14, json!({"net_error": -107, "ssl_lib_error": 222})),
            socket("SOCKET_IN_USE", "PHASE_END", 15, json!({})),
            fail(1, 16),
            fail(2, 17),

            // Chromium retries a reused connection whose first read resets before headers.
            start(3, 20, "retried"),
            tls_version(36, "SOCKET", 18, "TLS 1.2"),
            checkout(31, 36, "SOCKET", 21),
            take(31, 36, "SOCKET", 21),
            bind(3, 31, 22),
            send(3, 22, "retried"),
            read_error(36, "SOCKET", 23, -101, 333),
            release(36, "SOCKET", 23),
            tls_version(37, "SOCKET", 24, "TLS 1.3"),
            checkout(32, 37, "SOCKET", 25),
            take(32, 37, "SOCKET", 25),
            bind(3, 32, 26),
            send(3, 26, "retried"),
            headers(3, 27),
            read_error(37, "SOCKET", 28, -107, 444),
            release(37, "SOCKET", 28),
            fail(3, 29),

            // The origin speaks HTTP/1.1 inside an HTTP/2 proxy tunnel.
            start(4, 30, "proxied"),
            tls_version(47, "SOCKET", 31, "TLS 1.2"),
            event(46, "HTTP2_SESSION", "HTTP2_SESSION_INITIALIZED", "PHASE_NONE", 32,
                dependency(47, "SOCKET")),
            event(44, "HTTP_PROXY_CONNECT_JOB", "HTTP2_SESSION_POOL_FOUND_EXISTING_SESSION",
                "PHASE_NONE", 33, dependency(46, "HTTP2_SESSION")),
            event(45, "PROXY_CLIENT_SOCKET", "SOCKET_ALIVE", "PHASE_BEGIN", 34,
                dependency(44, "HTTP_PROXY_CONNECT_JOB")),
            tls_version(45, "PROXY_CLIENT_SOCKET", 35, "TLS 1.3"),
            checkout(41, 45, "PROXY_CLIENT_SOCKET", 36),
            take(41, 45, "PROXY_CLIENT_SOCKET", 36),
            bind(4, 41, 37),
            send(4, 37, "proxied"),
            headers(4, 38),
            read_error(45, "PROXY_CLIENT_SOCKET", 39, -107, 555),
            release(45, "PROXY_CLIENT_SOCKET", 39),
            fail(4, 40),
        ]})
    }

    #[tokio::test]
    async fn netlog_tls_read_finding_links_only_to_the_request_that_leased_the_socket() {
        use crate::netlog_evidence::NetlogEventQuery;

        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("tls-read-record.netlog");
        let mut document = tls_read_socket_lease_log();
        // The first request's headers are missing. Its shared setup search runs
        // until its terminal failure, after the second request's TLS read error.
        document["events"][6]["type"] = json!("HTTP_TRANSACTION_READ_HEADERS");
        document["events"][6]["params"] = json!({});
        std::fs::write(&path, document.to_string()).unwrap();
        let trace = import_trace(&app, path, "tls-read-record").await.trace;
        let requests = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions;
        let request = requests.iter().find(|row| row.path == "/second").unwrap();
        let context = app
            .load_netlog_request_context(trace.id.clone(), "2:1".into(), request.id.clone(), None)
            .await
            .unwrap();
        let finding = &context.connections[0];
        let read_error = 15;
        assert_eq!(finding.title, "TLS response read failed");
        assert_eq!(finding.records, [read_error]);
        let raw = app.netlog_raw_event(&trace.id, read_error).unwrap();
        let raw: Value = serde_json::from_str(&raw.json).unwrap();
        assert_eq!(raw["params"]["ssl_lib_error"], 222);
        let neighbor = app
            .session_service()
            .catalog()
            .project_retained(Clone::clone)
            .into_iter()
            .find(|request| request.metadata.original_target.as_target().path == "/first")
            .unwrap();
        assert!(neighbor.performance.transports.iter().all(|transport| {
            transport.tls.as_ref().is_none_or(|tls| {
                !tls.errors
                    .iter()
                    .any(|error| error.contains("SSL_READ_ERROR"))
                    && !tls.details.contains_key("Chromium ssl_lib_error")
            })
        }));
        let unmatched = app
            .netlog_events(
                &trace.id,
                &NetlogEventQuery {
                    source_id: Some(26),
                    records: vec![3, 7, 8],
                    ..NetlogEventQuery::default()
                },
            )
            .unwrap();
        assert_eq!(unmatched.events.len(), 3);
        assert!(
            unmatched
                .events
                .iter()
                .all(|event| event.requests.is_empty())
        );

        for (original_request_id, search) in [
            (Some("2:1"), None),
            (None, Some(request.id.as_str())),
            (Some("1:1"), None),
            (None, Some("1:1")),
        ] {
            let page = app
                .netlog_events(
                    &trace.id,
                    &NetlogEventQuery {
                        original_request_id: original_request_id.map(str::to_owned),
                        search: search.map(str::to_owned),
                        records: vec![read_error],
                        ..NetlogEventQuery::default()
                    },
                )
                .unwrap();
            if original_request_id == Some("1:1") || search == Some("1:1") {
                assert!(page.events.is_empty());
            } else {
                assert_eq!(page.events.len(), 1);
                let event = &page.events[0];
                assert_eq!(event.event_type, "SSL_READ_ERROR");
                assert_eq!(event.requests.len(), 1);
                assert_eq!(event.requests[0].original_id, "2:1");
            }
        }
    }

    #[tokio::test]
    async fn netlog_second_handshake_does_not_inherit_the_first_verified_path() {
        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("two-handshakes.netlog");
        let leaf = include_str!("../tests/fixtures/certificates/leaf.pem");
        let issuer = include_str!("../tests/fixtures/certificates/root.pem");
        let log = json!({"constants":{},"events":[
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":1,"params":{"url":"https://example.invalid/","method":"GET"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"BOUND","time":2,"params":{"source_dependency":{"id":2,"type":"SOCKET"}}},
            {"source":{"id":2,"type":"SOCKET"},"type":"CERT_VERIFIER_REQUEST_BOUND_TO_JOB","time":3,"params":{"source_dependency":{"id":3,"type":"CERT_VERIFIER_JOB"}}},
            {"source":{"id":3,"type":"CERT_VERIFIER_JOB"},"type":"CERT_VERIFIER_JOB","phase":"PHASE_END","time":4,"params":{"is_issued_by_known_root":true,"cert_status":0,"verified_cert":{"certificates":[leaf,issuer]}}},
            {"source":{"id":2,"type":"SOCKET"},"type":"SSL_CONNECT","phase":"PHASE_END","time":5,"params":{"version":"TLS 1.3","cipher_suite":4865,"key_exchange_group":4588}},
            {"source":{"id":2,"type":"SOCKET"},"type":"SSL_CERTIFICATES_RECEIVED","time":6,"params":{"certificates":[leaf]}},
            {"source":{"id":2,"type":"SOCKET"},"type":"SSL_CONNECT","phase":"PHASE_END","time":7,"params":{"version":"TLS 1.3","cipher_suite":4865,"key_exchange_group":29}},
            {"source":{"id":2,"type":"SOCKET"},"type":"SSL_CONNECT","phase":"PHASE_BEGIN","time":7.1},
            {"source":{"id":3,"type":"CERT_VERIFIER_JOB"},"type":"CERT_VERIFIER_JOB","phase":"PHASE_END","time":7.2,"params":{"is_issued_by_known_root":false,"cert_status":0,"verified_cert":{"certificates":[leaf,issuer]}}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_SEND_REQUEST_HEADERS","time":8,"params":{"line":"GET / HTTP/1.1","headers":[]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":9}
        ]});
        std::fs::write(&path, log.to_string()).unwrap();
        let id = load(&app, path, "two-handshakes").await;
        let detail = app.session_detail(&id).unwrap();
        let tls = detail.performance.transports[0].tls.as_ref().unwrap();
        assert_eq!(tls.details["Negotiated group"], "X25519");
        assert_eq!(tls.chain_source.as_deref(), Some("peer-presented"));
        assert_eq!(tls.server_chain.len(), 1);
        assert_eq!(tls.verification, None);
        assert_eq!(tls.known_public_root(), None);
        assert!(!tls.details.contains_key("Chromium cert_status"));
    }

    #[tokio::test]
    async fn netlog_response_preserves_http_evidence_after_an_earlier_tls_attempt_failed() {
        use transmog_core::performance::TransportOutcome;

        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("tls-attempt.netlog");
        let leaf = include_str!("../tests/fixtures/certificates/leaf.pem");
        let log = json!({"constants":{},"events":[
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"URL_REQUEST_START_JOB","phase":"PHASE_BEGIN","time":1,"params":{"url":"https://example.invalid/","method":"GET"}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_STREAM_REQUEST_STARTED_JOB","time":2,"params":{"source_dependency":{"id":10,"type":"HTTP_STREAM_JOB"}}},
            {"source":{"id":10,"type":"HTTP_STREAM_JOB"},"type":"SOCKET_POOL_BOUND_TO_SOCKET","time":3,"params":{"source_dependency":{"id":21,"type":"SOCKET"}}},
            {"source":{"id":21,"type":"SOCKET"},"type":"SSL_CONNECT","phase":"PHASE_END","time":4,"params":{"version":"TLS 1.3","cipher_suite":4865,"remote_address":"192.0.2.21:443"}},
            {"source":{"id":21,"type":"SOCKET"},"type":"SSL_HANDSHAKE_ERROR","time":4.5,"params":{"net_error":-107}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_STREAM_REQUEST_STARTED_JOB","time":5,"params":{"source_dependency":{"id":11,"type":"HTTP_STREAM_JOB"}}},
            {"source":{"id":11,"type":"HTTP_STREAM_JOB"},"type":"SOCKET_POOL_BOUND_TO_SOCKET","time":6,"params":{"source_dependency":{"id":22,"type":"SOCKET"}}},
            {"source":{"id":22,"type":"SOCKET"},"type":"SSL_CONNECT","phase":"PHASE_END","time":7,"params":{"version":"TLS 1.3","cipher_suite":4865,"is_resumed":false,"key_exchange_group":4588,"peer_signature_algorithm":2309,"next_proto":"http/1.1","remote_address":"192.0.2.22:443"}},
            {"source":{"id":22,"type":"SOCKET"},"type":"CERT_VERIFIER_REQUEST_BOUND_TO_JOB","time":7,"params":{"source_dependency":{"id":23,"type":"CERT_VERIFIER_JOB"}}},
            {"source":{"id":23,"type":"CERT_VERIFIER_JOB"},"type":"BOUND","time":7,"params":{"source_dependency":{"id":24,"type":"CERT_VERIFY_PROC"}}},
            {"source":{"id":24,"type":"CERT_VERIFY_PROC"},"type":"CERT_VERIFY_PROC","phase":"PHASE_END","time":7,"params":{"is_issued_by_known_root":true,"verified_cert":{"certificates":[leaf]}}},
            {"source":{"id":23,"type":"CERT_VERIFIER_JOB"},"type":"CERT_VERIFIER_JOB","phase":"PHASE_END","time":7,"params":{"net_error":"-202","verified_cert":{"certificates":[leaf]}}},
            {"source":{"id":22,"type":"SOCKET"},"type":"SSL_CONNECT","phase":"PHASE_BEGIN","time":7,"params":{"version":"TLS 1.2","is_resumed":true,"cipher_suite":49199}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_STREAM_REQUEST_BOUND_TO_JOB","time":8,"params":{"source_dependency":{"id":11,"type":"HTTP_STREAM_JOB"}}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_SEND_REQUEST_HEADERS","time":9,"params":{"line":"GET / HTTP/1.1","headers":[]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":10,"params":{"headers":["HTTP/1.1 200 OK"]}},
            {"source":{"id":1,"type":"URL_REQUEST"},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":11}
        ]});
        std::fs::write(&path, log.to_string()).unwrap();
        let trace = import_trace(&app, path, "tls-attempt").await.trace;
        let traffic = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap();
        let row = &traffic.sessions[0];
        assert_eq!(row.protocol, "HTTP/1.1");
        assert_eq!(row.status, Some(200));
        let context = app
            .load_netlog_request_context(trace.id, "1:1".into(), row.id.clone(), None)
            .await
            .unwrap();
        assert_eq!(
            context.outcome.unwrap().title,
            "The browser received HTTP 200."
        );
        assert!(
            context
                .connections
                .iter()
                .any(|finding| finding.title == "TLS handshake failed" && finding.records == [4])
        );
        let copy = root.path().join("tls-attempt.tmcap");
        app.save_traffic_trace(copy.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let restored = application(root.path());
        assert_eq!(
            import_trace(&restored, copy, "tls-attempt-copy")
                .await
                .trace
                .sessions,
            1
        );
        for app in [&app, &restored] {
            let rows = app
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap()
                .sessions;
            assert_eq!(rows[0].protocol, "HTTP/1.1");
            let inspection = app.inspect_certificates(&rows[0].id).unwrap();
            assert_eq!(inspection.default_connection_id, "upstream:22");

            let requests = app
                .session_service()
                .catalog()
                .project_retained(Clone::clone);
            let [failed, connected] = requests[0].performance.transports.as_slice() else {
                panic!("expected an observation for each recorded connection");
            };
            assert_eq!(failed.connection_id, "21");
            assert_eq!(failed.outcome, TransportOutcome::TlsFailed);
            assert_eq!(failed.peer.as_deref(), Some("192.0.2.21:443"));
            let failed_tls = failed.tls.as_ref().unwrap();
            assert_eq!(
                failed_tls.server_chain,
                [] as [transmog_core::PublicCertificate; 0]
            );
            assert!(failed_tls.verification.is_none());
            assert_eq!(
                failed_tls.errors,
                ["Chromium SSL_HANDSHAKE_ERROR: network error -107"]
            );

            assert_eq!(connected.connection_id, "22");
            assert_eq!(connected.outcome, TransportOutcome::Connected);
            assert_eq!(connected.peer.as_deref(), Some("192.0.2.22:443"));
            assert_eq!(connected.tls_version.as_deref(), Some("TLS 1.3"));
            assert_eq!(connected.tls_resumed, Some(false));
            assert_eq!(connected.cipher.as_deref(), Some("4865"));
            check_netlog_handshake(connected.tls.as_ref().unwrap());
        }
    }

    fn check_netlog_handshake(connected_tls: &transmog_core::TlsEvidence) {
        assert_eq!(connected_tls.details["Negotiated group ID"], "0x11ec");
        assert_eq!(connected_tls.details["Negotiated group"], "X25519MLKEM768");
        assert_eq!(
            connected_tls.details["Key exchange"],
            "Hybrid post-quantum key exchange"
        );
        assert_eq!(connected_tls.details["Peer handshake signature"], "0x0905");
        assert_eq!(connected_tls.server_chain.len(), 1);
        assert_eq!(connected_tls.known_public_root(), None);
        assert_eq!(
            connected_tls.verification,
            Some(transmog_core::VerificationResult::Rejected {
                error_code: -202,
                depth: None
            })
        );
        assert_eq!(
            connected_tls.errors,
            ["Chromium CERT_VERIFIER_JOB: network error -202"]
        );
    }

    #[tokio::test]
    async fn netlog_tls_read_failure_follows_the_recorded_socket_lease_in_saved_copies() {
        use transmog_core::performance::TransportOutcome;

        let root = tempfile::tempdir().unwrap();
        let app = application(root.path());
        let path = root.path().join("tls-read.netlog");
        std::fs::write(&path, tls_read_socket_lease_log().to_string()).unwrap();
        assert_eq!(import_trace(&app, path, "tls-read").await.trace.sessions, 4);
        let copy = root.path().join("tls-read.tmcap");
        app.save_traffic_trace(copy.clone(), TraceSaveOptions::default())
            .await
            .unwrap();
        let restored = application(root.path());
        assert_eq!(
            import_trace(&restored, copy, "tls-read-copy")
                .await
                .trace
                .sessions,
            4
        );

        for app in [&app, &restored] {
            let rows = app
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap()
                .sessions;
            assert_eq!(rows.len(), 4);
            for row in rows {
                assert_eq!(row.protocol, "HTTP/1.1", "{}", row.path);
                assert_eq!(row.status, Some(200));
            }
            for request in app
                .session_service()
                .catalog()
                .project_retained(Clone::clone)
            {
                let path = request.metadata.original_target.as_target().path.as_str();
                assert_eq!(request.response_heads[0].head.status, 200);
                assert!(matches!(request.terminal, Some(SessionTerminal::Failed(_))));
                let transports = &request.performance.transports;
                let (setup, failure, ssl_lib_error) = match path {
                    "/first" => (Some("26"), None, ""),
                    "/second" => (None, Some("26"), "222"),
                    "/retried" => (Some("36"), Some("37"), "444"),
                    "/proxied" => (Some("47"), Some("45"), "555"),
                    _ => panic!("unexpected request {path}"),
                };
                assert_eq!(
                    transports.len(),
                    usize::from(setup.is_some()) + usize::from(failure.is_some())
                );
                if let Some(connection_id) = setup {
                    let transport = &transports[0];
                    let tls = transport.tls.as_ref().unwrap();
                    assert_eq!(transport.connection_id, connection_id);
                    assert_ne!(transport.outcome, TransportOutcome::TlsFailed);
                    assert!(!tls.details.contains_key("Chromium ssl_lib_error"));
                    assert_eq!(tls.errors, [] as [String; 0]);
                }
                if let Some(connection_id) = failure {
                    let transport = transports.last().unwrap();
                    let tls = transport.tls.as_ref().unwrap();
                    assert_eq!(transport.connection_id, connection_id);
                    assert_eq!(tls.details["Chromium ssl_lib_error"], ssl_lib_error);
                    assert_eq!(tls.errors, ["Chromium SSL_READ_ERROR: network error -107"]);
                    if path == "/second" {
                        assert_eq!(transport.outcome, TransportOutcome::Connected);
                        assert_eq!(tls.details["Negotiated group"], "X25519MLKEM768");
                    } else {
                        assert_eq!(transport.outcome, TransportOutcome::TlsFailed);
                    }
                    if setup.is_some() {
                        assert_eq!(transports[0].tls_version.as_deref(), Some("TLS 1.2"));
                    }
                    assert_eq!(transport.tls_version.as_deref(), Some("TLS 1.3"));
                    let id = format!("{:032x}", request.exchange_id.0);
                    let inspection = app.inspect_certificates(&id).unwrap();
                    assert_eq!(
                        inspection.default_connection_id,
                        format!("upstream:{connection_id}")
                    );
                    assert_eq!(inspection.connections.last().unwrap().errors, tls.errors);
                }
            }
        }
    }
}
