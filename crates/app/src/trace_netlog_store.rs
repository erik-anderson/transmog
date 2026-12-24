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
use table::allocation;
pub(super) use table::{
    Rows, Scratch, Table, Writer, f64_at, lower_bound, sort, sort_memory, u64_at, usize_at, word,
};

pub(super) const MAX_PREVIEW_BYTES: usize = 32 * 1024;
const ORIGINAL_BLOCK_BYTES: usize = 64 * 1024;
const EDGE_BYTES: usize = 24;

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
    range: Range,
    stream: Stream,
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
        let blocks = usize::try_from(blocks)
            .map_err(|_| unavailable("The browser log block hashes could not be allocated"))?;
        let mut hashes = OriginalHashes::default();
        hashes
            .blocks
            .try_reserve_exact(blocks)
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
            netlog_count: 0,
        })
    }

    pub(super) fn append(
        &mut self,
        stream: Stream,
        offset: u64,
        raw: &str,
    ) -> Result<(), AppError> {
        self.netlog_count += usize::from(stream == Stream::Netlog);
        if let RecordOutput::Original { bom, pointers, .. } = &mut self.output {
            pointers.try_reserve(1).map_err(allocation)?;
            pointers.push(Pointer {
                range: Range {
                    offset: offset + *bom,
                    length: raw.len(),
                },
                stream,
            });
            return Ok(());
        }
        let length = raw.len() as u64;
        let writer: &mut dyn Write = match &mut self.output {
            RecordOutput::Memory(buffer) => {
                buffer
                    .try_reserve(1 + size_of::<u64>() + raw.len())
                    .map_err(allocation)?;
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
        match self.output {
            RecordOutput::Original {
                source,
                pointers,
                hashes,
                ..
            } => {
                source.check_file_unchanged().map_err(changed)?;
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
            RecordOutput::Memory(buffer) => Ok((
                RawRecords::Memory(MemoryBytes(Arc::new(buffer))),
                Vec::new(),
                None,
            )),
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
        let record = scan
            .next(Stream::Netlog, &AtomicBool::default())
            .unwrap()
            .unwrap();
        serde_json::from_slice(&scan.buffer[..record.length]).unwrap()
    }

    #[cfg(test)]
    pub(super) fn test_count(self) -> usize {
        let (records, pointers, _) = self.close().unwrap();
        let mut scan = Scan::open(&records, &pointers).unwrap();
        let mut count = 0;
        let canceled = AtomicBool::default();
        while scan.next(Stream::Netlog, &canceled).unwrap().is_some() {
            count += 1;
        }
        count
    }
}

fn changed(_: io::Error) -> AppError {
    unavailable("The original browser log changed. Open it again to read its events.")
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

    fn next(&mut self, stream: Stream, canceled: &AtomicBool) -> Result<Option<Range>, AppError> {
        check(canceled)?;
        if let Some(originals) = &mut self.originals {
            let mut next = None;
            for pointer in originals {
                if pointer.stream == stream {
                    next = Some(pointer.range);
                    break;
                }
                check(canceled)?;
            }
            let Some(range) = next else {
                return Ok(None);
            };
            self.input
                .seek_relative(
                    i64::try_from(range.offset - self.position)
                        .expect("record references are ordered"),
                )
                .map_err(changed)?;
            fill_record(
                &mut self.input,
                &mut self.buffer,
                range.length,
                canceled,
                changed,
            )?;
            self.position = range.offset + range.length as u64;
            return Ok(Some(range));
        }
        loop {
            check(canceled)?;
            let mut tag = [0];
            if self.input.read(&mut tag).map_err(disk)? == 0 {
                return Ok(None);
            }
            let mut length = [0; size_of::<u64>()];
            self.input.read_exact(&mut length).map_err(disk)?;
            let length = usize::try_from(u64::from_le_bytes(length))
                .map_err(|_| invalid("The spooled browser event cannot fit in memory"))?;
            let offset = self.position + 1 + size_of::<u64>() as u64;
            self.position = offset + length as u64;
            if tag[0] == stream as u8 {
                fill_record(&mut self.input, &mut self.buffer, length, canceled, disk)?;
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
        while let Some(range) = self.next(stream, canceled)? {
            let event = decode_record(&self.buffer, canceled)?;
            visit(index, range, event)?;
            index += 1;
        }
        Ok(())
    }
}

const EVENT_BYTES: usize = 34;
const ORDERED_EVENT_BYTES: usize = 26;
const ORDER_BLOCK_BYTES: usize = 11;
const END_BYTES: usize = 18;
const SYNTHETIC: u64 = 1 << 63;
const SEARCH_BLOCK_ROWS: usize = 256;
const SEARCH_BLOCK_BYTES: usize = 256;
const ORDER_BLOCK_ROWS: usize = 256;
pub(super) const HAS_DETAILS: u16 = 1 << 15;
const HAS_SOURCE: u16 = 1 << 0;
pub(super) const IS_REQUEST: u16 = 1 << 1;
pub(super) const IS_SOCKET: u16 = 1 << 2;
pub(super) const IS_CONNECTION: u16 = 1 << 3;
pub(super) const HAS_URL: u16 = 1 << 4;
pub(super) const IS_JOB: u16 = 1 << 5;
pub(super) const IS_TRANSPORT: u16 = 1 << 6;
const FAILED: u16 = 1 << 7;
pub(super) const HAS_ACTIVITY: u16 = 1 << 14;
pub(super) const EARLIER: u16 = 1 << 13;
pub(super) const IS_CONTEXT: u16 = 1 << 11;
// Private to the on-disk source order. Every row of a source shares this bit.
const ORDER_BY_RECORD: u16 = 1 << 12;
const CATEGORIES: [&str; 5] = ["other", "request", "dns", "socket", "tls"];

#[derive(Clone, Copy)]
pub(crate) struct Event([u8; EVENT_BYTES]);

impl Event {
    fn new(range: Range, source: Option<u64>, time: Option<f64>, flags: u16) -> Self {
        let mut row = [0; EVENT_BYTES];
        row[..8].copy_from_slice(&source.unwrap_or_default().to_le_bytes());
        row[8..16].copy_from_slice(&time.unwrap_or(f64::NAN).to_le_bytes());
        row[16..24].copy_from_slice(&range.offset.to_le_bytes());
        row[24..32].copy_from_slice(&(range.length as u64).to_le_bytes());
        let flags = flags | (u16::from(source.is_some()) * HAS_SOURCE);
        row[32..].copy_from_slice(&flags.to_le_bytes());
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

    pub(crate) fn has_details(self) -> bool {
        self.flags() & HAS_DETAILS != 0
    }

    pub(crate) fn earlier(self) -> bool {
        self.flags() & EARLIER != 0
    }

    pub(crate) fn failed(self) -> bool {
        self.flags() & FAILED != 0
    }

    fn flags(self) -> u16 {
        u16::from_le_bytes(word(&self.0, 32))
    }

    fn range(self) -> Range {
        Range {
            offset: u64_at(&self.0, 16),
            length: usize_at(&self.0, 24),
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
    pub(crate) result_kind: &'static str,
    pub(crate) destination: String,
    pub(crate) original: String,
    pub(crate) exchange: String,
    pub(crate) source: u64,
    pub(crate) hop: usize,
    pub(crate) host: Option<String>,
    pub(crate) start: Position,
    pub(crate) evidence_start: Option<Position>,
    pub(crate) end: Option<Position>,
    pub(crate) ordered_by_time: bool,
    pub(crate) start_time: Option<f64>,
    pub(crate) setup: Option<Setup>,
    pub(crate) status: Option<u16>,
    pub(crate) cached: bool,
    pub(crate) outcome: Option<usize>,
    pub(crate) sent_headers: Option<usize>,
    pub(crate) received_headers: Option<usize>,
    pub(crate) response_read_error: Option<usize>,
    pub(crate) observations: String,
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
    pub(super) fn push(&mut self, mut request: Request, endpoint_links: [Option<usize>; 2]) {
        let read_error_bytes = request
            .response_read_error
            .map_or(0, |_| size_of::<(usize, Option<usize>)>());
        let payload = size_of::<Request>()
            + request.original.capacity()
            + request.original.len()
            + request.destination.capacity()
            + request.host.as_ref().map_or(0, String::capacity)
            + request.exchange.capacity()
            + request.observations.capacity()
            + request.linked.capacity() * size_of::<u64>()
            + request.linked.len() * size_of::<usize>()
            + read_error_bytes
            + endpoint_links.iter().flatten().count() * size_of::<(usize, usize)>();
        let payload_bytes = self.payload_bytes + payload as u64;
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

    pub(crate) fn own(&self, source: u64) -> &[Request] {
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
                    + request.destination.capacity()
                    + request.host.as_ref().map_or(0, String::capacity)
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
// the ordinals against the original array.
#[derive(Debug)]
enum SourceOrder {
    Memory(Vec<u64>),
    Disk(Table<ORDERED_EVENT_BYTES>),
}

#[derive(Clone, Copy)]
pub(crate) struct OrderedEvent {
    id: u64,
    pub(crate) source: u64,
    time: f64,
    flags: u16,
}

impl OrderedEvent {
    fn from_event(id: u64, event: Event, time: Option<f64>) -> Self {
        Self {
            id,
            source: event.raw_source(),
            time: time.unwrap_or(f64::NAN),
            flags: event.flags(),
        }
    }

    fn encode(self) -> [u8; ORDERED_EVENT_BYTES] {
        let mut row = [0; ORDERED_EVENT_BYTES];
        row[..8].copy_from_slice(&self.source.to_le_bytes());
        row[8..16].copy_from_slice(&self.time.to_le_bytes());
        row[16..24].copy_from_slice(&self.id.to_le_bytes());
        row[24..].copy_from_slice(&self.flags.to_le_bytes());
        row
    }

    fn decode(row: &[u8; ORDERED_EVENT_BYTES]) -> Self {
        Self {
            id: u64_at(row, 16),
            source: u64_at(row, 0),
            time: f64_at(row, 8),
            flags: u16::from_le_bytes(word(row, 24)),
        }
    }

    pub(crate) fn record(self) -> usize {
        source_order_index(self.id)
    }

    pub(crate) fn synthetic(self) -> bool {
        self.id & SYNTHETIC != 0
    }

    pub(crate) fn chronological_time(self) -> f64 {
        if self.time.is_finite() {
            self.time
        } else {
            f64::INFINITY
        }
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
        self.timed &= event.time.is_finite();
        if !event.synthetic() {
            self.first = self.first.min(event.record());
            self.flags |= event.flags;
        }
    }
}

enum OrderRows<'a> {
    Memory(&'a [u64], &'a [[u8; EVENT_BYTES]], &'a [[u8; END_BYTES]]),
    Disk(Rows<'a, ORDERED_EVENT_BYTES>),
}

impl OrderRows<'_> {
    fn get(&mut self, index: usize) -> Result<OrderedEvent, AppError> {
        match self {
            Self::Memory(order, events, ends) => Ok(memory_order(order[index], events, ends)),
            Self::Disk(rows) => {
                let mut event = OrderedEvent::decode(&rows.get(index)?);
                event.flags &= !ORDER_BY_RECORD;
                Ok(event)
            }
        }
    }
}

fn source_order_index(id: u64) -> usize {
    usize::try_from(id & !SYNTHETIC).expect("source order index was encoded from usize")
}

fn memory_order(id: u64, events: &[[u8; EVENT_BYTES]], ends: &[[u8; END_BYTES]]) -> OrderedEvent {
    let index = source_order_index(id);
    if id & SYNTHETIC == 0 {
        let event = Event(events[index]);
        OrderedEvent::from_event(id, event, event.time())
    } else {
        let end = ends[index];
        let record = u64_at(&end, 0);
        OrderedEvent {
            id: record | SYNTHETIC,
            source: Event(events[usize_at(&end, 0)]).raw_source(),
            time: f64_at(&end, 8),
            flags: u16::from_le_bytes(word(&end, 16)),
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
        events: &'a Table<EVENT_BYTES>,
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
    events: &Table<EVENT_BYTES>,
    ends: &Table<END_BYTES>,
    directory: Option<&Arc<TempDir>>,
    canceled: &AtomicBool,
) -> Result<Table<ORDER_BLOCK_BYTES>, AppError> {
    let count = order.len();
    let mut rows = order.reader(events, ends)?;
    let mut blocks = Writer::new(directory, count.div_ceil(ORDER_BLOCK_ROWS))?;
    for start in (0..count).step_by(ORDER_BLOCK_ROWS) {
        check(canceled)?;
        let mut flags = 0_u16;
        let mut first = usize::MAX;
        let mut timed = true;
        for index in start..count.min(start + ORDER_BLOCK_ROWS) {
            let event = rows.get(index)?;
            flags |= event.flags;
            timed &= event.time.is_finite();
            if !event.synthetic() {
                first = first.min(event.record());
            }
        }
        let mut row = [0; ORDER_BLOCK_BYTES];
        row[..2].copy_from_slice(&flags.to_le_bytes());
        row[2..10].copy_from_slice(&(first as u64).to_le_bytes());
        row[10] = u8::from(timed);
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
    events: Writer<EVENT_BYTES>,
    last_time: f64,
    out_of_order: bool,
    disk_order: Option<Writer<ORDERED_EVENT_BYTES>>,
    ends: Writer<END_BYTES>,
    edges: Writer<EDGE_BYTES>,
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
        let record = record as u64;
        let meta = Event::new(range, event.source_id, event.timestamp_ms, flags);
        if synthetic {
            let mut end = [0; END_BYTES];
            end[..8].copy_from_slice(&record.to_le_bytes());
            end[8..16].copy_from_slice(&event.timestamp_ms.unwrap_or(f64::NAN).to_le_bytes());
            end[16..].copy_from_slice(&meta.flags().to_le_bytes());
            self.ends.push(end)?;
        } else {
            self.events.push(meta.0)?;
            let time = meta.time().unwrap_or(f64::INFINITY);
            self.out_of_order |= time < self.last_time;
            self.last_time = time;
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
        row[16..].copy_from_slice(&(record as u64).to_le_bytes());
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
    events: Table<EVENT_BYTES>,
    chronology: Option<Table<16>>,
    ends: Table<END_BYTES>,
    order: SourceOrder,
    order_blocks: Table<ORDER_BLOCK_BYTES>,
    edges: Table<EDGE_BYTES>,
    search: Table<SEARCH_BLOCK_BYTES>,
}

// Most captures already run forward in time. Only build a second order
// when needed, using the same bounded external sort as the source index.
fn time_order(
    events: &Table<EVENT_BYTES>,
    directory: Option<&Arc<TempDir>>,
    canceled: &AtomicBool,
) -> Result<Table<16>, AppError> {
    let mut rows = events.reader()?;
    let mut keys = Writer::new(directory, events.len())?;
    for record in 0..events.len() {
        check(canceled)?;
        let time = Event(rows.get(record)?).time().unwrap_or(f64::INFINITY);
        let mut key = [0; 16];
        key[..8].copy_from_slice(&time.to_le_bytes());
        key[8..].copy_from_slice(&(record as u64).to_le_bytes());
        keys.push(key)?;
    }
    sort(keys.finish()?, directory, canceled, |a, b| {
        compare_position(time_key(a), time_key(b))
    })
}

fn time_key(row: &[u8; 16]) -> Position {
    (f64_at(row, 0), usize_at(row, 8))
}

fn source_order(
    events: &Table<EVENT_BYTES>,
    ends: &Table<END_BYTES>,
    candidates: Option<Writer<ORDERED_EVENT_BYTES>>,
    directory: Option<&Arc<TempDir>>,
    canceled: &AtomicBool,
) -> Result<SourceOrder, AppError> {
    if let (Table::Memory(events), Table::Memory(ends)) = (events, ends) {
        let mut order = Vec::new();
        order
            .try_reserve_exact(events.len() + ends.len())
            .map_err(|_| unavailable("The browser log source order could not be allocated"))?;
        order.extend(
            events
                .iter()
                .enumerate()
                .filter_map(|(index, meta)| Event(*meta).source().map(|_| index as u64)),
        );
        order.extend((0..ends.len()).map(|index| index as u64 | SYNTHETIC));
        let order_key = |id: &u64| {
            let event = memory_order(*id, events, ends);
            (event.source, event.record(), event.synthetic())
        };
        sort_memory(&mut order, canceled, |a, b| order_key(a).cmp(&order_key(b)))?;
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
                sort_memory(&mut order[first..stop], canceled, |a, b| {
                    memory_order(*a, events, ends).compare(memory_order(*b, events, ends), true)
                })?;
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
                // Reconstruct this source in record order. Comparisons across
                // sources still need each real timestamp for sorting and paging.
                let mut event = OrderedEvent::decode(&row);
                event.flags |= ORDER_BY_RECORD;
                row = event.encode();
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
        a.source
            .cmp(&b.source)
            .then_with(|| a.compare(b, a.flags & ORDER_BY_RECORD == 0))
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
            trace: trace.map(|trace| trace.reader(canceled)).transpose()?,
            canceled,
        })
    }

    fn bytes(&self) -> u64 {
        self.events.bytes()
            + self.chronology.as_ref().map_or(0, Table::bytes)
            + self.ends.bytes()
            + self.order_blocks.bytes()
            + self.edges.bytes()
            + self.search.bytes()
            + match &self.order {
                SourceOrder::Memory(rows) => (rows.capacity() * size_of::<u64>()) as u64,
                SourceOrder::Disk(rows) => rows.bytes(),
            }
    }
}

pub(crate) struct SourcePage {
    pub(crate) records: Vec<usize>,
    pub(crate) total: usize,
    pub(crate) has_previous: bool,
}

pub(crate) struct Reader<'a> {
    data: &'a EventData,
    events: Rows<'a, EVENT_BYTES>,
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

    pub(crate) fn sort_rows<T: Copy>(
        &self,
        rows: &mut [T],
        compare: impl Fn(&T, &T) -> std::cmp::Ordering,
    ) -> Result<(), AppError> {
        sort_memory(rows, self.canceled, compare)
    }

    pub(crate) fn len(&self) -> usize {
        self.data.events.len()
    }

    pub(crate) fn meta(&mut self, record: usize) -> Result<Event, AppError> {
        self.events.get(record).map(Event)
    }

    fn timestamp_key(&mut self, record: usize) -> Result<Position, AppError> {
        Ok((self.meta(record)?.time().unwrap_or(f64::INFINITY), record))
    }

    // A finding names a small set of supporting records. Don't scan the
    // entire capture to put that set on the same clock as the event list.
    pub(crate) fn chronological_selection(
        &mut self,
        records: &[usize],
        after: Option<usize>,
        before: Option<usize>,
    ) -> Result<Vec<usize>, AppError> {
        let start = after.map(|i| self.timestamp_key(i)).transpose()?;
        let stop = before.map(|i| self.timestamp_key(i)).transpose()?;
        let mut keys = Vec::new();
        for &record in records {
            self.check()?;
            if record < self.len() {
                let key = self.timestamp_key(record)?;
                if start.is_none_or(|value| key > value) && stop.is_none_or(|value| key < value) {
                    keys.push(key);
                }
            }
        }
        self.sort_rows(&mut keys, |&a, &b| compare_position(a, b))?;
        keys.dedup_by_key(|key| key.1);
        Ok(keys.into_iter().map(|(_, record)| record).collect())
    }

    // Use the source index for sparse histories. Mixed timed and untimed
    // sources can be in recording order, so merge on the capture clock.
    pub(crate) fn history_records(&self, sources: &[u64]) -> Result<Vec<usize>, AppError> {
        let mut keys = Vec::new();
        for &id in sources {
            let mut rows = self.ordered(id, false, None, OrderFilter::All)?;
            while let Some(row) = rows.next()? {
                if !row.synthetic() && row.flags & HAS_SOURCE != 0 {
                    keys.push((row.chronological_time(), row.record()));
                }
            }
        }
        keys.sort_unstable_by(|&a, &b| compare_position(a, b));
        Ok(keys.into_iter().map(|(_, record)| record).collect())
    }

    // Page cursors are original record IDs, even when two events have the
    // same timestamp. Map the cursor into the sorted order before paging.
    pub(crate) fn chronological_records(
        &mut self,
        after: Option<usize>,
        before: Option<usize>,
        start_ms: Option<f64>,
        end_ms: Option<f64>,
    ) -> Result<impl DoubleEndedIterator<Item = Result<usize, AppError>> + 'a, AppError> {
        let mut order = self
            .data
            .chronology
            .as_ref()
            .map(Table::reader)
            .transpose()?;
        let mut locate = |record| {
            let Some(rows) = &mut order else {
                return Ok(record);
            };
            let key = self.timestamp_key(record)?;
            lower_bound(0..self.len(), |i| Ok(time_key(&rows.get(i)?) < key))
        };
        let mut start = after.map(&mut locate).transpose()?.map_or(0, |i| i + 1);
        let mut stop = before.map(locate).transpose()?.unwrap_or(self.len());
        // Both index layouts put untimed records last. Bisect on time only
        // so ties at the start are included and ties at the end are excluded.
        let mut earlier = |i, tick| {
            let time = match &mut order {
                Some(rows) => time_key(&rows.get(i)?).0,
                None => self.timestamp_key(i)?.0,
            };
            Ok(time < tick)
        };
        if let Some(tick) = start_ms {
            start = lower_bound(start..stop.max(start), |i| earlier(i, tick))?;
        }
        if let Some(tick) = end_ms {
            stop = lower_bound(start..stop.max(start), |i| earlier(i, tick))?;
        }
        Ok((start..stop).map(move |i| match &mut order {
            Some(rows) => Ok(usize_at(&rows.get(i)?, 8)),
            None => Ok(i),
        }))
    }

    // The event cursor identifies a source, not a position within its events.
    // Use the same sorted disk/memory order as request reconstruction so that
    // disjoint records of a source can't split across source pages.
    pub(crate) fn grouped_records(
        &mut self,
        after: Option<usize>,
        before: Option<usize>,
    ) -> Result<
        impl DoubleEndedIterator<Item = Result<Option<OrderedEvent>, AppError>> + use<'a>,
        AppError,
    > {
        let mut rows = self.data.order.reader(&self.data.events, &self.data.ends)?;
        let len = self.data.order.len();
        let first = if let Some(record) = after {
            let id = self.meta(record)?.raw_source();
            lower_bound(0..len, |i| Ok(rows.get(i)?.source <= id))?
        } else {
            0
        };
        let stop = if let Some(record) = before {
            let id = self.meta(record)?.raw_source();
            lower_bound(first..len, |i| Ok(rows.get(i)?.source < id))?
        } else {
            len
        };
        Ok((first..stop).map(move |i| {
            let event = rows.get(i)?;
            Ok((!event.synthetic()).then_some(event))
        }))
    }

    // Reuse one disk reader across a custom sort. Once a source matches,
    // skip its remaining events, including any synthetic span ends.
    pub(crate) fn ranked_records(
        &self,
        mut ids: std::vec::IntoIter<u64>,
    ) -> Result<impl FnMut(Option<u64>) -> Result<Option<usize>, AppError> + use<'a>, AppError>
    {
        let mut rows = self.data.order.reader(&self.data.events, &self.data.ends)?;
        let len = self.data.order.len();
        let mut current = None;
        let mut next = 0;
        let canceled = self.canceled;
        Ok(move |matched| {
            loop {
                check(canceled)?;
                if current.is_none() || current == matched {
                    let Some(id) = ids.next() else {
                        return Ok(None);
                    };
                    current = Some(id);
                    next = lower_bound(0..len, |i| Ok(rows.get(i)?.source < id))?;
                }
                if next == len {
                    current = None;
                    continue;
                }
                let event = rows.get(next)?;
                next += 1;
                if Some(event.source) != current {
                    current = None;
                } else if !event.synthetic() {
                    return Ok(Some(event.record()));
                }
            }
        })
    }

    // Scan only the selected source ranges. A source may be stored in record
    // order if any timestamps are missing, so retain the nearest rows on
    // either side of a focused event, bounded by the requested page size.
    pub(crate) fn source_page(
        &mut self,
        sources: &[u64],
        after: Option<usize>,
        before: Option<usize>,
        focus: Option<(usize, usize)>,
        limit: usize,
    ) -> Result<SourcePage, AppError> {
        let reverse = before.is_some();
        let cursor = before
            .or(after)
            .map(|i| self.timestamp_key(i))
            .transpose()?;
        let anchor = focus.map(|(i, _)| self.timestamp_key(i)).transpose()?;
        let context = focus.map_or(0, |(_, count)| count);
        let mut prefix = Vec::with_capacity(context);
        let mut page = Vec::with_capacity(limit);
        let mut total = 0;
        let mut preceding = 0;
        for &id in sources {
            self.check()?;
            let mut rows = self.ordered(id, false, None, OrderFilter::All)?;
            while let Some(row) = rows.next()? {
                if row.synthetic() || row.flags & HAS_SOURCE == 0 {
                    continue;
                }
                total += 1;
                let time = row.chronological_time();
                let key = (time, row.record());
                if cursor.is_some_and(|c| if reverse { key >= c } else { key <= c }) {
                    continue;
                }
                let (rows, capacity, descending) = if anchor.is_some_and(|start| key < start) {
                    preceding += 1;
                    (&mut prefix, context, true)
                } else {
                    (&mut page, limit, reverse)
                };
                let at = rows.partition_point(
                    |&other| {
                        if descending { other > key } else { other < key }
                    },
                );
                if at < capacity {
                    if rows.len() == capacity {
                        rows.pop();
                    }
                    rows.insert(at, key);
                }
            }
        }
        if reverse {
            page.reverse();
        }
        Ok(SourcePage {
            records: prefix
                .into_iter()
                .rev()
                .chain(page)
                .map(|(_, record)| record)
                .collect(),
            total,
            has_previous: after.is_some() || preceding > context,
        })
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

    /// Match the original record just read for projection. Search stays
    /// local, without including private JSON in the results.
    pub(crate) fn original_contains(&self, lower: &str) -> bool {
        std::str::from_utf8(&self.buffer).is_ok_and(|record| record.to_lowercase().contains(lower))
    }

    // Most events only contribute to record and failure totals. Decode
    // just the starts and transfers that contributed to the other series.
    pub(crate) fn activity_sample(
        &mut self,
        record: usize,
        meta: Event,
    ) -> Result<[u64; 10], AppError> {
        if meta.flags() & HAS_ACTIVITY == 0 {
            return Ok([0, 0, 0, 0, 0, u64::from(meta.failed()), 1, 0, 0, 0]);
        }
        let (value, original) = self.value(record, meta.range(), false)?;
        let event = super::netlog::project_record(&self.names, record, original, &value);
        Ok(crate::netlog_evidence::Activity::counts(
            &event,
            &value["params"],
        ))
    }

    pub(crate) fn projection(
        &mut self,
        record: usize,
        meta: Event,
    ) -> Result<NetlogEvent, AppError> {
        self.projected_value(record, meta).map(|(event, _)| event)
    }

    pub(super) fn projected_value(
        &mut self,
        record: usize,
        meta: Event,
    ) -> Result<(NetlogEvent, Value), AppError> {
        let (value, original) = self.value(record, meta.range(), false)?;
        let event = super::netlog::project_record(&self.names, record, original, &value);
        Ok((event, value))
    }

    pub(super) fn value(
        &mut self,
        record: usize,
        range: Range,
        synthetic: bool,
    ) -> Result<(Value, Option<usize>), AppError> {
        let raw = read_range(&mut self.input, range, &mut self.buffer, self.canceled)?;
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
            Ok(usize_at(&self.ends.get(row)?, 0) < record)
        })?;
        if index == count {
            return Ok(None);
        }
        let row = self.ends.get(index)?;
        Ok((usize_at(&row, 0) == record)
            .then(|| f64_at(&row, 8))
            .filter(|time| time.is_finite()))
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
    blocks: Option<Rows<'a, ORDER_BLOCK_BYTES>>,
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
        offset: Option<usize>,
    ) -> Result<NetlogRawEvent, AppError> {
        if index >= reader.len() {
            return Err(unavailable("Original data is unavailable for this event"));
        }
        let range = reader.meta(index)?.range();
        let page_bytes = if offset.is_some() {
            crate::traces::TEXT_PAGE_BYTES
        } else {
            MAX_PREVIEW_BYTES
        };
        let start = offset.unwrap_or(0);
        let remaining = range
            .length
            .checked_sub(start)
            .ok_or_else(|| invalid("The requested page is outside this event"))?;
        let truncated = remaining > page_bytes;
        let mut bytes = vec![0; remaining.min(page_bytes)];
        self.records
            .read_preview(range.offset + start as u64, &mut bytes)?;
        if truncated
            && let Err(error) = std::str::from_utf8(&bytes)
            && error.error_len().is_none()
        {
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

    pub(super) fn builder(&self) -> Result<EventWriter, AppError> {
        let directory = self.directory();
        Ok(EventWriter {
            events: Writer::new(directory, self.netlog_records)?,
            last_time: f64::NEG_INFINITY,
            out_of_order: false,
            disk_order: directory
                .map(|directory| Writer::new(Some(directory), 0))
                .transpose()?,
            ends: Writer::new(directory, 0)?,
            edges: Writer::new(directory, 0)?,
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
        let chronology = writer
            .out_of_order
            .then(|| time_order(&events, self.directory(), canceled))
            .transpose()?;
        let ends = writer.ends.finish()?;
        let edges = writer.edges.finish()?;
        let order = source_order(
            &events,
            &ends,
            writer.disk_order,
            self.directory(),
            canceled,
        )?;
        let order_blocks = summarize_order(&order, &events, &ends, self.directory(), canceled)?;
        let edges = sort(edges, self.directory(), canceled, |a, b| {
            (u64_at(a, 0), u64_at(a, 8), u64_at(a, 16)).cmp(&(
                u64_at(b, 0),
                u64_at(b, 8),
                u64_at(b, 16),
            ))
        })?;
        self.data = Some(EventData {
            events,
            chronology,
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
                source.first = source.first.min(usize_at(&row, 2));
                source.timed &= row[10] != 0;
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
        canceled: &AtomicBool,
    ) -> Result<Vec<u64>, AppError> {
        let data = self.data();
        let mut edges = data.edges.reader()?;
        let mut metadata = data.events.reader()?;
        let mut index = lower_bound(0..data.edges.len(), |index| {
            Ok(u64_at(&edges.get(index)?, 0) < source)
        })?;
        let mut result = Vec::new();
        while index < data.edges.len() {
            if index.is_multiple_of(1024) {
                check(canceled)?;
            }
            let row = edges.get(index)?;
            index += 1;
            if u64_at(&row, 0) != source {
                break;
            }
            let related = u64_at(&row, 8);
            let record = usize_at(&row, 16);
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
    canceled: &AtomicBool,
) -> Result<Value, AppError> {
    check(canceled)?;
    // seek_relative keeps the buffered bytes when the next record is nearby.
    let position = input.stream_position().map_err(disk)?;
    input
        .seek_relative(
            i64::try_from(range.offset).expect("the record offset fits i64")
                - i64::try_from(position).expect("the record reader position fits i64"),
        )
        .map_err(disk)?;
    fill_record(input, buffer, range.length, canceled, |error| {
        if error.kind() == io::ErrorKind::InvalidData {
            changed(error)
        } else {
            disk(error)
        }
    })?;
    decode_record(buffer, canceled)
}

fn fill_record(
    input: &mut impl Read,
    buffer: &mut Vec<u8>,
    length: usize,
    canceled: &AtomicBool,
    map_error: fn(io::Error) -> AppError,
) -> Result<(), AppError> {
    check(canceled)?;
    buffer.resize(length, 0);
    for chunk in buffer.chunks_mut(ORIGINAL_BLOCK_BYTES) {
        check(canceled)?;
        input.read_exact(chunk).map_err(map_error)?;
    }
    Ok(())
}

fn decode_record(buffer: &[u8], canceled: &AtomicBool) -> Result<Value, AppError> {
    check(canceled)?;
    let decoded = super::read_buffered_json(buffer, canceled);
    check(canceled)?;
    decoded.map_err(|_| invalid("A spooled browser event is invalid"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netlog_large_record_read_can_cancel_between_chunks() {
        struct PauseAfterRead<'a>(&'a AtomicBool);
        impl Read for PauseAfterRead<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                buffer.fill(b'x');
                self.0.store(true, Ordering::Release);
                Ok(buffer.len())
            }
        }

        let canceled = AtomicBool::default();
        let error = fill_record(
            &mut PauseAfterRead(&canceled),
            &mut Vec::new(),
            ORIGINAL_BLOCK_BYTES * 2,
            &canceled,
            disk,
        )
        .unwrap_err();
        assert_eq!(error.message, "Trace import canceled");
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn netlog_event_ranges_keep_offsets_and_lengths_above_four_gibibytes() {
        let range = Range {
            offset: u64::from(u32::MAX) + 10,
            length: usize::try_from(u64::from(u32::MAX) + 20).unwrap(),
        };
        let event = Event::new(range, Some(u64::MAX), Some(1.5), IS_SOCKET);
        assert_eq!(event.range().offset, range.offset);
        assert_eq!(event.range().length, range.length);
        assert_eq!(event.source(), Some(u64::MAX));
        assert_eq!(event.time(), Some(1.5));
        assert_eq!(event.flags(), IS_SOCKET | HAS_SOURCE);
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
