//! File-backed `TMCap` export and read costs. Run via `scripts/benchmark-capture-io.py`.
use std::{
    error::Error,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    time::Instant,
};
use transmog_capture::{
    CaptureEncoding, CaptureLimits, CapturePassword, CaptureReader, CaptureRecord,
    CaptureRecordKind, CaptureWriter, IndexedFrameReader, JsonLinesExporter,
    compression::BODY_CHUNK_BYTES,
};
use transmog_core::{observe::ExchangeBoundary, stream::StreamMessage};

const MIB: usize = 1024 * 1024;
const LIMITS: CaptureLimits = CaptureLimits::format_maximum();

struct Counted {
    file: File,
    bytes: u64,
}

impl Read for Counted {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(out)?;
        self.bytes += n as u64;
        Ok(n)
    }
}

impl Seek for Counted {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.file.seek(from)
    }
}

// Use the same incompressible logical byte stream at either HTTP piece size.
fn sample(length: usize) -> Vec<u8> {
    let mut state = 123_456_789_u64;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

fn millis(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

// Create the large input in a separate process so fixture allocation cannot
// hide the verifier's peak working set.
fn stream_scan(case: &str, prepare: bool) -> Result<(), Box<dyn Error>> {
    let path = std::path::PathBuf::from(
        std::env::var_os("TRANSMOG_SCAN_FIXTURES").ok_or("missing fixture directory")?,
    )
    .join(case);
    let bytes = 64 * MIB;
    if prepare {
        let payload = if case == "scan-compressed" {
            vec![42; bytes]
        } else {
            sample(bytes)
        };
        let mut writer = CaptureWriter::new(File::create_new(path)?, LIMITS)?;
        writer.append(&CaptureRecord {
            sequence: 1,
            exchange_id: 1,
            kind: CaptureRecordKind::StreamMessage(StreamMessage::new(
                "server",
                "binary",
                payload.into(),
            )),
        })?;
        writer.seal()?;
        return Ok(());
    }
    let file = File::open(path)?;
    let stored = file.metadata()?.len();
    let start = Instant::now();
    let mut reader = CaptureReader::new(file, CaptureLimits::default())?;
    let summary = reader.scan(false)?;
    let elapsed = millis(start);
    assert!(summary.sealed && summary.records == 2 && !summary.truncated_tail);
    println!(
        "{}",
        serde_json::json!({
            "case": case, "inputBytes": bytes, "storedBytes": stored, "scanMs": elapsed,
        })
    );
    Ok(())
}

fn circular_disk() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let mut output = tempfile::tempfile()?;
    let start = Instant::now();
    let mut ring = transmog_capture::CircularCapture::new(
        None,
        Some(root.path().to_owned()),
        CaptureEncoding::default(),
        LIMITS,
    )?;
    let count = 2048_u64;
    for id in 1..=count {
        ring.append(&CaptureRecord {
            sequence: 1,
            exchange_id: id.into(),
            kind: CaptureRecordKind::ExchangeStarted {
                client_addr: "127.0.0.1:1".into(),
                client_identity: transmog_core::ClientIdentity::LocalUnknown,
                listener_addr: "127.0.0.1:2".into(),
                authority: "example.test".into(),
                started_unix_nanos: 1,
            },
        })?;
        ring.append(&CaptureRecord {
            sequence: 2,
            exchange_id: id.into(),
            kind: CaptureRecordKind::Completed,
        })?;
    }
    let write_ms = millis(start);
    let files = std::fs::read_dir(root.path())?
        .collect::<io::Result<Vec<_>>>()?
        .len();
    let start = Instant::now();
    let stored = ring.write(&mut output)?;
    let export_ms = millis(start);
    let start = Instant::now();
    drop(ring);
    let cleanup_ms = millis(start);
    output.rewind()?;
    let summary = CaptureReader::new(output, LIMITS)?.scan(true)?;
    assert!(summary.sealed && summary.exchanges as u64 == count);
    assert_eq!(summary.records as u64, 2 * count + 2);
    println!(
        "{}",
        serde_json::json!({
            "case": "circular-disk", "exchanges": count, "scratchFiles": files, "storedBytes": stored,
            "writeMs": write_ms, "exportMs": export_ms, "cleanupMs": cleanup_ms,
        })
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let arg = std::env::args().nth(1).ok_or("missing workload")?;
    if arg == "circular-disk" {
        return circular_disk();
    }
    let scan = arg.strip_prefix("prepare-").unwrap_or(&arg);
    if matches!(scan, "scan-compressed" | "scan-raw") {
        return stream_scan(scan, scan != arg);
    }
    if arg == "connections" {
        return shared_connections();
    }
    let case = arg.strip_suffix("-encrypted").unwrap_or(&arg);
    let encoding = CaptureEncoding {
        password: (case != arg).then(|| CapturePassword::new("benchmark-only".into())),
    };
    let (length, piece) = match case {
        "tiny" => (64 * 1024, 64 * 1024),
        "fragmented" => (8 * MIB, 2048),
        "aligned" | "jsonl-small" => (8 * MIB, BODY_CHUNK_BYTES),
        "large" | "jsonl-large" => (128 * MIB, BODY_CHUNK_BYTES),
        "stream" => (8 * MIB, 8 * MIB),
        "jsonl-sse-ids" => (64 * MIB, 16 * 1024),
        "jsonl-headers" => (4 * MIB, 256 * 1024),
        _ => return Err("unknown workload".into()),
    };
    let mut source = sample(length.min(piece.max(BODY_CHUNK_BYTES)));
    let mut file = tempfile::tempfile()?;
    let start = Instant::now();
    let mut writer = CaptureWriter::with_encoding(&mut file, LIMITS, &encoding)?;
    let init_ms = millis(start);
    for i in 0..length / piece {
        let kind = if case == "stream" {
            let payload = std::mem::take(&mut source).into();
            CaptureRecordKind::StreamMessage(StreamMessage::new("server", "binary", payload))
        } else if case == "jsonl-sse-ids" {
            // Alternate definitions with equal, separately allocated IDs.
            // The full run crosses several dictionary resets.
            let mut message = StreamMessage::new("server", "event", Vec::new().into());
            message.event_id = Some(format!("{:0piece$}", i / 2).into());
            CaptureRecordKind::StreamMessage(message)
        } else if case == "jsonl-headers" {
            CaptureRecordKind::ResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                status: 200,
                headers: vec![transmog_capture::CapturedHeader {
                    name: b"X-Recorded".to_vec(),
                    value: Some(source.clone()),
                    original_value_bytes: Some(piece),
                }],
            }
        } else {
            let offset = i * piece % source.len();
            CaptureRecordKind::BodySegment {
                boundary: ExchangeBoundary::ClientResponse,
                byte_count: piece,
                bytes: Some(source[offset..offset + piece].to_vec()),
                truncated: false,
            }
        };
        writer.append(&CaptureRecord {
            sequence: i as u64 + 1,
            exchange_id: 1,
            kind,
        })?;
    }
    let seal = Instant::now();
    writer.seal()?;
    let seal_ms = millis(seal);
    let write_ms = millis(start);
    let stored = writer.bytes_written();
    drop(writer);
    drop(source);
    assert_eq!(stored, file.metadata()?.len());
    file.rewind()?;
    let mut row = serde_json::json!({
        "case": arg, "inputBytes": length, "pieceBytes": piece, "storedBytes": stored,
        "initMs": init_ms, "sealMs": seal_ms, "writeMs": write_ms,
    });
    if case.starts_with("jsonl-") {
        // Match CLI decoding and conversion, excluding destination I/O.
        let start = Instant::now();
        let mut reader = CaptureReader::with_password(
            file,
            CaptureLimits::default(),
            encoding.password.as_ref(),
        )?;
        let report = JsonLinesExporter::new(io::sink()).export_records(reader.records())?;
        row["jsonlMs"] = millis(start).into();
        assert!(reader.sealed() && !reader.truncated_tail());
        row["jsonlBytes"] = report.bytes.into();
        assert_eq!(report.records, length / piece + 1);
    } else {
        indexed_copy(file, &encoding, length / piece, &mut row)?;
    }
    println!("{row}");
    Ok(())
}

fn shared_connections() -> Result<(), Box<dyn Error>> {
    use transmog_core::{
        TlsEvidence,
        performance::{PerformanceEvidence, TransportObservation},
    };
    const COUNT: u64 = 4096;
    let mut evidence = PerformanceEvidence {
        transports: vec![TransportObservation {
            connection_id: "shared-h2".into(),
            leg: "upstream".into(),
            tls: Some(TlsEvidence {
                server_name: Some("example.test".into()),
                offered_ciphers: (0..32)
                    .map(|i| format!("TLS_SYNTHETIC_CIPHER_{i:03}"))
                    .collect(),
                offered_alpn: vec!["h2".into(), "http/1.1".into()],
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut file = tempfile::tempfile()?;
    let start = Instant::now();
    let mut writer = CaptureWriter::new(&mut file, LIMITS)?;
    for id in 1..=COUNT {
        evidence.transports[0].bytes_read = Some(id * 1234);
        writer.append(&CaptureRecord {
            sequence: 1,
            exchange_id: id.into(),
            kind: CaptureRecordKind::Performance(evidence.clone()),
        })?;
    }
    writer.seal()?;
    let write_ms = millis(start);
    let stored = writer.bytes_written();
    drop(writer);
    assert_eq!(stored, file.metadata()?.len());
    file.rewind()?;
    let start = Instant::now();
    let mut reader = CaptureReader::new(&mut file, LIMITS)?;
    let mut samples = 0;
    let mut definitions = 0;
    for record in reader.records() {
        match record?.kind {
            CaptureRecordKind::Performance(value) => {
                samples += 1;
                assert_eq!(value.transports[0].bytes_read, Some(samples * 1234));
                assert_eq!(value.transports[0].tls, evidence.transports[0].tls);
            }
            CaptureRecordKind::Unknown { kind, .. } if kind == "connection-context" => {
                definitions += 1;
            }
            CaptureRecordKind::Seal { .. } => {}
            _ => return Err("unexpected record".into()),
        }
    }
    let read_ms = millis(start);
    assert!(reader.sealed() && samples == COUNT && definitions == 1);
    drop(reader);
    file.rewind()?;
    let start = Instant::now();
    let mut reader = CaptureReader::new(file, LIMITS)?;
    let report = JsonLinesExporter::new(io::sink()).export_records(reader.records())?;
    let jsonl_ms = millis(start);
    assert_eq!(u64::try_from(report.records)?, COUNT + 2);
    println!(
        "{}",
        serde_json::json!({
            "case": "connections", "samples": samples, "storedBytes": stored,
            "writeMs": write_ms, "readMs": read_ms, "jsonlMs": jsonl_ms, "jsonlBytes": report.bytes
        })
    );
    Ok(())
}

fn indexed_copy(
    file: File,
    encoding: &CaptureEncoding,
    count: usize,
    row: &mut serde_json::Value,
) -> Result<(), Box<dyn Error>> {
    let mut input = Counted { file, bytes: 0 };
    let start = Instant::now();
    let mut reader = CaptureReader::with_password(&mut input, LIMITS, encoding.password.as_ref())?;
    row["openMs"] = millis(start).into();
    let start = Instant::now();
    let mut frames = Vec::new();
    while let Some(frame) = reader.read_next_indexed()? {
        if frame.body.is_some() {
            frames.push(frame);
        }
    }
    assert!(reader.sealed());
    assert_eq!(frames.len(), count);
    drop(reader);
    row["indexMs"] = millis(start).into();
    row["openAndIndexReadBytes"] = input.bytes.into();

    // Exercise the per-piece random access used when saving an indexed import.
    input.bytes = 0;
    let mut indexed = IndexedFrameReader::new(&mut input, LIMITS)?;
    let mut output = tempfile::tempfile()?;
    let start = Instant::now();
    let mut copy = CaptureWriter::with_encoding(&mut output, LIMITS, encoding)?;
    for frame in &frames {
        let record = indexed.read_pinned(&frame.codec)?;
        copy.append(&record)?;
    }
    copy.seal()?;
    row["copyMs"] = millis(start).into();
    drop(indexed);
    row["copyReadBytes"] = input.bytes.into();
    drop(copy);

    // Fully validate the new file and compare the digests with the original index.
    output.rewind()?;
    let mut reader = CaptureReader::with_password(output, LIMITS, encoding.password.as_ref())?;
    let start = Instant::now();
    for expected in &frames {
        let actual = reader.read_next()?.ok_or("missing record")?;
        assert_eq!(actual.index, expected.index);
        assert_eq!(actual.body.unwrap().digest, expected.body.unwrap().digest);
    }
    assert!(matches!(
        reader.read_next()?.unwrap().record.kind,
        CaptureRecordKind::Seal { .. }
    ));
    assert!(reader.read_next()?.is_none() && reader.sealed());
    row["scanMs"] = millis(start).into();
    drop(reader);

    // Control: same source, payloads and output policy, one traversal in file order.
    // Both copy timers exclude opening the source and include starting the destination.
    input.rewind()?;
    input.bytes = 0;
    let mut reader = CaptureReader::with_password(&mut input, LIMITS, encoding.password.as_ref())?;
    let output = tempfile::tempfile()?;
    let start = Instant::now();
    let mut copy = CaptureWriter::with_encoding(output, LIMITS, encoding)?;
    for expected in &frames {
        let actual = reader.read_next()?.ok_or("missing source record")?;
        assert_eq!(actual.index, expected.index);
        copy.append(&actual.record)?;
    }
    assert!(matches!(
        reader.read_next()?.unwrap().record.kind,
        CaptureRecordKind::Seal { .. }
    ));
    assert!(reader.read_next()?.is_none() && reader.sealed());
    copy.seal()?;
    row["sequentialCopyMs"] = millis(start).into();
    drop(reader);
    row["sequentialReadWithOpenBytes"] = input.bytes.into();
    Ok(())
}
