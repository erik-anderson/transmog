use super::{
    AppError, AtomicBool, Ordering, SourceReader, Value, invalid, netlog_lines::Stream, unavailable,
};
use crate::netlog_evidence::{NetlogEvent, NetlogRawEvent};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write},
    ops::ControlFlow,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::sync::{Semaphore, SemaphorePermit, TryAcquireError};

#[path = "trace_netlog_table.rs"]
mod table;
pub(super) use table::{
    Rows, Scratch, Table, Writer, f64_at, lower_bound, sort, u32_at, u64_at, word,
};

pub(super) const MAX_PREVIEW_BYTES: usize = 32 * 1024;
const MAX_SPOOL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const ORIGINAL_BLOCK_BYTES: usize = 64 * 1024;
const MAX_RESIDENT_INDEX_BYTES: u64 = (super::MAX_HEAD_BYTES * 2) as u64;
const NETLOG_EVENT_BYTES: u64 = size_of::<Event>() as u64
    + size_of::<u32>() as u64
    + (SEARCH_BLOCK_BYTES / SEARCH_BLOCK_ROWS) as u64;
const EDGE_BYTES: usize = 20;

fn original_block_count(source_length: u64) -> u64 {
    source_length.div_ceil(ORIGINAL_BLOCK_BYTES as u64)
}

// Bound simultaneous import work and background readers across captures.
static WRITER: Semaphore = Semaphore::const_new(1);
static READER: Semaphore = Semaphore::const_new(1);

pub(super) fn import_slot(canceled: &AtomicBool) -> Result<SemaphorePermit<'static>, AppError> {
    acquire_slot(&WRITER, canceled)
}

fn disk(_: io::Error) -> AppError {
    unavailable("The browser log temporary files are full or unavailable")
}

fn acquire_slot(
    slot: &'static Semaphore,
    canceled: &AtomicBool,
) -> Result<SemaphorePermit<'static>, AppError> {
    loop {
        check(canceled)?;
        match slot.try_acquire() {
            Ok(guard) => return Ok(guard),
            Err(TryAcquireError::Closed) => {
                return Err(unavailable("Browser log storage is closed"));
            }
            Err(TryAcquireError::NoPermits) => std::thread::park_timeout(Duration::from_millis(25)),
        }
    }
}

pub(crate) fn check(canceled: &AtomicBool) -> Result<(), AppError> {
    if canceled.load(Ordering::Acquire) {
        Err(unavailable("Trace import canceled"))
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(super) struct MemoryBytes(pub(super) Arc<Vec<u8>>);

impl AsRef<[u8]> for MemoryBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

#[derive(Clone, Copy)]
struct Pointer {
    offset: u32,
    length_and_stream: u32,
}

#[derive(Default)]
struct OriginalHashes {
    blocks: Vec<[u8; 32]>,
    covered_bytes: u64,
}

pub(super) struct OriginalInput {
    source: SourceReader,
    hashes: OriginalHashes,
    block: Sha256,
    block_bytes: usize,
}

impl OriginalInput {
    pub(super) fn new(source: SourceReader) -> Result<Self, AppError> {
        let blocks = original_block_count(source.length());
        check_resident_bytes(blocks * size_of::<[u8; 32]>() as u64)?;
        let mut hashes = OriginalHashes::default();
        hashes
            .blocks
            .try_reserve_exact(usize::try_from(blocks).expect("block count fits usize"))
            .map_err(|_| unavailable("The browser log block hashes could not be allocated"))?;
        Ok(Self {
            source,
            hashes,
            block: Sha256::new(),
            block_bytes: 0,
        })
    }

    pub(super) fn finish(mut self, records: &mut Records) {
        if self.block_bytes != 0 {
            self.hashes.blocks.push(self.block.finalize().into());
        }
        let RecordOutput::Original { hashes, .. } = &mut records.output else {
            unreachable!("only seekable original records use input hashes");
        };
        *hashes = self.hashes;
    }
}

impl Read for OriginalInput {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.source.read(buffer)?;
        self.hashes.covered_bytes += count as u64;
        let mut input = &buffer[..count];
        while !input.is_empty() {
            let block_bytes = input.len().min(ORIGINAL_BLOCK_BYTES - self.block_bytes);
            let (block, remaining) = input.split_at(block_bytes);
            self.block.update(block);
            self.block_bytes += block_bytes;
            if self.block_bytes == ORIGINAL_BLOCK_BYTES {
                self.hashes.blocks.push(self.block.finalize_reset().into());
                self.block_bytes = 0;
            }
            input = remaining;
        }
        Ok(count)
    }
}

enum RecordOutput {
    Original {
        source: SourceReader,
        bom: u64,
        pointers: Vec<Pointer>,
        hashes: OriginalHashes,
    },
    Memory(Vec<u8>),
    Disk(BufWriter<File>, Arc<TempDir>),
}

type ClosedRecords = (RawRecords, Vec<Pointer>, Option<Arc<TempDir>>);

pub(super) struct Records {
    output: RecordOutput,
    length: u64,
    netlog_count: usize,
}

impl Records {
    pub(super) fn original(source: SourceReader, bom: u64) -> Self {
        Self {
            output: RecordOutput::Original {
                source,
                bom,
                pointers: Vec::new(),
                hashes: OriginalHashes::default(),
            },
            length: 0,
            netlog_count: 0,
        }
    }

    pub(super) fn select(disk_allowed: bool) -> Result<Self, AppError> {
        if disk_allowed {
            Self::disk()
        } else {
            Ok(Self::memory())
        }
    }

    pub(super) fn memory() -> Self {
        Self {
            output: RecordOutput::Memory(Vec::new()),
            length: 0,
            netlog_count: 0,
        }
    }

    pub(super) fn disk() -> Result<Self, AppError> {
        let directory = Arc::new(
            tempfile::Builder::new()
                .prefix("transmog-netlog-")
                .tempdir()
                .map_err(disk)?,
        );
        let output = BufWriter::with_capacity(
            64 * 1024,
            File::create(directory.path().join("events")).map_err(disk)?,
        );
        Ok(Self {
            output: RecordOutput::Disk(output, directory),
            length: 0,
            netlog_count: 0,
        })
    }

    pub(super) fn append(
        &mut self,
        stream: Stream,
        offset: u64,
        raw: &str,
    ) -> Result<(), AppError> {
        let length =
            u32::try_from(raw.len()).map_err(|_| invalid("Browser log record is too large"))?;
        self.length += u64::from(length) + 5;
        if self.length > MAX_SPOOL_BYTES {
            return Err(invalid(
                "The browser log exceeds its temporary record byte limit",
            ));
        }
        self.netlog_count += usize::from(stream == Stream::Netlog);
        let index_bytes = self.netlog_count as u64 * NETLOG_EVENT_BYTES;
        if let RecordOutput::Original {
            source,
            bom,
            pointers,
            ..
        } = &mut self.output
        {
            let offset = u32::try_from(offset + *bom)
                .map_err(|_| invalid("Browser log exceeds the in-memory offset limit"))?;
            let hashes_bytes = original_block_count(source.length()) * size_of::<[u8; 32]>() as u64;
            reserve_index(pointers, 1, index_bytes + hashes_bytes)?;
            pointers.push(Pointer {
                offset,
                length_and_stream: length | ((stream as u32) << 31),
            });
            return Ok(());
        }
        let writer: &mut dyn Write = match &mut self.output {
            RecordOutput::Memory(buffer) => {
                reserve_index(buffer, raw.len() + 5, index_bytes)?;
                buffer
            }
            RecordOutput::Disk(buffer, _) => buffer,
            RecordOutput::Original { .. } => unreachable!(),
        };
        writer.write_all(&[stream as u8]).map_err(disk)?;
        writer.write_all(&length.to_le_bytes()).map_err(disk)?;
        writer.write_all(raw.as_bytes()).map_err(disk)
    }

    fn close(self) -> Result<ClosedRecords, AppError> {
        let index_bytes = self.netlog_count as u64 * NETLOG_EVENT_BYTES;
        match self.output {
            RecordOutput::Original {
                source,
                mut pointers,
                hashes,
                ..
            } => {
                source.check_file_unchanged().map_err(changed)?;
                let hashes_bytes = (hashes.blocks.capacity() * size_of::<[u8; 32]>()) as u64;
                if index_bytes + hashes_bytes + (pointers.capacity() * size_of::<Pointer>()) as u64
                    > MAX_RESIDENT_INDEX_BYTES
                {
                    pointers.shrink_to_fit();
                }
                Ok((
                    RawRecords::Original {
                        source,
                        blocks: hashes.blocks,
                        covered_bytes: hashes.covered_bytes,
                        invalidated: AtomicBool::new(false),
                    },
                    pointers,
                    None,
                ))
            }
            RecordOutput::Memory(mut buffer) => {
                if index_bytes + buffer.capacity() as u64 > MAX_RESIDENT_INDEX_BYTES {
                    buffer.shrink_to_fit();
                }
                Ok((
                    RawRecords::Memory(MemoryBytes(Arc::new(buffer))),
                    Vec::new(),
                    None,
                ))
            }
            RecordOutput::Disk(mut buffer, directory) => {
                buffer.flush().map_err(disk)?;
                drop(buffer);
                Ok((
                    RawRecords::Disk(directory.clone()),
                    Vec::new(),
                    Some(directory),
                ))
            }
        }
    }

    pub(super) fn finish(self, canceled: &AtomicBool) -> Result<Index, AppError> {
        check(canceled)?;
        let netlog_records = self.netlog_count;
        let (records, pointers, directory) = self.close()?;
        Ok(Index {
            records,
            pointers,
            netlog_records,
            directory,
            trace: None,
            data: None,
        })
    }

    #[cfg(test)]
    pub(super) fn test_first(self) -> Value {
        let (records, pointers, _) = self.close().unwrap();
        let mut scan = Scan::open(&records, &pointers).unwrap();
        let record = scan.next(Stream::Netlog).unwrap().unwrap();
        serde_json::from_slice(&scan.buffer[..record.length]).unwrap()
    }

    #[cfg(test)]
    pub(super) fn test_count(self) -> usize {
        let (records, pointers, _) = self.close().unwrap();
        let mut scan = Scan::open(&records, &pointers).unwrap();
        let mut count = 0;
        while scan.next(Stream::Netlog).unwrap().is_some() {
            count += 1;
        }
        count
    }
}

fn changed(_: io::Error) -> AppError {
    unavailable("The original browser log changed. Open it again to read its events.")
}

pub(super) fn check_resident_bytes(bytes: u64) -> Result<(), AppError> {
    if bytes > MAX_RESIDENT_INDEX_BYTES {
        return Err(AppError::new(
            crate::ErrorCategory::Limit,
            "The browser log exceeds the viewer's combined trace index limit",
            false,
        ));
    }
    Ok(())
}

fn reserve_index<T>(
    rows: &mut Vec<T>,
    additional: usize,
    other_bytes: u64,
) -> Result<(), AppError> {
    let minimum = rows.len() + additional;
    let row_bytes = size_of::<T>() as u64;
    check_resident_bytes(other_bytes + minimum as u64 * row_bytes)?;
    if minimum > rows.capacity() {
        let remaining = MAX_RESIDENT_INDEX_BYTES - other_bytes;
        let limit = usize::try_from(remaining / row_bytes).expect("index fits usize");
        let capacity = (rows.capacity() * 2).min(limit).max(minimum);
        rows.try_reserve_exact(capacity - rows.len())
            .map_err(|_| unavailable("The browser log index could not be allocated"))?;
    }
    Ok(())
}

#[derive(Debug)]
enum RawRecords {
    Original {
        source: SourceReader,
        blocks: Vec<[u8; 32]>,
        covered_bytes: u64,
        invalidated: AtomicBool,
    },
    Memory(MemoryBytes),
    Disk(Arc<TempDir>),
}

pub(super) trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

impl RawRecords {
    fn reader(&self) -> Result<Box<dyn ReadSeek>, AppError> {
        Ok(match self {
            Self::Original { source, .. } => {
                self.check()?;
                Box::new(source.clone())
            }
            Self::Memory(bytes) => Box::new(Cursor::new(bytes.clone())),
            Self::Disk(directory) => {
                Box::new(File::open(directory.path().join("events")).map_err(disk)?)
            }
        })
    }

    fn check(&self) -> Result<(), AppError> {
        if let Self::Original {
            source,
            invalidated,
            ..
        } = self
        {
            if invalidated.load(Ordering::Acquire) {
                return Err(changed(io::ErrorKind::InvalidData.into()));
            }
            if let Err(error) = source.check_file_unchanged() {
                invalidated.store(true, Ordering::Release);
                return Err(changed(error));
            }
        }
        Ok(())
    }

    fn bytes(&self) -> u64 {
        match self {
            Self::Original { blocks, .. } => (blocks.capacity() * size_of::<[u8; 32]>()) as u64,
            Self::Memory(bytes) => bytes.0.capacity() as u64,
            Self::Disk(_) => 0,
        }
    }

    fn verified(&self) -> Result<Box<dyn ReadSeek + '_>, AppError> {
        if let Self::Original {
            source,
            blocks,
            covered_bytes,
            invalidated,
        } = self
        {
            self.check()?;
            return Ok(Box::new(VerifiedOriginal {
                source: source.clone(),
                blocks,
                end: *covered_bytes,
                position: 0,
                cached: None,
                invalidated,
                buffer: vec![0; ORIGINAL_BLOCK_BYTES],
            }));
        }
        self.reader()
    }

    fn read_preview(&self, offset: u64, bytes: &mut [u8]) -> Result<(), AppError> {
        let mut input = self.verified()?;
        let map_error = if matches!(self, Self::Original { .. }) {
            changed
        } else {
            disk
        };
        input.seek(SeekFrom::Start(offset)).map_err(map_error)?;
        input.read_exact(bytes).map_err(map_error)
    }
}

struct VerifiedOriginal<'a> {
    source: SourceReader,
    blocks: &'a [[u8; 32]],
    end: u64,
    position: u64,
    cached: Option<usize>,
    invalidated: &'a AtomicBool,
    buffer: Vec<u8>,
}

impl Read for VerifiedOriginal<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.position >= self.end {
            return Ok(0);
        }
        let block_size = ORIGINAL_BLOCK_BYTES as u64;
        let block_position = self.position / block_size * block_size;
        let block = usize::try_from(block_position / block_size)
            .expect("browser log block index fits usize");
        let size = usize::try_from((self.end - block_position).min(block_size))
            .expect("browser log block size fits usize");
        if self.cached != Some(block) {
            self.source.seek(SeekFrom::Start(block_position))?;
            self.source.read_exact(&mut self.buffer[..size])?;
            let digest: [u8; 32] = Sha256::digest(&self.buffer[..size]).into();
            if self.blocks.get(block) != Some(&digest) {
                self.invalidated.store(true, Ordering::Release);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Original browser log changed",
                ));
            }
            self.cached = Some(block);
        }
        let within = usize::try_from(self.position - block_position)
            .expect("position is within the browser log block");
        let count = output.len().min(size - within);
        output[..count].copy_from_slice(&self.buffer[within..within + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for VerifiedOriginal<'_> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.end.checked_add_signed(offset),
        };
        self.position = position.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Invalid browser log offset")
        })?;
        Ok(self.position)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Range {
    pub(super) offset: u64,
    pub(super) length: usize,
}

pub(super) struct Scan<'a> {
    input: BufReader<Box<dyn ReadSeek + 'a>>,
    originals: Option<std::slice::Iter<'a, Pointer>>,
    position: u64,
    buffer: Vec<u8>,
}

impl<'a> Scan<'a> {
    fn open(records: &'a RawRecords, pointers: &'a [Pointer]) -> Result<Self, AppError> {
        Ok(Self {
            input: BufReader::with_capacity(64 * 1024, records.verified()?),
            originals: matches!(records, RawRecords::Original { .. }).then(|| pointers.iter()),
            position: 0,
            buffer: Vec::new(),
        })
    }

    fn next(&mut self, stream: Stream) -> Result<Option<Range>, AppError> {
        if let Some(originals) = &mut self.originals {
            let Some(pointer) =
                originals.find(|pointer| pointer.length_and_stream >> 31 == stream as u32)
            else {
                return Ok(None);
            };
            let range = Range {
                offset: u64::from(pointer.offset),
                length: (pointer.length_and_stream & (u32::MAX >> 1)) as usize,
            };
            self.buffer.resize(range.length, 0);
            self.input
                .seek_relative(
                    i64::try_from(range.offset - self.position)
                        .expect("record references are ordered"),
                )
                .map_err(changed)?;
            self.input.read_exact(&mut self.buffer).map_err(changed)?;
            self.position = range.offset + range.length as u64;
            return Ok(Some(range));
        }
        loop {
            let mut tag = [0];
            if self.input.read(&mut tag).map_err(disk)? == 0 {
                return Ok(None);
            }
            let mut length = [0; 4];
            self.input.read_exact(&mut length).map_err(disk)?;
            let length = u32::from_le_bytes(length) as usize;
            let offset = self.position + 5;
            self.position = offset + length as u64;
            if tag[0] == stream as u8 {
                self.buffer.resize(length, 0);
                self.input.read_exact(&mut self.buffer).map_err(disk)?;
                return Ok(Some(Range { offset, length }));
            }
            self.input
                .seek(SeekFrom::Start(self.position))
                .map_err(disk)?;
        }
    }

    pub(super) fn records(
        &mut self,
        stream: Stream,
        canceled: &AtomicBool,
        mut visit: impl FnMut(usize, Range, Value) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        let mut index = 0;
        while let Some(range) = self.next(stream)? {
            check(canceled)?;
            let event = serde_json::from_slice(&self.buffer)
                .map_err(|_| invalid("A spooled browser event is invalid"))?;
            visit(index, range, event)?;
            index += 1;
        }
        Ok(())
    }
}

// The source ID and timestamp retain their full widths. A record is at most
// 1 MiB and never empty, leaving 12 bits beside the length for scan flags.
const LENGTH_BITS: u32 = 20;
const LENGTH_MASK: u32 = (1 << LENGTH_BITS) - 1;
const SYNTHETIC: u32 = 1 << 31;
const END_BYTES: usize = 14;
const SEARCH_BLOCK_ROWS: usize = 256;
const SEARCH_BLOCK_BYTES: usize = 256;
const ORDER_BLOCK_ROWS: usize = 256;
const HAS_SOURCE: u16 = 1 << 0;
pub(super) const IS_REQUEST: u16 = 1 << 1;
pub(super) const IS_SOCKET: u16 = 1 << 2;
pub(super) const IS_CONNECTION: u16 = 1 << 3;
pub(super) const HAS_URL: u16 = 1 << 4;
pub(super) const IS_JOB: u16 = 1 << 5;
pub(super) const IS_TRANSPORT: u16 = 1 << 6;
const FAILED: u16 = 1 << 7;
pub(super) const IS_CONTEXT: u16 = 1 << 11;
const CATEGORIES: [&str; 5] = ["other", "request", "dns", "socket", "tls"];

#[derive(Clone, Copy)]
pub(crate) struct Event([u8; 24]);

impl Event {
    fn new(range: Range, source: Option<u64>, time: Option<f64>, flags: u16) -> Self {
        let mut row = [0; 24];
        row[..8].copy_from_slice(&source.unwrap_or_default().to_le_bytes());
        row[8..16].copy_from_slice(&time.unwrap_or(f64::NAN).to_le_bytes());
        let offset = u32::try_from(range.offset).expect("accepted record offsets fit u32");
        row[16..20].copy_from_slice(&offset.to_le_bytes());
        let flags = flags | (u16::from(source.is_some()) * HAS_SOURCE);
        let length = u32::try_from(range.length).expect("accepted record lengths fit u32");
        debug_assert!((1..=LENGTH_MASK + 1).contains(&length));
        row[20..]
            .copy_from_slice(&((length - 1) | (u32::from(flags) << LENGTH_BITS)).to_le_bytes());
        Self(row)
    }

    fn raw_source(self) -> u64 {
        u64_at(&self.0, 0)
    }

    pub(crate) fn source(self) -> Option<u64> {
        (self.flags() & HAS_SOURCE != 0).then(|| self.raw_source())
    }

    pub(crate) fn time(self) -> Option<f64> {
        let time = f64_at(&self.0, 8);
        time.is_finite().then_some(time)
    }

    pub(crate) fn category(self) -> &'static str {
        CATEGORIES[usize::from((self.flags() >> 8) & 7)]
    }

    pub(crate) fn failed(self) -> bool {
        self.flags() & FAILED != 0
    }

    fn flags(self) -> u16 {
        (u32_at(&self.0, 20) >> LENGTH_BITS) as u16
    }

    fn range(self) -> Range {
        Range {
            offset: u64::from(u32_at(&self.0, 16)),
            length: (u32_at(&self.0, 20) & LENGTH_MASK) as usize + 1,
        }
    }
}

pub(super) fn event_flags(category: &str, failed: bool) -> u16 {
    let category = CATEGORIES
        .iter()
        .position(|value| *value == category)
        .unwrap_or_default();
    (u16::try_from(category).expect("category index fits u16") << 8) | (u16::from(failed) * FAILED)
}

pub(super) type Position = (f64, usize);
pub(super) type Setup = (Option<f64>, usize);

pub(super) enum VisitScope {
    Request(std::ops::Range<Option<Position>>),
    Shared(std::ops::Range<Option<Setup>>),
}

fn compare_position(a: Position, b: Position) -> std::cmp::Ordering {
    a.0.partial_cmp(&b.0)
        .expect("finite event ordering")
        .then_with(|| a.1.cmp(&b.1))
}

fn past_setup(time: Option<f64>, record: usize, setup: Option<Setup>) -> bool {
    setup.is_some_and(|(end_time, end_record)| match time.zip(end_time) {
        Some((time, end)) => (time, record) > (end, end_record),
        None => record > end_record,
    })
}

#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) original: String,
    pub(crate) exchange: String,
    pub(crate) source: u64,
    pub(crate) hop: usize,
    pub(crate) start: Position,
    pub(crate) evidence_start: Option<Position>,
    pub(crate) end: Option<Position>,
    pub(crate) ordered_by_time: bool,
    pub(crate) start_time: Option<f64>,
    pub(crate) setup: Option<Setup>,
    pub(crate) status: Option<u16>,
    pub(crate) outcome: Option<usize>,
    pub(crate) response_read_error: Option<usize>,
    pub(crate) observations: String,
    pub(crate) observations_limited: bool,
    pub(crate) diagnostic_observations: bool,
    pub(crate) linked: Vec<u64>,
}

impl Request {
    pub(crate) fn exact(&self, event: Event, record: usize) -> bool {
        if event.source() != Some(self.source) {
            return false;
        }
        self.includes_start(event, record)
    }

    pub(super) fn includes_start(&self, event: Event, record: usize) -> bool {
        let position = event_position(self.ordered_by_time, event.time(), record);
        self.evidence_start.is_none_or(|start| start <= position)
            && self.end.is_none_or(|end| position < end)
    }

    pub(crate) fn shared(&self, event: Event, record: usize) -> bool {
        event
            .source()
            .is_some_and(|source| self.linked.binary_search(&source).is_ok())
            && !past_setup(event.time(), record, self.setup)
    }

    pub(crate) fn includes_span_end(&self, end_time: f64, record: usize, shared: bool) -> bool {
        if shared {
            return !past_setup(Some(end_time), record, self.setup);
        }
        self.end
            .is_none_or(|end| event_position(self.ordered_by_time, Some(end_time), record) < end)
    }
}

fn event_position(timed: bool, time: Option<f64>, record: usize) -> Position {
    (if timed { time.unwrap_or_default() } else { 0.0 }, record)
}

#[derive(Debug, Default)]
pub(crate) struct Requests {
    ordered: Vec<Request>,
    by_original: BTreeMap<String, usize>,
    by_link: BTreeMap<u64, Vec<usize>>,
    by_read_error: BTreeMap<usize, Option<usize>>,
    by_endpoint_link: BTreeMap<usize, usize>,
    payload_bytes: u64,
}

impl Requests {
    pub(super) fn push(
        &mut self,
        mut request: Request,
        endpoint_links: [Option<usize>; 2],
        other_bytes: u64,
    ) -> Result<(), AppError> {
        let read_error_bytes = request
            .response_read_error
            .map_or(0, |_| size_of::<(usize, Option<usize>)>());
        let payload = size_of::<Request>()
            + request.original.capacity()
            + request.original.len()
            + request.exchange.capacity()
            + request.observations.capacity()
            + request.linked.capacity() * size_of::<u64>()
            + request.linked.len() * size_of::<usize>()
            + read_error_bytes
            + endpoint_links.iter().flatten().count() * size_of::<(usize, usize)>();
        let payload_bytes = self.payload_bytes + payload as u64;
        check_resident_bytes(other_bytes.saturating_add(payload_bytes))?;
        let index = self.ordered.len();
        request.linked.sort_unstable();
        for source in &request.linked {
            self.by_link.entry(*source).or_default().push(index);
        }
        if let Some(record) = request.response_read_error {
            // Inconsistent capture records cannot prove a unique owner.
            self.by_read_error
                .entry(record)
                .and_modify(|owner| *owner = None)
                .or_insert(Some(index));
        }
        for record in endpoint_links.into_iter().flatten() {
            self.by_endpoint_link.insert(record, index);
        }
        self.by_original.insert(request.original.clone(), index);
        self.ordered.push(request);
        self.payload_bytes = payload_bytes;
        Ok(())
    }

    pub(super) fn payload_bytes(&self) -> u64 {
        self.payload_bytes
    }

    pub(super) fn finish(&mut self) {
        for links in self.by_link.values_mut() {
            links.sort_unstable_by_key(|index| &self.ordered[*index].original);
        }
    }

    pub(crate) fn get(&self, original: &str) -> Option<&Request> {
        self.by_original
            .get(original)
            .map(|index| &self.ordered[*index])
    }

    fn own(&self, source: u64) -> &[Request] {
        let first = self
            .ordered
            .partition_point(|request| request.source < source);
        let last = self
            .ordered
            .partition_point(|request| request.source <= source);
        &self.ordered[first..last]
    }

    pub(crate) fn exact(&self, source: u64, event: Event, record: usize) -> Option<&Request> {
        if let Some(owner) = self.read_error_owner(record) {
            return Some(owner);
        }
        let requests = self.own(source);
        let timed = requests.first()?.ordered_by_time;
        let pos = event_position(timed, event.time(), record);
        let index = requests
            .partition_point(|request| request.evidence_start.is_none_or(|start| start <= pos))
            .checked_sub(1)?;
        Some(&requests[index]).filter(|request| request.exact(event, record))
    }

    pub(crate) fn read_error_owner(&self, record: usize) -> Option<&Request> {
        let index = self.by_read_error.get(&record).copied().flatten()?;
        Some(&self.ordered[index])
    }

    pub(crate) fn endpoint_link(&self, record: usize) -> Option<&Request> {
        self.by_endpoint_link
            .get(&record)
            .map(|index| &self.ordered[*index])
    }

    pub(crate) fn linked(&self, source: u64) -> impl Iterator<Item = &Request> {
        self.by_link
            .get(&source)
            .into_iter()
            .flatten()
            .map(|index| &self.ordered[*index])
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Request> {
        self.ordered.iter()
    }

    fn bytes(&self) -> u64 {
        let rows = self.ordered.capacity() * size_of::<Request>();
        let payload: usize = self
            .ordered
            .iter()
            .map(|request| {
                request.original.capacity()
                    + request.exchange.capacity()
                    + request.observations.capacity()
                    + request.linked.capacity() * size_of::<u64>()
            })
            .sum();
        let by_original: usize = self
            .by_original
            .keys()
            .map(|key| key.capacity() + size_of::<(String, usize)>())
            .sum();
        let by_link: usize = self
            .by_link
            .values()
            .map(|rows| size_of::<(u64, Vec<usize>)>() + rows.capacity() * size_of::<usize>())
            .sum();
        let by_read_error = self.by_read_error.len() * size_of::<(usize, Option<usize>)>();
        let by_endpoint_link = self.by_endpoint_link.len() * size_of::<(usize, usize)>();
        (rows + payload + by_original + by_link + by_read_error + by_endpoint_link) as u64
    }
}

// On disk the source and ordering keys travel with the ordinal so the merge
// never seeks to a different file for each comparison. Memory mode sorts just
// the four-byte ordinals against the original array.
#[derive(Debug)]
enum SourceOrder {
    Memory(Vec<u32>),
    Disk(Table<22>),
}

#[derive(Clone, Copy)]
pub(crate) struct OrderedEvent {
    id: u32,
    source: u64,
    time: f64,
    flags: u16,
}

impl OrderedEvent {
    fn from_event(id: u32, event: Event, time: Option<f64>) -> Self {
        Self {
            id,
            source: event.raw_source(),
            time: time.unwrap_or(f64::NAN),
            flags: event.flags(),
        }
    }

    fn encode(self) -> [u8; 22] {
        let mut row = [0; 22];
        row[..8].copy_from_slice(&self.source.to_le_bytes());
        row[8..16].copy_from_slice(&self.time.to_le_bytes());
        row[16..20].copy_from_slice(&self.id.to_le_bytes());
        row[20..].copy_from_slice(&self.flags.to_le_bytes());
        row
    }

    fn decode(row: &[u8; 22]) -> Self {
        Self {
            id: u32_at(row, 16),
            source: u64_at(row, 0),
            time: f64_at(row, 8),
            flags: u16::from_le_bytes(word(row, 20)),
        }
    }

    pub(crate) fn record(self) -> usize {
        (self.id & !SYNTHETIC) as usize
    }

    pub(crate) fn synthetic(self) -> bool {
        self.id & SYNTHETIC != 0
    }

    pub(crate) fn position(self, ordered_by_time: bool) -> Position {
        event_position(
            ordered_by_time,
            self.time.is_finite().then_some(self.time),
            self.record(),
        )
    }

    fn compare(self, other: Self, timed: bool) -> std::cmp::Ordering {
        compare_position(self.position(timed), other.position(timed))
            .then_with(|| self.synthetic().cmp(&other.synthetic()))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Source {
    pub(super) id: u64,
    pub(super) flags: u16,
    pub(super) first: usize,
    pub(super) timed: bool,
}

impl Source {
    fn new(event: OrderedEvent) -> Self {
        Self {
            id: event.source,
            flags: 0,
            first: event.record(),
            timed: true,
        }
    }

    fn include(&mut self, event: OrderedEvent) {
        if !event.synthetic() {
            self.first = self.first.min(event.record());
            self.timed &= event.time.is_finite();
            self.flags |= event.flags;
        }
    }
}

enum OrderRows<'a> {
    Memory(&'a [u32], &'a [[u8; 24]], &'a [[u8; END_BYTES]]),
    Disk(Rows<'a, 22>),
}

impl OrderRows<'_> {
    fn get(&mut self, index: usize) -> Result<OrderedEvent, AppError> {
        match self {
            Self::Memory(order, events, ends) => Ok(memory_order(order[index], events, ends)),
            Self::Disk(rows) => rows.get(index).map(|row| OrderedEvent::decode(&row)),
        }
    }
}

fn memory_order(id: u32, events: &[[u8; 24]], ends: &[[u8; END_BYTES]]) -> OrderedEvent {
    if id & SYNTHETIC == 0 {
        let event = Event(events[id as usize]);
        OrderedEvent::from_event(id, event, event.time())
    } else {
        let end = ends[(id & !SYNTHETIC) as usize];
        let record = u32_at(&end, 0);
        OrderedEvent {
            id: record | SYNTHETIC,
            source: Event(events[record as usize]).raw_source(),
            time: f64_at(&end, 4),
            flags: u16::from_le_bytes(word(&end, 12)),
        }
    }
}

impl SourceOrder {
    fn len(&self) -> usize {
        match self {
            Self::Memory(rows) => rows.len(),
            Self::Disk(rows) => rows.len(),
        }
    }

    fn reader<'a>(
        &'a self,
        events: &'a Table<24>,
        ends: &'a Table<END_BYTES>,
    ) -> Result<OrderRows<'a>, AppError> {
        match self {
            Self::Memory(order) => {
                let (Table::Memory(events), Table::Memory(ends)) = (events, ends) else {
                    unreachable!("memory source order uses the resident event tables");
                };
                Ok(OrderRows::Memory(order, events, ends))
            }
            Self::Disk(rows) => Ok(OrderRows::Disk(rows.reader()?)),
        }
    }
}

fn summarize_order(
    order: &SourceOrder,
    events: &Table<24>,
    ends: &Table<END_BYTES>,
    directory: Option<&Arc<TempDir>>,
    canceled: &AtomicBool,
) -> Result<Table<7>, AppError> {
    let count = order.len();
    let mut rows = order.reader(events, ends)?;
    let mut blocks = Writer::new(directory, count.div_ceil(ORDER_BLOCK_ROWS))?;
    for start in (0..count).step_by(ORDER_BLOCK_ROWS) {
        check(canceled)?;
        let mut flags = 0_u16;
        let mut first = u32::MAX;
        let mut timed = true;
        for index in start..count.min(start + ORDER_BLOCK_ROWS) {
            let event = rows.get(index)?;
            flags |= event.flags;
            if !event.synthetic() {
                first = first.min(event.id);
                timed &= event.time.is_finite();
            }
        }
        let mut row = [0; 7];
        row[..2].copy_from_slice(&flags.to_le_bytes());
        row[2..6].copy_from_slice(&first.to_le_bytes());
        row[6] = u8::from(timed);
        blocks.push(row)?;
    }
    blocks.finish()
}

pub(super) struct Sources<'a> {
    rows: OrderRows<'a>,
    next: usize,
    len: usize,
}

impl Sources<'_> {
    pub(super) fn next(&mut self, canceled: &AtomicBool) -> Result<Option<Source>, AppError> {
        if self.next == self.len {
            return Ok(None);
        }
        let mut source = Source::new(self.rows.get(self.next)?);
        while self.next < self.len {
            if self.next.is_multiple_of(4096) {
                check(canceled)?;
            }
            let event = self.rows.get(self.next)?;
            if event.source != source.id {
                break;
            }
            source.include(event);
            self.next += 1;
        }
        Ok(Some(source))
    }
}

pub(super) struct EventWriter {
    events: Writer<24>,
    disk_order: Option<Writer<22>>,
    ends: Writer<END_BYTES>,
    edges: Writer<EDGE_BYTES>,
    base_resident_bytes: u64,
    search: Writer<SEARCH_BLOCK_BYTES>,
    search_block: SearchMask,
    search_text: String,
    pending_search_rows: usize,
}

impl EventWriter {
    pub(super) fn event(
        &mut self,
        record: usize,
        range: Range,
        event: &NetlogEvent,
        synthetic: bool,
        flags: u16,
    ) -> Result<(), AppError> {
        let record = u32::try_from(record)
            .ok()
            .filter(|id| *id < SYNTHETIC)
            .ok_or_else(|| invalid("The browser log exceeds its record count limit"))?;
        let meta = Event::new(range, event.source_id, event.timestamp_ms, flags);
        if synthetic {
            let mut end = [0; END_BYTES];
            end[..4].copy_from_slice(&record.to_le_bytes());
            end[4..12].copy_from_slice(&event.timestamp_ms.unwrap_or(f64::NAN).to_le_bytes());
            end[12..].copy_from_slice(&meta.flags().to_le_bytes());
            self.ends.push(end)?;
        } else {
            self.events.push(meta.0)?;
            event.searchable_text(&mut self.search_text);
            self.search_block.add(&self.search_text);
            self.pending_search_rows += 1;
            if self.pending_search_rows == SEARCH_BLOCK_ROWS {
                self.flush_search_block()?;
            }
        }
        if let Some(writer) = &mut self.disk_order
            && event.source_id.is_some()
        {
            let id = record | (if synthetic { SYNTHETIC } else { 0 });
            writer.push(OrderedEvent::from_event(id, meta, event.timestamp_ms).encode())?;
        }
        Ok(())
    }

    pub(super) fn edge(
        &mut self,
        source: u64,
        related: u64,
        record: usize,
    ) -> Result<(), AppError> {
        let mut row = [0; EDGE_BYTES];
        row[..8].copy_from_slice(&source.to_le_bytes());
        row[8..16].copy_from_slice(&related.to_le_bytes());
        row[16..].copy_from_slice(
            &u32::try_from(record)
                .expect("indexed record fits u32")
                .to_le_bytes(),
        );
        if let Writer::Memory(edges) = &mut self.edges {
            reserve_index(edges, 1, self.base_resident_bytes)?;
        }
        self.edges.push(row)
    }

    fn flush_search_block(&mut self) -> Result<(), AppError> {
        if self.pending_search_rows != 0 {
            self.search.push(self.search_block.0)?;
            self.search_block.0.fill(0);
            self.pending_search_rows = 0;
        }
        Ok(())
    }
}

// Trigrams form a prefilter. Each block costs one byte per record, and
// candidate records still go through the exact projected substring test.
struct SearchMask([u8; SEARCH_BLOCK_BYTES]);

impl SearchMask {
    const fn empty() -> Self {
        Self([0; SEARCH_BLOCK_BYTES])
    }

    fn add(&mut self, text: &str) {
        for field in text.as_bytes().split(|byte| *byte == 0) {
            for trigram in field.windows(3) {
                let key = u32::from_le_bytes([trigram[0], trigram[1], trigram[2], 0]);
                let bit = (key.wrapping_mul(0x9e37_79b9) >> 21) as usize;
                self.0[bit / 8] |= 1 << (bit % 8);
            }
        }
    }
}

pub(crate) struct SearchBlocks<'a> {
    rows: Rows<'a, SEARCH_BLOCK_BYTES>,
    query: SearchMask,
    cached: Option<(usize, bool)>,
}

impl SearchBlocks<'_> {
    pub(crate) fn could_match(&mut self, record: usize) -> Result<bool, AppError> {
        let block = record / SEARCH_BLOCK_ROWS;
        if let Some((cached, matches)) = self.cached
            && block == cached
        {
            return Ok(matches);
        }
        let row = self.rows.get(block)?;
        let matches = row
            .iter()
            .zip(self.query.0)
            .all(|(&field, query)| field & query == query);
        self.cached = Some((block, matches));
        Ok(matches)
    }
}

#[derive(Debug)]
struct EventData {
    events: Table<24>,
    ends: Table<END_BYTES>,
    order: SourceOrder,
    order_blocks: Table<7>,
    edges: Table<EDGE_BYTES>,
    search: Table<SEARCH_BLOCK_BYTES>,
}

fn source_order(
    events: &Table<24>,
    ends: &Table<END_BYTES>,
    candidates: Option<Writer<22>>,
    directory: Option<&Arc<TempDir>>,
    canceled: &AtomicBool,
) -> Result<SourceOrder, AppError> {
    if let (Table::Memory(events), Table::Memory(ends)) = (events, ends) {
        let mut order = Vec::new();
        order
            .try_reserve_exact(events.len() + ends.len())
            .map_err(|_| unavailable("The browser log source order could not be allocated"))?;
        order.extend(events.iter().enumerate().filter_map(|(index, meta)| {
            Event(*meta)
                .source()
                .map(|_| u32::try_from(index).expect("indexed record fits u32"))
        }));
        order.extend(
            (0..ends.len())
                .map(|index| u32::try_from(index).expect("indexed record fits u32") | SYNTHETIC),
        );
        order.sort_unstable_by_key(|id| {
            let event = memory_order(*id, events, ends);
            (event.source, event.record(), event.synthetic())
        });
        let mut first = 0;
        while first < order.len() {
            check(canceled)?;
            let start = memory_order(order[first], events, ends);
            let mut stop = first + 1;
            let mut timed = start.time.is_finite();
            while stop < order.len() {
                if stop.is_multiple_of(4096) {
                    check(canceled)?;
                }
                let event = memory_order(order[stop], events, ends);
                if event.source != start.source {
                    break;
                }
                timed &= event.time.is_finite();
                stop += 1;
            }
            if timed {
                order[first..stop].sort_unstable_by(|a, b| {
                    memory_order(*a, events, ends).compare(memory_order(*b, events, ends), true)
                });
            }
            first = stop;
        }
        return Ok(SourceOrder::Memory(order));
    }

    let candidates = candidates
        .expect("disk import has source ordering keys")
        .finish()?;
    let by_source = sort(candidates, directory, canceled, |a, b| {
        let a = OrderedEvent::decode(a);
        let b = OrderedEvent::decode(b);
        (a.source, a.record(), a.synthetic()).cmp(&(b.source, b.record(), b.synthetic()))
    })?;
    let mut ordered = Writer::new(directory, 0)?;
    let mut groups = Sources {
        rows: OrderRows::Disk(by_source.reader()?),
        next: 0,
        len: by_source.len(),
    };
    let mut input = by_source.reader()?;
    let mut first = 0;
    while let Some(source) = groups.next(canceled)? {
        for index in first..groups.next {
            if index.is_multiple_of(4096) {
                check(canceled)?;
            }
            let mut row = input.get(index)?;
            if !source.timed {
                // Keep the missing-time marker. The comparator treats all
                // other timestamps in an untimed group as zero.
                let time = f64_at(&row, 8);
                row[8..16].copy_from_slice(
                    &if time.is_finite() { 0.0_f64 } else { f64::NAN }.to_le_bytes(),
                );
            }
            ordered.push(row)?;
        }
        first = groups.next;
    }
    drop(input);
    drop(groups);
    drop(by_source);
    let ordered = sort(ordered.finish()?, directory, canceled, |a, b| {
        let a = OrderedEvent::decode(a);
        let b = OrderedEvent::decode(b);
        a.source.cmp(&b.source).then_with(|| a.compare(b, true))
    })?;
    Ok(SourceOrder::Disk(ordered))
}

impl EventData {
    fn read<'a>(
        &'a self,
        raw: &'a RawRecords,
        trace: Option<&'a super::netlog_events::Trace>,
        constants: &'a Value,
        canceled: &'a AtomicBool,
    ) -> Result<Reader<'a>, AppError> {
        Ok(Reader {
            data: self,
            events: self.events.reader()?,
            ends: self.ends.reader()?,
            input: BufReader::with_capacity(64 * 1024, raw.verified()?),
            buffer: Vec::new(),
            names: super::netlog::Names::new(constants),
            trace: trace.map(super::netlog_events::Trace::reader).transpose()?,
            canceled,
        })
    }

    fn bytes(&self) -> u64 {
        self.events.bytes()
            + self.ends.bytes()
            + self.order_blocks.bytes()
            + self.edges.bytes()
            + self.search.bytes()
            + match &self.order {
                SourceOrder::Memory(rows) => (rows.capacity() * size_of::<u32>()) as u64,
                SourceOrder::Disk(rows) => rows.bytes(),
            }
    }
}

pub(crate) struct Reader<'a> {
    data: &'a EventData,
    events: Rows<'a, 24>,
    ends: Rows<'a, END_BYTES>,
    input: BufReader<Box<dyn ReadSeek + 'a>>,
    buffer: Vec<u8>,
    names: super::netlog::Names<'a>,
    trace: Option<super::netlog_events::TraceReader<'a>>,
    canceled: &'a AtomicBool,
}

impl<'a> Reader<'a> {
    pub(crate) fn check(&self) -> Result<(), AppError> {
        check(self.canceled)
    }

    pub(crate) fn len(&self) -> usize {
        self.data.events.len()
    }

    pub(crate) fn meta(&mut self, record: usize) -> Result<Event, AppError> {
        self.events.get(record).map(Event)
    }

    pub(crate) fn search_blocks(&self, text: &str) -> Result<Option<SearchBlocks<'a>>, AppError> {
        if text.len() < 3 {
            return Ok(None);
        }
        let mut query = SearchMask::empty();
        query.add(text);
        Ok(Some(SearchBlocks {
            rows: self.data.search.reader()?,
            query,
            cached: None,
        }))
    }

    pub(crate) fn projection(
        &mut self,
        record: usize,
        meta: Event,
    ) -> Result<NetlogEvent, AppError> {
        let (value, original) = self.value(record, meta.range(), false)?;
        Ok(super::netlog::project_record(
            &self.names,
            record,
            original,
            &value,
        ))
    }

    pub(super) fn value(
        &mut self,
        record: usize,
        range: Range,
        synthetic: bool,
    ) -> Result<(Value, Option<usize>), AppError> {
        let raw = read_range(&mut self.input, range, &mut self.buffer)?;
        match &mut self.trace {
            None => Ok((raw, None)),
            Some(trace) => trace
                .reconstruct(&mut self.input, record, raw, synthetic)
                .map(|(value, original)| (value, Some(original))),
        }
    }

    pub(crate) fn end_time(&mut self, record: usize) -> Result<Option<f64>, AppError> {
        let count = self.data.ends.len();
        let index = lower_bound(0..count, |row| {
            Ok((u32_at(&self.ends.get(row)?, 0) as usize) < record)
        })?;
        if index == count {
            return Ok(None);
        }
        let row = self.ends.get(index)?;
        Ok((u32_at(&row, 0) as usize == record).then(|| f64_at(&row, 4)))
    }

    pub(crate) fn ordered(
        &self,
        source: u64,
        timed: bool,
        start: Option<Position>,
        filter: OrderFilter,
    ) -> Result<Ordered<'a>, AppError> {
        // The cursor borrows the immutable arrays, independently of the
        // reader's mutable record buffer.
        let count = self.data.order.len();
        let mut rows = self.data.order.reader(&self.data.events, &self.data.ends)?;
        let first = lower_bound(0..count, |index| {
            let event = rows.get(index)?;
            Ok(event.source < source
                || (event.source == source
                    && start.is_some_and(|start| event.position(timed) < start)))
        })?;
        let end = lower_bound(first..count, |index| Ok(rows.get(index)?.source <= source))?;
        Ok(Ordered {
            rows,
            blocks: (!matches!(filter, OrderFilter::All))
                .then(|| self.data.order_blocks.reader())
                .transpose()?,
            matching_block: None,
            next: first,
            end,
            filter,
            canceled: self.canceled,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) enum OrderFilter {
    All,
    RequestStart,
    Transport,
    Context,
    Failure,
}

impl OrderFilter {
    fn matches(self, flags: u16) -> bool {
        match self {
            Self::All => true,
            Self::RequestStart => flags & HAS_URL != 0,
            Self::Transport => flags & IS_TRANSPORT != 0,
            Self::Context => flags & IS_CONTEXT != 0,
            Self::Failure => flags & FAILED != 0,
        }
    }
}

pub(crate) struct Ordered<'a> {
    rows: OrderRows<'a>,
    blocks: Option<Rows<'a, 7>>,
    matching_block: Option<usize>,
    next: usize,
    end: usize,
    filter: OrderFilter,
    canceled: &'a AtomicBool,
}

impl Ordered<'_> {
    pub(crate) fn next(&mut self) -> Result<Option<OrderedEvent>, AppError> {
        while self.next < self.end {
            let block = self.next / ORDER_BLOCK_ROWS;
            if self.next.is_multiple_of(1024) {
                check(self.canceled)?;
            }
            if let Some(blocks) = &mut self.blocks
                && self.matching_block != Some(block)
            {
                let flags = u16::from_le_bytes(word(&blocks.get(block)?, 0));
                if !self.filter.matches(flags) {
                    self.next = (block + 1) * ORDER_BLOCK_ROWS;
                    continue;
                }
                self.matching_block = Some(block);
            }
            let row = self.rows.get(self.next)?;
            self.next += 1;
            if self.filter.matches(row.flags) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

#[derive(Debug)]
pub(crate) struct Lease {
    data: EventData,
    trace: Option<super::netlog_events::Trace>,
    records: RawRecords,
    constants: Value,
    requests: Requests,
    retained_bytes: u64,
    retained_memory_bytes: u64,
}

impl Lease {
    pub(crate) fn retained_bytes(&self) -> u64 {
        self.retained_bytes
    }

    pub(crate) fn retained_memory_bytes(&self) -> u64 {
        self.retained_memory_bytes
    }

    pub(crate) fn requests(&self) -> &Requests {
        &self.requests
    }

    pub(crate) fn read<T>(
        &self,
        canceled: &AtomicBool,
        work: impl FnOnce(&mut Reader<'_>, &Requests) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let _slot = acquire_slot(&READER, canceled)?;
        let mut reader = self.data.read(
            &self.records,
            self.trace.as_ref(),
            &self.constants,
            canceled,
        )?;
        let result = work(&mut reader, &self.requests);
        check(canceled)?;
        self.records.check()?;
        result
    }

    pub(crate) fn preview(
        &self,
        reader: &mut Reader<'_>,
        index: usize,
    ) -> Result<NetlogRawEvent, AppError> {
        if index >= reader.len() {
            return Err(unavailable("Original data is unavailable for this event"));
        }
        let range = reader.meta(index)?.range();
        let truncated = range.length > MAX_PREVIEW_BYTES;
        let mut bytes = vec![0; range.length.min(MAX_PREVIEW_BYTES)];
        self.records.read_preview(range.offset, &mut bytes)?;
        if truncated && let Err(error) = std::str::from_utf8(&bytes) {
            bytes.truncate(error.valid_up_to());
        }
        let json = String::from_utf8(bytes)
            .map_err(|_| invalid("The recorded event has invalid UTF-8"))?;
        Ok(NetlogRawEvent { json, truncated })
    }
}

pub(super) struct Index {
    // Close the index files before the final directory owner on failed imports.
    data: Option<EventData>,
    trace: Option<super::netlog_events::Trace>,
    records: RawRecords,
    pointers: Vec<Pointer>,
    netlog_records: usize,
    directory: Option<Arc<TempDir>>,
}

impl Index {
    pub(super) fn scan(&self) -> Result<Scan<'_>, AppError> {
        Scan::open(&self.records, &self.pointers)
    }

    pub(super) fn records_file(&self) -> Result<Box<dyn ReadSeek + '_>, AppError> {
        self.records.verified()
    }

    pub(super) fn directory(&self) -> Option<&Arc<TempDir>> {
        self.directory.as_ref()
    }

    pub(super) fn resident_record_bytes(&self) -> u64 {
        self.records.bytes() + (self.pointers.capacity() * size_of::<Pointer>()) as u64
    }

    pub(super) fn resident_bytes(&self) -> u64 {
        if self.directory.is_some() {
            return 0;
        }
        self.resident_record_bytes()
            + self.data().bytes()
            + self
                .trace
                .as_ref()
                .map_or(0, super::netlog_events::Trace::bytes)
    }

    pub(super) fn builder(&self) -> Result<EventWriter, AppError> {
        let directory = self.directory();
        let base_resident_bytes =
            self.resident_record_bytes() + self.netlog_records as u64 * NETLOG_EVENT_BYTES;
        if directory.is_none() {
            check_resident_bytes(base_resident_bytes)?;
        }
        Ok(EventWriter {
            events: Writer::new(directory, self.netlog_records)?,
            disk_order: directory
                .map(|directory| Writer::new(Some(directory), 0))
                .transpose()?,
            ends: Writer::new(directory, 0)?,
            edges: Writer::new(directory, 0)?,
            base_resident_bytes,
            search: Writer::new(directory, self.netlog_records.div_ceil(SEARCH_BLOCK_ROWS))?,
            search_block: SearchMask::empty(),
            search_text: String::new(),
            pending_search_rows: 0,
        })
    }

    pub(super) fn finish_events(
        &mut self,
        mut writer: EventWriter,
        trace: Option<super::netlog_events::Trace>,
        canceled: &AtomicBool,
    ) -> Result<(), AppError> {
        self.pointers = Vec::new();
        writer.flush_search_block()?;
        let search = writer.search.finish()?;
        let events = writer.events.finish()?;
        let ends = writer.ends.finish()?;
        let edges = writer.edges.finish()?;
        if self.directory().is_none() {
            let ordered_rows = events.len() + ends.len();
            let order_bytes =
                ordered_rows * size_of::<u32>() + ordered_rows.div_ceil(ORDER_BLOCK_ROWS) * 7;
            check_resident_bytes(
                self.resident_record_bytes()
                    + events.bytes()
                    + ends.bytes()
                    + edges.bytes()
                    + search.bytes()
                    + order_bytes as u64
                    + trace.as_ref().map_or(0, super::netlog_events::Trace::bytes),
            )?;
        }
        let order = source_order(
            &events,
            &ends,
            writer.disk_order,
            self.directory(),
            canceled,
        )?;
        let order_blocks = summarize_order(&order, &events, &ends, self.directory(), canceled)?;
        let edges = sort(edges, self.directory(), canceled, |a, b| {
            (u64_at(a, 0), u64_at(a, 8), u32_at(a, 16)).cmp(&(
                u64_at(b, 0),
                u64_at(b, 8),
                u32_at(b, 16),
            ))
        })?;
        self.data = Some(EventData {
            events,
            ends,
            order,
            order_blocks,
            edges,
            search,
        });
        self.trace = trace;
        Ok(())
    }

    fn data(&self) -> &EventData {
        self.data
            .as_ref()
            .expect("events are indexed before reconstruction")
    }

    pub(super) fn sources(&self) -> Result<Sources<'_>, AppError> {
        let data = self.data();
        Ok(Sources {
            rows: data.order.reader(&data.events, &data.ends)?,
            next: 0,
            len: data.order.len(),
        })
    }

    pub(super) fn source(
        &self,
        id: u64,
        canceled: &AtomicBool,
    ) -> Result<Option<Source>, AppError> {
        let data = self.data();
        let count = data.order.len();
        let mut rows = data.order.reader(&data.events, &data.ends)?;
        let first = lower_bound(0..count, |index| Ok(rows.get(index)?.source < id))?;
        if first == count {
            return Ok(None);
        }
        let head = rows.get(first)?;
        if head.source != id {
            return Ok(None);
        }
        let end = lower_bound(first..count, |index| Ok(rows.get(index)?.source <= id))?;
        let mut source = Source::new(head);
        let mut blocks = data.order_blocks.reader()?;
        let mut index = first;
        while index < end {
            if index.is_multiple_of(1024) {
                check(canceled)?;
            }
            if index.is_multiple_of(ORDER_BLOCK_ROWS) && end - index >= ORDER_BLOCK_ROWS {
                let row = blocks.get(index / ORDER_BLOCK_ROWS)?;
                source.flags |= u16::from_le_bytes(word(&row, 0));
                source.first = source.first.min(u32_at(&row, 2) as usize);
                source.timed &= row[6] != 0;
                index += ORDER_BLOCK_ROWS;
            } else {
                source.include(rows.get(index)?);
                index += 1;
            }
        }
        Ok(Some(source))
    }

    pub(super) fn read<'a>(
        &'a self,
        constants: &'a Value,
        canceled: &'a AtomicBool,
    ) -> Result<Reader<'a>, AppError> {
        self.data()
            .read(&self.records, self.trace.as_ref(), constants, canceled)
    }

    pub(super) fn start(
        &self,
        source: Source,
        reader: &Reader<'_>,
        job: bool,
        after: Option<Position>,
    ) -> Result<Option<(Position, Range)>, AppError> {
        let mut rows = reader.ordered(source.id, source.timed, after, OrderFilter::RequestStart)?;
        let mut metadata = self.data().events.reader()?;
        while let Some(row) = rows.next()? {
            let position = row.position(source.timed);
            if !row.synthetic()
                && row.flags & HAS_URL != 0
                && (row.flags & IS_JOB != 0) == job
                && after.is_none_or(|after| position > after)
            {
                return Ok(Some((position, Event(metadata.get(row.record())?).range())));
            }
        }
        Ok(None)
    }

    pub(super) fn visit(
        &self,
        reader: &mut Reader<'_>,
        source: Source,
        scope: &VisitScope,
        mut visit: impl FnMut(StoredEvent) -> Result<ControlFlow<()>, AppError>,
    ) -> Result<(), AppError> {
        let data = self.data();
        let (start, filter) = match scope {
            VisitScope::Request(range) => (range.start, OrderFilter::All),
            VisitScope::Shared(range) => (
                range.start.and_then(|(time, record)| {
                    time.filter(|_| source.timed).map(|time| (time, record))
                }),
                OrderFilter::Transport,
            ),
        };
        let mut rows = reader.ordered(source.id, source.timed, start, filter)?;
        let mut metadata = data.events.reader()?;
        while let Some(row) = rows.next()? {
            let position = row.position(source.timed);
            match scope {
                VisitScope::Request(range) if range.end.is_some_and(|end| position >= end) => break,
                _ => {}
            }
            let event = Event(metadata.get(row.record())?);
            if let VisitScope::Shared(range) = scope {
                let time = if row.synthetic() {
                    reader.end_time(row.record())?
                } else {
                    event.time()
                };
                if range.start.is_some() && !past_setup(time, row.record(), range.start) {
                    continue;
                }
                if past_setup(time, row.record(), range.end) {
                    if source.timed && range.end.is_some_and(|(time, _)| time.is_some()) {
                        break;
                    }
                    continue;
                }
            }
            let (value, _) = reader.value(row.record(), event.range(), row.synthetic())?;
            if visit(StoredEvent {
                record: row.record(),
                position,
                original_time: event.time(),
                synthetic: row.synthetic(),
                value,
            })?
            .is_break()
            {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn related(
        &self,
        source: u64,
        setup: Option<Setup>,
        limit: usize,
        canceled: &AtomicBool,
    ) -> Result<Vec<u64>, AppError> {
        let data = self.data();
        let mut edges = data.edges.reader()?;
        let mut metadata = data.events.reader()?;
        let mut index = lower_bound(0..data.edges.len(), |index| {
            Ok(u64_at(&edges.get(index)?, 0) < source)
        })?;
        let mut result = Vec::new();
        while index < data.edges.len() && result.len() < limit {
            if index.is_multiple_of(1024) {
                check(canceled)?;
            }
            let row = edges.get(index)?;
            index += 1;
            if u64_at(&row, 0) != source {
                break;
            }
            let related = u64_at(&row, 8);
            let record = u32_at(&row, 16) as usize;
            if result.last() != Some(&related)
                && !past_setup(Event(metadata.get(record)?).time(), record, setup)
            {
                result.push(related);
            }
        }
        Ok(result)
    }

    pub(super) fn seal(self, constants: &Value, requests: Requests) -> Result<Lease, AppError> {
        self.records.check()?;
        let data = self.data.expect("events are indexed before publication");
        let raw_bytes = match &self.records {
            RawRecords::Disk(directory) => std::fs::metadata(directory.path().join("events"))
                .map_err(disk)?
                .len(),
            raw => raw.bytes(),
        };
        let constants = super::netlog::Names::event_constants(constants);
        let resident_metadata = super::super::json_heap_bytes(&constants) as u64 + requests.bytes();
        let retained_bytes = resident_metadata
            + data.bytes()
            + raw_bytes
            + self
                .trace
                .as_ref()
                .map_or(0, super::netlog_events::Trace::bytes);
        let retained_memory_bytes = if matches!(&self.records, RawRecords::Disk(_)) {
            resident_metadata
        } else {
            retained_bytes
        };
        check_resident_bytes(retained_memory_bytes)?;
        Ok(Lease {
            records: self.records,
            data,
            trace: self.trace,
            constants,
            requests,
            retained_bytes,
            retained_memory_bytes,
        })
    }
}

pub(super) struct StoredEvent {
    pub(super) record: usize,
    pub(super) position: Position,
    pub(super) original_time: Option<f64>,
    pub(super) synthetic: bool,
    pub(super) value: Value,
}

pub(super) fn read_range(
    input: &mut BufReader<impl Read + Seek>,
    range: Range,
    buffer: &mut Vec<u8>,
) -> Result<Value, AppError> {
    // seek_relative keeps the buffered bytes when the next record is nearby.
    let position = input.stream_position().map_err(disk)?;
    input
        .seek_relative(
            i64::try_from(range.offset).expect("the record offset fits i64")
                - i64::try_from(position).expect("the record reader position fits i64"),
        )
        .map_err(disk)?;
    buffer.resize(range.length, 0);
    input.read_exact(buffer).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidData {
            changed(error)
        } else {
            disk(error)
        }
    })?;
    serde_json::from_slice(buffer).map_err(|_| invalid("A spooled browser event is invalid"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netlog_resident_limit_checks_index_before_writing_records() {
        let mut records = Records::memory();
        records.netlog_count = (MAX_RESIDENT_INDEX_BYTES / NETLOG_EVENT_BYTES) as usize;
        let error = records.append(Stream::Netlog, 0, "{}").unwrap_err();
        assert!(matches!(error.category, crate::ErrorCategory::Limit));
        assert!(matches!(records.output, RecordOutput::Memory(bytes) if bytes.is_empty()));
    }

    #[test]
    fn netlog_dependency_growth_stays_within_the_remaining_index_budget() {
        let index = Records::memory().finish(&AtomicBool::default()).unwrap();
        let mut writer = index.builder().unwrap();
        writer.base_resident_bytes = MAX_RESIDENT_INDEX_BYTES - (3 * EDGE_BYTES) as u64;
        for record in 0..3 {
            writer.edge(1, 2, record).unwrap();
        }
        let error = writer.edge(1, 2, 3).unwrap_err();
        assert_eq!(error.category, crate::ErrorCategory::Limit);
        assert_eq!(writer.edges.finish().unwrap().len(), 3);
    }

    #[test]
    fn netlog_index_rejects_an_original_changed_after_the_initial_read() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"{}").unwrap();
        let source = SourceReader::new(file.reopen().unwrap()).unwrap();
        let mut input = OriginalInput::new(source.clone()).unwrap();
        let mut records = Records::original(source, 0);
        let mut raw = String::new();
        input.read_to_string(&mut raw).unwrap();
        records.append(Stream::Netlog, 0, &raw).unwrap();
        input.finish(&mut records);

        let modified = file.as_file().metadata().unwrap().modified().unwrap();
        file.rewind().unwrap();
        file.write_all(b"[]").unwrap();
        file.as_file()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();

        let canceled = AtomicBool::default();
        let index = records.finish(&canceled).unwrap();
        let error = index
            .scan()
            .unwrap()
            .records(Stream::Netlog, &canceled, |_, _, _| Ok(()))
            .unwrap_err();
        assert!(error.message.contains("changed"));
    }

    #[test]
    fn netlog_temporary_files_follow_the_last_capture_lease() {
        let stop = AtomicBool::new(false);
        let mut index = Records::disk().unwrap().finish(&stop).unwrap();
        let path = index.directory().unwrap().path().to_owned();
        let writer = index.builder().unwrap();
        index.finish_events(writer, None, &stop).unwrap();
        let capture = Arc::new(index.seal(&Value::Null, Requests::default()).unwrap());
        let reader = capture.clone();
        let undo = capture.clone();
        drop(capture);
        assert!(path.exists());
        drop(reader);
        assert!(path.exists());
        drop(undo);
        assert!(!path.exists());
    }

    #[test]
    fn netlog_retains_and_charges_only_event_lookup_tables() {
        let canceled = AtomicBool::default();
        let constants = serde_json::json!({
            "clientInfo": {"version": "123"},
            "logEventTypes": {"TCP_CONNECT": "42", "ignored": [0, 1]},
            "logSourceType": {"SOCKET": 5},
            "logEventPhase": {"PHASE_END": 2},
            "netError": {"ERR_CONNECTION_REFUSED": -102},
        });
        let expected = serde_json::json!({
            "logEventTypes": {"TCP_CONNECT": 42},
            "logSourceType": {"SOCKET": 5},
            "logEventPhase": {"PHASE_END": 2},
            "netError": {"ERR_CONNECTION_REFUSED": -102},
        });
        let expected_bytes = super::super::super::json_heap_bytes(&expected) as u64;
        for temporary in [false, true] {
            let mut index = Records::select(temporary)
                .unwrap()
                .finish(&canceled)
                .unwrap();
            let writer = index.builder().unwrap();
            index.finish_events(writer, None, &canceled).unwrap();
            let lease = index.seal(&constants, Requests::default()).unwrap();
            assert_eq!(lease.constants, expected);
            assert_eq!(lease.retained_bytes(), expected_bytes);
            assert_eq!(lease.retained_memory_bytes(), expected_bytes);
        }
    }
}
