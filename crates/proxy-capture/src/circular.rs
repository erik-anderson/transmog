//! Bounded circular capture retaining complete exchange groups in admission order.
use crate::{
    CaptureEncoding, CaptureError, CaptureLimits, CaptureRecord, CaptureRecordKind, FrameCodec,
    ScratchWriter, read_scratch_frame_with_codec,
};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    io::Write,
    path::PathBuf,
};
#[path = "circular_storage.rs"]
mod storage;
use storage::{Disk, Storage};

struct Frame {
    certificate: Option<String>,
    body: bool,
    index: u64,
    bytes: u64,
    storage: Storage,
}

fn frame_charge(bytes: u64, count: u64) -> u64 {
    bytes.saturating_add(count.saturating_mul(std::mem::size_of::<Frame>() as u64))
}

#[derive(Default)]
struct Entry {
    certificates: BTreeSet<String>,
    frames: Vec<Frame>,
    charged: u64,
    terminal: bool,
    stream_active: bool,
}
impl Entry {
    fn observe_lifecycle(&mut self, kind: &CaptureRecordKind) {
        match kind {
            CaptureRecordKind::Completed | CaptureRecordKind::Failed { .. } => self.terminal = true,
            // SSE ends with the HTTP response; only WebSockets outlive that event.
            CaptureRecordKind::StreamState(state)
                if state.protocol == transmog_core::stream::StreamProtocol::WebSocket =>
            {
                self.stream_active = state.status.is_active();
            }
            _ => {}
        }
    }
}

/// Independently compressed circular trace storage. Memory mode creates no files.
/// Disk mode stores encoded frames in one temporary file. Encrypted runs store ciphertext.
pub struct CircularCapture {
    certificate_references: HashMap<String, usize>,
    encoder: ScratchWriter<Vec<u8>>,
    encoding: CaptureEncoding,
    limits: CaptureLimits,
    maximum: Option<u64>,
    disk: Option<Disk>,
    entries: HashMap<u128, Entry>,
    order: VecDeque<u128>,
    retained: u64,
    evicted: u64,
    failed: bool,
}
impl CircularCapture {
    /// Creates a circular capture; directory None keeps all retained frames in memory.
    ///
    /// # Errors
    /// Rejects zero limits or failed encoding/disk initialization.
    pub fn new(
        maximum: Option<u64>,
        directory: Option<PathBuf>,
        encoding: CaptureEncoding,
        limits: CaptureLimits,
    ) -> Result<Self, CaptureError> {
        let limits = limits.validate()?;
        // Even an empty circular export has a retention summary and a seal.
        if maximum == Some(0) || limits.max_records < 2 {
            return Err(CaptureError::InvalidLimits);
        }
        let disk = directory.map(|root| Disk::new(&root)).transpose()?;
        let mut encoder = ScratchWriter::with_encoding(
            Vec::new(),
            CaptureLimits {
                max_file_bytes: u64::MAX,
                max_records: usize::MAX,
                ..limits
            },
            &encoding,
        )?;
        encoder.output.clear();
        Ok(Self {
            certificate_references: HashMap::new(),
            encoder,
            encoding,
            limits,
            maximum,
            disk,
            entries: HashMap::new(),
            order: VecDeque::new(),
            retained: 0,
            evicted: 0,
            failed: false,
        })
    }
    /// Retains a record, evicting old terminal exchanges before active ones when necessary.
    /// Eviction affects retained evidence, never forwarding. Later fragments of evicted exchanges are omitted.
    ///
    /// # Errors
    /// Returns a record bound, metadata quota, compression or disk error.
    /// After a failure, subsequent appends are rejected; retained frames can still be saved.
    pub fn append(&mut self, record: &CaptureRecord) -> Result<(), CaptureError> {
        self.append_with_evictions(record, |_| {})
    }

    /// Appends a record and reports each evicted exchange so observers can
    /// release its accounting without scanning all retained exchanges.
    ///
    /// # Errors
    /// Returns the same failures as [`Self::append`].
    pub fn append_with_evictions(
        &mut self,
        record: &CaptureRecord,
        evicted: impl FnMut(u128),
    ) -> Result<(), CaptureError> {
        if self.failed {
            return Err(CaptureError::AlreadySealed);
        }
        let result = self.append_inner(record, evicted);
        if result.is_err() {
            // Encoding and disk storage may have advanced by only part of an
            // append. Never retry against that partially committed state.
            self.failed = true;
            self.encoder.output = Vec::new();
        }
        result
    }
    fn append_inner(
        &mut self,
        record: &CaptureRecord,
        evicted: impl FnMut(u128),
    ) -> Result<(), CaptureError> {
        let id = record.exchange_id;
        if !self.entries.contains_key(&id)
            && id != 0
            && !matches!(record.kind, CaptureRecordKind::ExchangeStarted { .. })
        {
            return Ok(());
        }
        let index_base = self.encoder.records_written;
        self.encoder.append(record)?;
        let encoded = std::mem::take(&mut self.encoder.output);
        if id == 0 {
            self.ensure_entry(0);
        }
        self.record_certificate_references(record)?;
        if id == 0
            && let Some(maximum) = self.maximum
        {
            let added = frame_charge(
                encoded.len() as u64,
                self.encoder.records_written - index_base,
            );
            self.check_global_capacity(added, maximum)?;
        }
        // One append can produce multiple HTTP chunks or certificate
        // definitions. Publish the whole batch only after all writes succeed.
        for (frame_id, frame) in self.stage_frames(encoded, index_base)? {
            let charge = frame_charge(frame.bytes, 1);
            let entry = self.ensure_entry(frame_id);
            entry.frames.push(frame);
            entry.charged = entry.charged.saturating_add(charge);
            self.retained = self.retained.saturating_add(charge);
        }
        self.entries
            .get_mut(&id)
            .ok_or(CaptureError::InvalidMagic)?
            .observe_lifecycle(&record.kind);
        self.evict_to_budget(evicted)
    }

    fn stage_frames(
        &mut self,
        encoded: Vec<u8>,
        index_base: u64,
    ) -> Result<Vec<(u128, Frame)>, CaptureError> {
        let length = encoded.len() as u64;
        let mut scanner = crate::ScratchReader {
            certificates: HashMap::new(),
            certificate_bytes: 0,
            input: std::io::Cursor::new(encoded),
            limits: crate::CaptureLimits {
                max_file_bytes: u64::MAX,
                max_records: usize::MAX,
                ..self.limits
            },
            records: 0,
            valid_bytes: 0,
            truncated_tail: false,
            sealed: false,
            done: false,
            codec: self.encoder.codec.clone(),
            index_base,
        };
        let mut staged = Vec::with_capacity(
            usize::try_from(self.encoder.records_written - index_base)
                .map_err(|_| CaptureError::QuotaExceeded)?,
        );
        while scanner.valid_bytes < length {
            let frame = scanner
                .read_next_indexed()?
                .ok_or(CaptureError::TruncatedPreamble)?;
            let start = usize::try_from(frame.offset).map_err(|_| CaptureError::QuotaExceeded)?;
            let end = usize::try_from(frame.offset + frame.frame_bytes)
                .map_err(|_| CaptureError::QuotaExceeded)?;
            let bytes = scanner
                .input
                .get_ref()
                .get(start..end)
                .ok_or(CaptureError::InvalidMagic)?;
            let frame_id = frame.record.exchange_id;
            let storage = if let Some(disk) = &mut self.disk {
                disk.store(bytes)?
            } else if frame.frame_bytes == length {
                // Most appends contain one frame, including large SSE messages.
                Storage::Memory(std::mem::take(scanner.input.get_mut()).into_boxed_slice())
            } else {
                Storage::Memory(bytes.into())
            };
            staged.push((
                frame_id,
                Frame {
                    body: frame.body.is_some(),
                    certificate: match &frame.record.kind {
                        CaptureRecordKind::Unknown { kind, payload }
                            if kind == "public-certificate" =>
                        {
                            payload["sha256"].as_str().map(str::to_owned)
                        }
                        _ => None,
                    },
                    index: frame.index,
                    bytes: frame.frame_bytes,
                    storage,
                },
            ));
        }
        if scanner.records as u64 != self.encoder.records_written - index_base {
            return Err(CaptureError::TruncatedPreamble);
        }
        Ok(staged)
    }

    fn evict_to_budget(&mut self, mut evicted: impl FnMut(u128)) -> Result<(), CaptureError> {
        while self.maximum.is_some_and(|maximum| self.retained > maximum) {
            let position = self
                .order
                .iter()
                .position(|id| {
                    self.entries
                        .get(id)
                        .is_some_and(|entry| entry.terminal && !entry.stream_active)
                })
                .unwrap_or(0);
            let candidate = self
                .order
                .remove(position)
                .ok_or(CaptureError::QuotaExceeded)?;
            if let Some(entry) = self.entries.remove(&candidate) {
                if let Some(disk) = &mut self.disk {
                    for frame in &entry.frames {
                        disk.release(&frame.storage);
                    }
                }
                self.retained = self.retained.saturating_sub(entry.charged);
                self.encoder.bodies.retain(|(id, _), _| *id != candidate);
                self.evicted = self.evicted.saturating_add(1);
                evicted(candidate);
                self.release_certificates(entry.certificates);
            }
        }
        if let Some(disk) = &mut self.disk {
            disk.trim()?;
        }
        Ok(())
    }
    // Global records survive eviction. Reject an impossible batch before writing
    // any of its frames or throwing away exchanges that cannot make it fit.
    fn check_global_capacity(&self, added: u64, maximum: u64) -> Result<(), CaptureError> {
        let global = self.entries.get(&0).ok_or(CaptureError::InvalidMagic)?;
        let available = maximum
            .checked_sub(added)
            .ok_or(CaptureError::QuotaExceeded)?;
        if global.charged <= available {
            return Ok(());
        }
        // Only certificates referenced exclusively by exchanges can be reclaimed.
        let mut minimum = global.charged;
        for frame in &global.frames {
            if let Some(digest) = &frame.certificate
                && self.certificate_references.contains_key(digest)
                && !global.certificates.contains(digest)
            {
                minimum -= frame_charge(frame.bytes, 1);
                if minimum <= available {
                    return Ok(());
                }
            }
        }
        Err(CaptureError::QuotaExceeded)
    }

    fn record_certificate_references(
        &mut self,
        record: &CaptureRecord,
    ) -> Result<(), CaptureError> {
        if let CaptureRecordKind::Performance(evidence) = &record.kind {
            let entry = self
                .entries
                .get_mut(&record.exchange_id)
                .ok_or(CaptureError::InvalidMagic)?;
            for certificate in evidence
                .transports
                .iter()
                .filter_map(|transport| transport.tls.as_ref())
                .flat_map(|tls| tls.server_chain.iter().chain(&tls.client_chain))
            {
                if entry.certificates.insert(certificate.sha256.clone()) {
                    *self
                        .certificate_references
                        .entry(certificate.sha256.clone())
                        .or_default() += 1;
                }
            }
        }
        Ok(())
    }

    fn ensure_entry(&mut self, id: u128) -> &mut Entry {
        self.entries.entry(id).or_insert_with(|| {
            if id != 0 {
                self.order.push_back(id);
            }
            Entry::default()
        })
    }

    fn release_certificates(&mut self, certificates: BTreeSet<String>) {
        let mut unused = BTreeSet::new();
        for digest in certificates {
            if let Some(count) = self.certificate_references.get_mut(&digest) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.certificate_references.remove(&digest);
                    unused.insert(digest);
                }
            }
        }
        self.prune_certificates(&unused);
    }

    fn prune_certificates(&mut self, unused: &BTreeSet<String>) {
        if unused.is_empty() {
            return;
        }
        let Some(global) = self.entries.get_mut(&0) else {
            return;
        };
        let mut removed = 0;
        global.frames.retain(|frame| {
            if let Some(digest) = &frame.certificate
                && unused.contains(digest)
            {
                removed += frame_charge(frame.bytes, 1);
                if let Some(disk) = &mut self.disk {
                    disk.release(&frame.storage);
                }
                self.encoder.certificates.remove(digest);
                false
            } else {
                true
            }
        });
        global.charged = global.charged.saturating_sub(removed);
        self.retained = self.retained.saturating_sub(removed);
    }

    /// Whether an exchange still has retained evidence.
    pub fn retains_exchange(&self, id: u128) -> bool {
        self.entries.contains_key(&id)
    }
    /// Encoded retained bytes plus in-memory frame descriptor sizes.
    pub fn retained_bytes(&self) -> u64 {
        self.retained
    }
    /// Number of exchange groups removed by the circular quota.
    pub fn evicted_exchanges(&self) -> u64 {
        self.evicted
    }
    /// Writes and seals just the retained trace, decoding at most one frame at a time.
    ///
    /// # Errors
    /// Returns authentication, bounded decode, quota or destination errors.
    pub fn write(&mut self, output: impl Write) -> Result<u64, CaptureError> {
        let mut writer = crate::CaptureWriter::with_encoding(output, self.limits, &self.encoding)?;
        let codec = self.encoder.codec.clone();
        for id in std::iter::once(0).chain(self.order.iter().copied()) {
            if let Some(entry) = self.entries.get(&id) {
                write_entry(entry, &mut self.disk, &codec, &mut writer, self.limits)?;
            }
        }
        writer.append(&CaptureRecord {
            exchange_id: 0,
            sequence: 0,
            kind: CaptureRecordKind::Unknown {
                kind: "circular-retention".into(),
                payload: serde_json::json!({
                    "evictedExchanges": self.evicted,
                    "retainedEncodedBytes": self.retained,
                    "maximumBytes": self.maximum,
                    "storage": if self.disk.is_some() { "disk" } else { "memory" }
                }),
            },
        })?;
        writer.seal()?;
        Ok(writer.bytes_written())
    }
}
fn write_entry(
    entry: &Entry,
    disk: &mut Option<Disk>,
    codec: &FrameCodec,
    writer: &mut crate::CaptureWriter<impl Write>,
    limits: CaptureLimits,
) -> Result<(), CaptureError> {
    for frame in &entry.frames {
        let bytes = frame.storage.read(disk.as_mut(), frame.bytes)?;
        if frame.body {
            let (stored, body) = compressed_body(&bytes, codec, frame.index, limits)?;
            writer.append_compressed(stored, body)?;
            continue;
        }
        let record =
            read_scratch_frame_with_codec(&*bytes, frame.bytes, limits, codec, frame.index)?;
        writer.append(&record)?;
    }
    Ok(())
}
fn compressed_body(
    bytes: &[u8],
    codec: &FrameCodec,
    index: u64,
    limits: CaptureLimits,
) -> Result<(crate::StoredRecord, crate::compression::CompressedChunk), CaptureError> {
    fn unframe(bytes: &[u8]) -> Result<(&[u8], &[u8]), CaptureError> {
        if bytes.len() < 8 {
            return Err(CaptureError::InvalidMagic);
        }
        let length = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let end = length.checked_add(8).ok_or(CaptureError::QuotaExceeded)?;
        let payload = bytes.get(8..end).ok_or(CaptureError::InvalidMagic)?;
        if crc32fast::hash(payload) != u32::from_le_bytes(bytes[4..8].try_into().unwrap()) {
            return Err(CaptureError::AuthenticationFailed);
        }
        Ok((payload, &bytes[end..]))
    }
    let (metadata, remaining) = unframe(bytes)?;
    let stored: crate::StoredRecord =
        serde_json::from_slice(&codec.decode(metadata, index, limits.max_record_bytes)?)?;
    let (record, descriptor) = stored.clone().load_metadata()?;
    let descriptor = descriptor.ok_or(CaptureError::InvalidMagic)?;
    let maximum = crate::container::content_limit(&record.kind, limits);
    descriptor.validate(maximum)?;
    if descriptor.frame_bytes != remaining.len() as u64 {
        return Err(CaptureError::InvalidMagic);
    }
    let (encoded, remaining) = unframe(remaining)?;
    if !remaining.is_empty() {
        return Err(CaptureError::InvalidMagic);
    }
    let body = codec.decode_compressed(encoded, index, true, maximum)?;
    if body.expanded != descriptor.bytes {
        return Err(CaptureError::AuthenticationFailed);
    }
    Ok((stored, body))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn circular_and_direct_headers_fit_the_same_metadata_budget() {
        use transmog_core::observe::ExchangeBoundary;
        let limits = CaptureLimits {
            max_record_bytes: 4096,
            ..CaptureLimits::default()
        };
        let fields = vec![
            crate::CapturedHeader {
                name: b"X-Binary".to_vec(),
                value: Some(vec![255; 2048]),
                original_value_bytes: Some(2048),
            },
            crate::CapturedHeader {
                name: b"X-Binary".to_vec(),
                value: None,
                original_value_bytes: Some(42),
            },
        ];
        let records = [
            started(1),
            CaptureRecord {
                exchange_id: 1,
                sequence: 2,
                kind: CaptureRecordKind::RequestHead {
                    boundary: ExchangeBoundary::ClientRequest,
                    method: "GET".into(),
                    target: "/".into(),
                    headers: fields.clone(),
                },
            },
            CaptureRecord {
                exchange_id: 1,
                sequence: 3,
                kind: CaptureRecordKind::ResponseHead {
                    boundary: ExchangeBoundary::ClientResponse,
                    status: 200,
                    headers: fields.clone(),
                },
            },
            CaptureRecord {
                exchange_id: 1,
                sequence: 4,
                kind: CaptureRecordKind::Trailers {
                    boundary: ExchangeBoundary::ClientResponse,
                    headers: fields,
                },
            },
        ];
        let mut writer = crate::CaptureWriter::new(Vec::new(), limits).unwrap();
        for record in &records {
            assert!(writer.metadata_record_fits(record).unwrap());
            writer.append(record).unwrap();
        }
        writer.seal().unwrap();
        let direct =
            crate::recover(std::io::Cursor::new(writer.into_inner().unwrap()), limits).unwrap();
        assert_eq!(direct.records[..records.len()], records);
        let dir = tempfile::tempdir().unwrap();
        for directory in [None, Some(dir.path().to_owned())] {
            let mut ring =
                CircularCapture::new(None, directory, CaptureEncoding::default(), limits).unwrap();
            for record in &records {
                ring.append(record).unwrap();
            }
            let mut bytes = Vec::new();
            ring.write(&mut bytes).unwrap();
            let capture = crate::recover(std::io::Cursor::new(bytes), limits).unwrap();
            assert_eq!(capture.records[..records.len()], records);
        }
        let mut exporter = crate::JsonLinesExporter::new(Vec::new());
        exporter.export_records(records.iter().map(Ok)).unwrap();
        let output = String::from_utf8(exporter.into_inner()).unwrap();
        for (line, record) in output.lines().zip(&records) {
            let json: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(
                json,
                serde_json::to_value(crate::store(record).unwrap()).unwrap()
            );
        }
    }

    #[test]
    fn circular_limits_are_checked_before_creating_scratch_storage() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scratch");
        for (max_records, max_file_bytes) in [(0, u64::MAX), (1, u64::MAX), (2, 0)] {
            let limits = CaptureLimits {
                max_file_bytes,
                max_records,
                ..CaptureLimits::default()
            };
            assert!(matches!(
                CircularCapture::new(None, Some(path.clone()), CaptureEncoding::default(), limits),
                Err(CaptureError::InvalidLimits)
            ));
            assert!(!path.exists());
        }
    }

    #[test]
    fn impossible_global_append_cannot_evict_retained_exchanges() {
        let root = tempfile::tempdir().unwrap();
        for directory in [None, Some(root.path().to_owned())] {
            let limits = CaptureLimits::default();
            let mut ring =
                CircularCapture::new(Some(2048), directory, CaptureEncoding::default(), limits)
                    .unwrap();
            let first = crate::loss_record(0, 1, 1, "earlier loss");
            ring.append(&first).unwrap();
            ring.append(&started(1)).unwrap();
            ring.append(&terminal(1)).unwrap();
            let before = ring.retained_bytes();
            // Independent global records cannot be reclaimed by exchange eviction.
            let text = hex::encode((0..2048_u16).flat_map(u16::to_le_bytes).collect::<Vec<_>>());
            let rejected = crate::loss_record(0, 2, 1, &text);
            assert!(matches!(
                ring.append(&rejected),
                Err(CaptureError::QuotaExceeded)
            ));
            assert_eq!(ring.retained_bytes(), before);
            assert_eq!(ring.evicted_exchanges(), 0);
            let mut output = Vec::new();
            ring.write(&mut output).unwrap();
            let saved = crate::recover(std::io::Cursor::new(output), limits).unwrap();
            assert_eq!(saved.records[..3], [first, started(1), terminal(1)]);
            assert_eq!(saved.records.len(), 5);
        }
    }

    #[test]
    fn failed_append_stops_recording_but_preserves_the_retained_prefix() {
        let root = tempfile::tempdir().unwrap();
        for directory in [None, Some(root.path().to_owned())] {
            let limits = CaptureLimits {
                max_record_bytes: 1024,
                ..CaptureLimits::default()
            };
            let mut ring =
                CircularCapture::new(None, directory, CaptureEncoding::default(), limits).unwrap();
            ring.append(&started(1)).unwrap();
            let mut message = transmog_core::stream::StreamMessage::new(
                "server",
                "event",
                b"content".to_vec().into(),
            );
            message.event = Some("x".repeat(2048));
            assert!(matches!(
                ring.append(&CaptureRecord {
                    sequence: 2,
                    exchange_id: 1,
                    kind: CaptureRecordKind::StreamMessage(message),
                }),
                Err(CaptureError::RecordTooLarge { .. })
            ));
            let retained = ring.retained_bytes();
            assert!(matches!(
                ring.append(&terminal(1)),
                Err(CaptureError::AlreadySealed)
            ));
            assert_eq!(ring.retained_bytes(), retained);
            let mut bytes = Vec::new();
            ring.write(&mut bytes).unwrap();
            let saved = crate::recover(std::io::Cursor::new(&bytes), limits).unwrap();
            assert!(saved.sealed);
            let records: Vec<_> = saved
                .records
                .iter()
                .filter(|record| record.exchange_id == 1)
                .collect();
            assert_eq!(records.len(), 1);
            assert!(matches!(
                records[0].kind,
                CaptureRecordKind::ExchangeStarted { .. }
            ));
        }
    }
    #[test]
    fn circular_retention_prefers_finished_http_over_an_established_websocket() {
        use transmog_core::stream::{StreamMessage, StreamProtocol, StreamState, StreamStatus};
        let mut ring = CircularCapture::new(
            None,
            None,
            CaptureEncoding::default(),
            CaptureLimits::default(),
        )
        .unwrap();
        ring.append(&started(1)).unwrap();
        ring.append(&CaptureRecord {
            sequence: 2,
            exchange_id: 1,
            kind: CaptureRecordKind::StreamState(StreamState::now(
                StreamProtocol::WebSocket,
                StreamStatus::Open,
                None,
            )),
        })
        .unwrap();
        ring.append(&terminal(1)).unwrap(); // The handshake ends, the stream stays active.
        ring.append(&started(2)).unwrap();
        ring.append(&CaptureRecord {
            sequence: 2,
            exchange_id: 2,
            kind: CaptureRecordKind::StreamState(StreamState::now(
                StreamProtocol::Sse,
                StreamStatus::Open,
                None,
            )),
        })
        .unwrap();
        ring.append(&terminal(2)).unwrap();
        ring.maximum = Some(ring.retained_bytes());
        ring.append(&CaptureRecord {
            sequence: 4,
            exchange_id: 1,
            kind: CaptureRecordKind::StreamMessage(StreamMessage::new(
                "server",
                "text",
                b"live".to_vec().into(),
            )),
        })
        .unwrap();
        assert!(ring.retains_exchange(1));
        assert!(!ring.retains_exchange(2));
    }
    #[test]
    fn large_streams_round_trip_through_memory_and_encrypted_disk_circular_storage() {
        use transmog_core::stream::StreamMessage;
        let root = tempfile::tempdir().unwrap();
        for disk in [false, true] {
            let encoding = CaptureEncoding {
                password: disk.then(|| crate::CapturePassword::new("stream test".into())),
            };
            let mut ring = CircularCapture::new(
                None,
                disk.then(|| root.path().to_owned()),
                encoding.clone(),
                CaptureLimits::default(),
            )
            .unwrap();
            ring.append(&started(1)).unwrap();
            let payload = vec![b'x'; 24 * 1024 * 1024];
            let id: std::sync::Arc<str> = "shared".repeat(1024).into();
            for sequence in 2..=3 {
                let mut message = StreamMessage::new("server", "event", payload.clone().into());
                message.raw = Some("data: raw\n\n".into());
                message.event_id = Some(id.clone());
                ring.append(&CaptureRecord {
                    sequence,
                    exchange_id: 1,
                    kind: CaptureRecordKind::StreamMessage(message),
                })
                .unwrap();
            }
            let mut output = Vec::new();
            ring.write(&mut output).unwrap();
            let mut reader = crate::CaptureReader::with_password(
                std::io::Cursor::new(&output),
                CaptureLimits::default(),
                encoding.password.as_ref(),
            )
            .unwrap();
            let mut shared = None;
            let mut messages = 0;
            while let Some(frame) = reader.read_next().unwrap() {
                if let CaptureRecordKind::StreamMessage(message) = frame.record.kind {
                    assert_eq!(&message.payload[..], &payload);
                    assert_eq!(message.raw.as_deref(), Some("data: raw\n\n"));
                    let value = message.event_id.unwrap();
                    assert_eq!(value, id);
                    if let Some(first) = &shared {
                        assert!(std::sync::Arc::ptr_eq(first, &value));
                    }
                    shared = Some(value);
                    messages += 1;
                }
            }
            assert_eq!(messages, 2);
        }
    }
    fn started(id: u128) -> CaptureRecord {
        CaptureRecord {
            exchange_id: id,
            sequence: 1,
            kind: CaptureRecordKind::ExchangeStarted {
                client_addr: "127.0.0.1:1".into(),
                client_identity: transmog_core::ClientIdentity::LocalUnknown,
                listener_addr: "127.0.0.1:2".into(),
                authority: "example.test".into(),
                started_unix_nanos: 1,
            },
        }
    }
    fn terminal(id: u128) -> CaptureRecord {
        CaptureRecord {
            exchange_id: id,
            sequence: 2,
            kind: CaptureRecordKind::Completed,
        }
    }
    #[test]
    fn memory_circular_keeps_newest_groups_and_no_late_fragments() {
        let root = tempfile::tempdir().unwrap();
        let forbidden = root.path().join("no-files");
        let mut ring = CircularCapture::new(
            Some(750),
            None,
            CaptureEncoding::default(),
            CaptureLimits::default(),
        )
        .unwrap();
        for id in 1..=10 {
            ring.append(&started(id)).unwrap();
            ring.append(&terminal(id)).unwrap();
            assert!(ring.retained_bytes() <= 750);
        }
        ring.append(&terminal(1)).unwrap();
        let mut output = Vec::new();
        ring.write(&mut output).unwrap();
        let capture = crate::recover(
            std::io::Cursor::new(output.as_slice()),
            CaptureLimits::default(),
        )
        .unwrap();
        let ids = capture
            .records
            .iter()
            .filter_map(|record| (record.exchange_id > 0).then_some(record.exchange_id))
            .collect::<std::collections::BTreeSet<_>>();
        assert!(ids.contains(&10));
        assert!(!ids.contains(&1));
        assert!(ring.evicted_exchanges() > 0);
        assert!(!forbidden.exists());
        assert!(capture.sealed);
    }
    #[test]
    fn circular_eviction_retains_shared_certificate_definitions_for_later_requests() {
        let certificate = boring::x509::X509::from_pem(include_bytes!(
            "../../app/tests/fixtures/certificates/root.pem"
        ))
        .unwrap();
        let digest = certificate
            .digest(boring::hash::MessageDigest::sha256())
            .unwrap();
        let sha256 = digest.iter().fold(String::new(), |mut output, byte| {
            use std::fmt::Write as _;
            let _ = write!(output, "{byte:02x}");
            output
        });
        let public = transmog_core::PublicCertificate {
            sha256,
            der: certificate.to_der().unwrap().into(),
            ..Default::default()
        };
        let evidence = transmog_core::performance::PerformanceEvidence {
            transports: vec![transmog_core::performance::TransportObservation {
                leg: "upstream".into(),
                connection_id: "shared-certificate".into(),
                tls: Some(transmog_core::TlsEvidence {
                    server_chain: vec![public.clone()],
                    ..transmog_core::TlsEvidence::default()
                }),
                ..transmog_core::performance::TransportObservation::default()
            }],
            ..transmog_core::performance::PerformanceEvidence::default()
        };
        let mut ring = CircularCapture::new(
            None,
            None,
            CaptureEncoding::default(),
            CaptureLimits::default(),
        )
        .unwrap();
        for id in 1..=5 {
            ring.append(&started(id)).unwrap();
            ring.append(&CaptureRecord {
                exchange_id: id,
                sequence: 2,
                kind: CaptureRecordKind::Performance(evidence.clone()),
            })
            .unwrap();
            ring.append(&terminal(id)).unwrap();
            if id == 1 {
                ring.maximum = Some(ring.retained_bytes() + 200);
            }
        }
        assert!(!ring.retains_exchange(1));
        assert!(ring.retains_exchange(5));
        let mut bytes = Vec::new();
        ring.write(&mut bytes).unwrap();
        let saved = crate::recover(
            std::io::Cursor::new(bytes.as_slice()),
            CaptureLimits::default(),
        )
        .unwrap();
        assert_eq!(saved.records.iter().filter(|record|matches!(&record.kind,CaptureRecordKind::Unknown {kind,..} if kind=="public-certificate")).count(),1);
        for record in saved.records {
            if let CaptureRecordKind::Performance(evidence) = record.kind {
                assert_eq!(
                    evidence.transports[0].tls.as_ref().unwrap().server_chain[0].der,
                    public.der
                );
            }
        }
    }
    fn assert_only_retained_context(records: &[CaptureRecord], expected_digest: &str) {
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(&record.kind,
                CaptureRecordKind::Unknown {kind,..} if kind == "connection-context"))
                .count(),
            1
        );
        // Only the context of the retained final connection survives eviction.
        let context = records
            .iter()
            .find_map(|record| match &record.kind {
                CaptureRecordKind::Unknown { kind, payload } if kind == "connection-context" => {
                    Some(payload)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            context["context"]["tls"]["serverChain"][0]["sha256"],
            expected_digest
        );
    }
    #[test]
    fn circular_eviction_prunes_unused_certificates_and_reclaims_disk_frames() {
        let root = tempfile::tempdir().unwrap();
        let certificates = [
            include_bytes!("../../app/tests/fixtures/certificates/root.pem").as_slice(),
            include_bytes!("../../app/tests/fixtures/certificates/leaf.pem").as_slice(),
        ]
        .map(|pem| {
            let parsed = boring::x509::X509::from_pem(pem).unwrap();
            let digest = parsed
                .digest(boring::hash::MessageDigest::sha256())
                .unwrap();
            let sha256 = digest.iter().fold(String::new(), |mut output, byte| {
                use std::fmt::Write as _;
                let _ = write!(output, "{byte:02x}");
                output
            });
            transmog_core::PublicCertificate {
                sha256,
                der: parsed.to_der().unwrap().into(),
                ..Default::default()
            }
        });
        for directory in [None, Some(root.path().to_path_buf())] {
            let mut ring = CircularCapture::new(
                None,
                directory,
                CaptureEncoding::default(),
                CaptureLimits::default(),
            )
            .unwrap();
            for id in 1..=10 {
                let certificate = certificates[id as usize % 2].clone();
                let evidence = transmog_core::performance::PerformanceEvidence {
                    transports: vec![transmog_core::performance::TransportObservation {
                        leg: "upstream".into(),
                        connection_id: "changing-certificate".into(),
                        tls: Some(transmog_core::TlsEvidence {
                            server_chain: vec![certificate],
                            ..transmog_core::TlsEvidence::default()
                        }),
                        ..transmog_core::performance::TransportObservation::default()
                    }],
                    ..transmog_core::performance::PerformanceEvidence::default()
                };
                ring.append(&started(id)).unwrap();
                ring.append(&CaptureRecord {
                    exchange_id: id,
                    sequence: 2,
                    kind: CaptureRecordKind::Performance(evidence),
                })
                .unwrap();
                ring.append(&terminal(id)).unwrap();
                if id == 1 {
                    ring.maximum = Some(ring.retained_bytes() + 100);
                }
            }
            assert!(ring.retains_exchange(10));
            assert!(!ring.retains_exchange(1));
            assert_eq!(ring.encoder.certificates.len(), 1);
            let global = ring.entries.get(&0).unwrap();
            let certificate_charge = global.charged;
            if let Some(disk) = &ring.disk {
                assert_eq!(
                    disk.allocated(),
                    ring.entries
                        .values()
                        .flat_map(|entry| &entry.frames)
                        .map(|frame| frame.bytes.next_multiple_of(64))
                        .sum::<u64>()
                );
            }
            let mut bytes = Vec::new();
            ring.write(&mut bytes).unwrap();
            let saved = crate::recover(
                std::io::Cursor::new(bytes.as_slice()),
                CaptureLimits::default(),
            )
            .unwrap();
            assert_only_retained_context(&saved.records, &certificates[0].sha256);
            for record in saved.records {
                if let CaptureRecordKind::Performance(evidence) = record.kind {
                    assert!(
                        !evidence.transports[0].tls.as_ref().unwrap().server_chain[0]
                            .der
                            .is_empty()
                    );
                }
            }
            // This independent record only fits by reclaiming the last exchange's
            // certificate. The global capacity check must allow that eviction.
            ring.maximum = Some(certificate_charge);
            ring.append(&crate::loss_record(0, 1, 1, "global loss"))
                .unwrap();
            assert!(!ring.retains_exchange(10));
            assert!(ring.encoder.certificates.is_empty());
            assert!(ring.retained_bytes() <= certificate_charge);
        }
    }
    #[test]
    fn repeated_disk_eviction_preserves_live_data_and_limits_file_growth() {
        let root = tempfile::tempdir().unwrap();
        let limits = CaptureLimits::default();
        let budget = 16 * 1024;
        let mut ring = CircularCapture::new(
            Some(budget),
            Some(root.path().into()),
            CaptureEncoding::default(),
            limits,
        )
        .unwrap();
        ring.append(&started(1)).unwrap();
        let mut evicted = Vec::new();
        let mut latest = Vec::new();
        for id in 2..=300 {
            let sample = hex::encode(
                (0..=(id % 80))
                    .flat_map(u128::to_le_bytes)
                    .collect::<Vec<_>>(),
            );
            latest = vec![
                started(id),
                crate::loss_record(id, 2, 1, sample),
                CaptureRecord {
                    exchange_id: id,
                    sequence: 3,
                    kind: CaptureRecordKind::Completed,
                },
            ];
            for record in &latest {
                ring.append_with_evictions(record, |id| evicted.push(id))
                    .unwrap();
            }
            assert!(ring.retained_bytes() <= budget);
            assert!(ring.disk.as_ref().unwrap().file.metadata().unwrap().len() <= 2 * budget);
        }
        assert!(evicted.len() > 200);
        assert_eq!(evicted.len() as u64, ring.evicted_exchanges());
        assert!(ring.retains_exchange(1));
        let mut output = Vec::new();
        ring.write(&mut output).unwrap();
        let saved = crate::recover(std::io::Cursor::new(output), limits).unwrap();
        assert_eq!(saved.records[0], started(1));
        assert_eq!(
            saved.records[saved.records.len() - 5..saved.records.len() - 2],
            latest
        );
        assert!(
            saved
                .records
                .iter()
                .all(|record| !evicted.contains(&record.exchange_id))
        );
    }

    #[test]
    fn failed_disk_write_does_not_admit_an_empty_exchange() {
        use std::io::{Read, Seek};
        let root = tempfile::tempdir().unwrap();
        let limits = CaptureLimits::default();
        let mut ring = CircularCapture::new(
            None,
            Some(root.path().to_owned()),
            CaptureEncoding::default(),
            limits,
        )
        .unwrap();
        ring.append(&started(1)).unwrap();
        ring.append(&terminal(1)).unwrap();
        let before = ring.retained_bytes();
        // Preserve the existing data but make the next write fail on every OS.
        let file = &mut ring.disk.as_mut().unwrap().file;
        file.rewind().unwrap();
        let mut copy = Vec::new();
        file.read_to_end(&mut copy).unwrap();
        let path = root.path().join("read-only");
        std::fs::write(&path, copy).unwrap();
        *file = std::fs::File::open(path).unwrap();
        assert!(matches!(ring.append(&started(2)), Err(CaptureError::Io(_))));
        assert!(!ring.retains_exchange(2));
        assert_eq!(ring.retained_bytes(), before);
        let mut bytes = Vec::new();
        ring.write(&mut bytes).unwrap();
        let saved = crate::recover(std::io::Cursor::new(bytes), limits).unwrap();
        assert_eq!(saved.records[..2], [started(1), terminal(1)]);
        assert_eq!(saved.records.len(), 4);
    }

    #[test]
    fn disk_storage_does_not_open_one_file_per_exchange() {
        let root = tempfile::tempdir().unwrap();
        let limits = CaptureLimits::default();
        let mut ring = CircularCapture::new(
            None,
            Some(root.path().to_owned()),
            CaptureEncoding::default(),
            limits,
        )
        .unwrap();
        for id in 1..=256 {
            ring.append(&started(id)).unwrap();
        }
        let files = std::fs::read_dir(root.path()).unwrap().count();
        assert!(files <= 1, "{files} files for 256 active exchanges");
        for id in (1..=256).rev() {
            ring.append(&terminal(id)).unwrap();
        }
        let mut output = Vec::new();
        ring.write(&mut output).unwrap();
        let saved = crate::recover(std::io::Cursor::new(output), limits).unwrap();
        assert_eq!(saved.records.len(), 514);
        for (index, group) in saved.records[..512].as_chunks::<2>().0.iter().enumerate() {
            let id = index as u128 + 1;
            assert_eq!(group, &[started(id), terminal(id)]);
        }
    }

    #[test]
    fn encrypted_disk_circular_rewrites_only_retained_frames() {
        use std::io::{Read, Seek};
        let root = tempfile::tempdir().unwrap();
        let password = crate::CapturePassword::new("password".into());
        let mut ring = CircularCapture::new(
            Some(900),
            Some(root.path().into()),
            CaptureEncoding {
                password: Some(password.clone()),
            },
            CaptureLimits::default(),
        )
        .unwrap();
        for id in 1..=5 {
            ring.append(&started(id)).unwrap();
            ring.append(&terminal(id)).unwrap();
        }
        let mut bytes = Vec::new();
        ring.write(&mut bytes).unwrap();
        let result = crate::recover_with_password(
            std::io::Cursor::new(bytes.as_slice()),
            CaptureLimits::default(),
            Some(&password),
        )
        .unwrap();
        assert!(result.sealed);
        assert!(result.records.iter().any(|record| record.exchange_id == 5));
        let file = &mut ring.disk.as_mut().unwrap().file;
        file.rewind().unwrap();
        let mut scratch = Vec::new();
        file.read_to_end(&mut scratch).unwrap();
        assert!(scratch.len() >= 12);
        assert!(!scratch.windows(12).any(|part| part == b"example.test"));
        drop(ring);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
