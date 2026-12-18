use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, OpenOptions},
    hash::{Hash, Hasher},
    io::{Read, Seek, SeekFrom, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

pub(crate) mod pressure;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use transmog_core::{
    HeaderBlock, ResponseHead, content_type_charset,
    intercept::ExchangeId,
    observe::{
        BodyDirection, BodyObservation, BoxObserverFuture, ExchangeBoundary, ObservationInterest,
        ObservedBodyChunk, Observer, ObserverConfig, ObserverDeliveryPolicy, ObserverError,
        ObserverEvent, ObserverEventKind,
    },
};

/// Fallback memory/disk cutoff for explicit budgets when RAM is unknown.
pub const DEFAULT_BODY_STORE_BYTES: u64 = 1024 * 1024 * 1024;
/// Default maximum bytes returned by one inspector range read.
pub const DEFAULT_BODY_READ_BYTES: usize = 256 * 1024;
/// Hard maximum bytes returned by one inspector range read.
pub const MAX_BODY_READ_BYTES: usize = 16 * 1024 * 1024;

/// Policy used when retained body bytes reach their aggregate quota.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RetentionMode {
    /// Keep metadata and byte counts but do not retain body bytes.
    Off,
    /// Keep existing bytes and omit new bytes after the quota is full.
    StopWhenFull,
    /// Evict the oldest terminal body blobs to admit newer bytes.
    Circular,
}

/// Location of live retained body bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BufferStorage {
    /// Do not create body-cache files.
    Memory,
    /// Retain body bytes in application-owned files.
    Disk,
}

/// Persisted storage and retention policy for live traffic.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum BufferLimit {
    /// Keep traffic in memory and trim older entries under memory pressure.
    #[default]
    Automatic,
    /// An explicit byte budget; budgets over half installed RAM use disk.
    Custom {
        /// Aggregate byte budget.
        bytes: u64,
    },
    /// No aggregate byte cap, using disk storage.
    Unlimited,
    /// Keep all live traffic in memory without pressure-based eviction.
    Memory,
}

/// Resolved live buffer configuration and usage.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BufferStatus {
    /// Installed physical RAM, when the platform reports it.
    pub installed_ram: Option<u64>,
    /// Aggregate limit; None means no maximum.
    pub max_bytes: Option<u64>,
    /// Process resident bytes above which older live entries are removed.
    pub eviction_threshold: Option<u64>,
    /// Where new body boundaries are stored.
    pub storage: BufferStorage,
    /// Retained live body bytes, excluding imported file references.
    pub retained_bytes: u64,
}

impl BufferLimit {
    /// Resolve the policy against installed RAM. Unknown RAM disables automatic eviction.
    pub fn resolve(self, installed_ram: Option<u64>) -> BufferStatus {
        let half = installed_ram
            .filter(|bytes| *bytes > 1)
            .map(|bytes| bytes / 2);
        let (max_bytes, storage, eviction_threshold) = match self {
            Self::Automatic => (None, BufferStorage::Memory, half),
            Self::Memory => (None, BufferStorage::Memory, None),
            Self::Custom { bytes } => {
                let storage = if bytes <= half.unwrap_or(DEFAULT_BODY_STORE_BYTES) {
                    BufferStorage::Memory
                } else {
                    BufferStorage::Disk
                };
                (Some(bytes), storage, None)
            }
            Self::Unlimited => (None, BufferStorage::Disk, None),
        };
        BufferStatus {
            installed_ram,
            max_bytes,
            storage,
            eviction_threshold,
            retained_bytes: 0,
        }
    }
}

/// Installed RAM reported without enumerating processes or files.
pub fn installed_ram() -> Option<u64> {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    (system.total_memory() > 0).then(|| system.total_memory())
}

/// Validated body-store construction settings.
#[derive(Clone, Debug)]
pub struct BodyStoreConfig {
    /// Application-owned directory containing only ephemeral body-cache files.
    pub root: PathBuf,
    /// Apply persisted product buffer choices when an application creates this store.
    /// Explicit embedding configurations can keep their construction quota instead.
    pub use_product_preferences: bool,
    /// Initial retention behavior.
    pub mode: RetentionMode,
    /// Storage location for new bodies.
    pub storage: BufferStorage,
    /// Aggregate retained-byte quota.
    pub max_bytes: u64,
    /// Per-boundary retained-byte quota.
    pub max_body_bytes: u64,
    /// Finite queue between the observer callback and storage worker.
    pub queue_capacity: NonZeroUsize,
    /// Maximum bytes accepted in one range read.
    pub max_read_bytes: usize,
    /// Whether request boundaries are retained in addition to responses.
    pub retain_requests: bool,
}

impl BodyStoreConfig {
    /// Creates a memory-only cache with no byte ceiling.
    pub fn product_default(root: PathBuf) -> Self {
        Self {
            root,
            use_product_preferences: true,
            mode: RetentionMode::Circular,
            storage: BufferStorage::Memory,
            max_bytes: u64::MAX,
            max_body_bytes: u64::MAX,
            queue_capacity: NonZeroUsize::new(2_048).unwrap_or(NonZeroUsize::MIN),
            max_read_bytes: MAX_BODY_READ_BYTES,
            retain_requests: true,
        }
    }
}

/// Why an exact body cannot currently be presented.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BodyAvailability {
    /// Bytes are still arriving.
    Capturing,
    /// A complete exact body is retained.
    Complete,
    /// A terminal prefix is retained because a configured limit was reached.
    Truncated,
    /// Delivery or storage loss made the retained bytes incomplete.
    Lost,
    /// The terminal blob was removed by circular eviction.
    Evicted,
    /// Retention was disabled for this boundary.
    Disabled,
    /// Stop-when-full policy omitted this boundary.
    QuotaOmitted,
}

/// Immutable metadata for one exchange boundary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredBodyMetadata {
    /// Whether byte counts exclude any deferred HTTP transfer framing.
    pub length_known: bool,
    /// Stable exchange identifier.
    pub exchange_id: String,
    /// Explicit observation boundary.
    pub boundary: &'static str,
    /// Entity size represented by this boundary, including prepared request sizes.
    pub observed_bytes: u64,
    /// Complete observed entity bytes, still content-encoded; excludes HTTP framing and TLS.
    pub wire_body_bytes: Option<u64>,
    /// Bytes currently retained in memory or the body cache.
    pub retained_bytes: u64,
    /// Current availability state.
    pub availability: BodyAvailability,
    /// Declared media type without parameters, when present.
    pub media_type: Option<String>,
    /// Declared charset, when present.
    pub charset: Option<String>,
    /// Ordered content-coding tokens.
    pub content_codings: Vec<String>,
    /// SHA-256 of retained bytes when the boundary became terminal.
    pub sha256: Option<String>,
    /// Redaction-safe reason for loss, truncation, omission, or eviction.
    pub reason: Option<String>,
}

/// One bounded byte range returned to an inspector or exporter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BodyRange {
    /// Offset of the first returned byte.
    pub offset: u64,
    /// Retained bytes available when the read began.
    pub retained_bytes: u64,
    /// Returned bytes.
    pub bytes: Vec<u8>,
    /// Availability state observed when the read began.
    pub availability: BodyAvailability,
}

/// File-backed read lease that prevents circular eviction until dropped.
pub struct BodyReadLease {
    reader: Box<dyn Read + Send>,
    key: BodyKey,
    inner: Arc<BodyStoreInner>,
    metadata: StoredBodyMetadata,
    prefix_limit: u64,
}

impl std::fmt::Debug for BodyReadLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BodyReadLease")
            .field("metadata", &self.metadata)
            .finish_non_exhaustive()
    }
}

impl BodyReadLease {
    /// Immutable complete-body metadata captured when the lease opened.
    pub fn metadata(&self) -> &StoredBodyMetadata {
        &self.metadata
    }

    /// Bytes known to start at offset zero, excluding later isolated samples.
    pub(crate) fn contiguous_bytes(&self) -> u64 {
        self.metadata.retained_bytes.min(self.prefix_limit)
    }
}

impl Read for BodyReadLease {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(buffer)
    }
}

impl Drop for BodyReadLease {
    fn drop(&mut self) {
        self.reader = Box::new(std::io::empty());
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = state.records.get_mut(&self.key) {
            record.leases = record.leases.saturating_sub(1);
        }
        enforce_quota(&self.inner, &mut state);
    }
}

/// Aggregate body-store pressure and loss state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BodyStoreCounters {
    /// Unique live body allocations and disk bytes; shared memory is counted once.
    pub retained_bytes: u64,
    /// Terminal blobs removed by circular eviction.
    pub evicted_bodies: u64,
    /// Observer events rejected by the finite storage queue.
    pub dropped_events: u64,
    /// Filesystem operations that failed.
    pub storage_failures: u64,
}

/// Body-store construction, lookup, or bounded-read failure.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum BodyStoreError {
    /// A configured bound is zero, inconsistent, or excessive.
    #[error("body-store limits are invalid")]
    InvalidLimits,
    /// The cache directory could not be prepared.
    #[error("body-store directory is unavailable")]
    DirectoryUnavailable,
    /// No body metadata exists at the requested boundary.
    #[error("body boundary is unavailable")]
    UnknownBody,
    /// The requested range exceeds the configured per-read ceiling.
    #[error("body range exceeds the configured read limit")]
    ReadLimitExceeded,
    /// The requested offset is outside retained bytes.
    #[error("body range offset is outside retained bytes")]
    InvalidOffset,
    /// The retained file disappeared or could not be read.
    #[error("retained body bytes are unavailable")]
    ReadUnavailable,
    /// The storage worker is no longer available.
    #[error("body-store worker is unavailable")]
    WorkerUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum BoundaryKey {
    ClientRequest,
    UpstreamRequest,
    UpstreamResponse,
    ClientResponse,
}

impl BoundaryKey {
    const fn from_boundary(boundary: ExchangeBoundary) -> Self {
        match boundary {
            ExchangeBoundary::ClientRequest => Self::ClientRequest,
            ExchangeBoundary::UpstreamRequest => Self::UpstreamRequest,
            ExchangeBoundary::UpstreamResponse => Self::UpstreamResponse,
            ExchangeBoundary::ClientResponse => Self::ClientResponse,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::ClientRequest => "client-request",
            Self::UpstreamRequest => "upstream-request",
            Self::UpstreamResponse => "upstream-response",
            Self::ClientResponse => "client-response",
        }
    }

    const fn direction(self) -> BodyDirection {
        match self {
            Self::ClientRequest | Self::UpstreamRequest => BodyDirection::Request,
            Self::UpstreamResponse | Self::ClientResponse => BodyDirection::Response,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BodyKey {
    exchange_id: ExchangeId,
    boundary: BoundaryKey,
}

impl BodyKey {
    fn for_exchange(exchange_id: ExchangeId) -> impl Iterator<Item = Self> {
        [
            BoundaryKey::ClientRequest,
            BoundaryKey::UpstreamRequest,
            BoundaryKey::UpstreamResponse,
            BoundaryKey::ClientResponse,
        ]
        .into_iter()
        .map(move |boundary| Self {
            exchange_id,
            boundary,
        })
    }
}

impl Hash for BodyKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.exchange_id.0.hash(state);
        self.boundary.hash(state);
    }
}

type DecodedSlot = Arc<Mutex<Option<Arc<DecodedBody>>>>;

#[derive(Debug)]
pub(crate) struct DecodedBody(crate::body_buffer::BodyBuffer);

fn decode_unavailable() -> crate::AppError {
    crate::AppError::new(
        crate::ErrorCategory::Unavailable,
        "Decoded body storage is unavailable",
        true,
    )
}

impl DecodedBody {
    pub(crate) fn read(&self, offset: u64, size: usize) -> Result<BodyRange, crate::AppError> {
        let length = self.0.len();
        let start = usize::try_from(offset)
            .ok()
            .filter(|&value| value <= length)
            .ok_or_else(|| {
                crate::AppError::new(
                    crate::ErrorCategory::InvalidInput,
                    "Offset exceeds the decoded body length",
                    false,
                )
            })?;
        let mut bytes = vec![0; size.min(length - start)];
        self.0
            .read_at(start, &mut bytes)
            .map_err(|_| decode_unavailable())?;
        Ok(BodyRange {
            offset,
            bytes,
            retained_bytes: length as u64,
            availability: BodyAvailability::Complete,
        })
    }
}

#[derive(Debug)]
struct StoredBody {
    decoded: Option<DecodedSlot>,
    source: Option<Arc<dyn SavedBodySource>>,
    source_size_deferred: bool,
    prepared_request: bool,
    path: Option<PathBuf>,
    memory: Option<Vec<MemoryChunk>>,
    observed_bytes: u64,
    retained_bytes: u64,
    // The inspector can show isolated samples, but export needs a contiguous prefix.
    prefix_limit: u64,
    availability: BodyAvailability,
    media_type: Option<String>,
    charset: Option<String>,
    content_codings: Vec<String>,
    response_head: Option<ResponseHead>,
    sha256: Option<String>,
    reason: Option<String>,
    hasher: Sha256,
    leases: usize,
    terminal: bool,
}

impl StoredBody {
    fn new(availability: BodyAvailability, storage: BufferStorage) -> Self {
        Self {
            source: None,
            source_size_deferred: false,
            decoded: None,
            prepared_request: false,
            path: None,
            memory: (storage == BufferStorage::Memory).then(Vec::new),
            observed_bytes: 0,
            retained_bytes: 0,
            prefix_limit: u64::MAX,
            availability,
            media_type: None,
            charset: None,
            content_codings: Vec::new(),
            response_head: None,
            sha256: None,
            reason: None,
            hasher: Sha256::new(),
            leases: 0,
            terminal: false,
        }
    }

    fn for_capture(mode: RetentionMode, storage: BufferStorage, loss_reason: Option<&str>) -> Self {
        let mut record = Self::new(
            if mode == RetentionMode::Off {
                BodyAvailability::Disabled
            } else if loss_reason.is_some() {
                BodyAvailability::Lost
            } else {
                BodyAvailability::Capturing
            },
            storage,
        );
        if mode != RetentionMode::Off {
            record.reason = loss_reason.map(ToOwned::to_owned);
        }
        record
    }

    fn metadata(&self, key: BodyKey, body_completed: bool) -> StoredBodyMetadata {
        StoredBodyMetadata {
            length_known: self
                .source
                .as_ref()
                .is_none_or(|source| source.length().is_some()),
            exchange_id: format!("{:032x}", key.exchange_id.0),
            boundary: key.boundary.name(),
            observed_bytes: if self.source_size_deferred {
                self.source
                    .as_ref()
                    .and_then(|source| source.length())
                    .unwrap_or(self.observed_bytes)
            } else {
                self.observed_bytes
            },
            wire_body_bytes: ((self.terminal || body_completed)
                && self.availability != BodyAvailability::Lost
                && !self.prepared_request
                && !self.source_size_deferred)
                .then_some(self.observed_bytes),
            retained_bytes: self
                .source
                .as_ref()
                .and_then(|source| source.length())
                .unwrap_or(self.retained_bytes),
            availability: self.availability,
            media_type: self.media_type.clone(),
            charset: self.charset.clone(),
            content_codings: self.content_codings.clone(),
            sha256: self.sha256.clone(),
            reason: self.reason.clone(),
        }
    }
}

// Each allocation is charged exactly once, including while a read lease keeps
// it alive after its traffic row is removed. Sharing is only between opposite
// boundaries of the same exchange; no global content/digest table is retained.
#[derive(Debug)]
struct MemoryCharge {
    bytes: u64,
    resident: Arc<AtomicU64>,
}
impl Drop for MemoryCharge {
    fn drop(&mut self) {
        self.resident.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}
#[derive(Clone, Debug, Default)]
struct MemoryChunk {
    bytes: bytes::Bytes,
    offset: u64,
    charge: Option<Arc<MemoryCharge>>,
}
impl std::ops::Deref for MemoryChunk {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}
impl MemoryChunk {
    fn owned(bytes: &[u8], offset: u64, resident: &Arc<AtomicU64>) -> Self {
        let bytes = bytes::Bytes::copy_from_slice(bytes);
        resident.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        let charge = Some(Arc::new(MemoryCharge {
            bytes: bytes.len() as u64,
            resident: resident.clone(),
        }));
        Self {
            bytes,
            offset,
            charge,
        }
    }
    fn slice(&self, range: std::ops::Range<usize>) -> Self {
        Self {
            bytes: self.bytes.slice(range.clone()),
            offset: self.offset + range.start as u64,
            charge: self.charge.clone(),
        }
    }
}
fn memory_range_chunks(chunks: &[MemoryChunk], offset: u64, length: usize) -> Vec<MemoryChunk> {
    let first = chunks.partition_point(|chunk| chunk.offset + chunk.len() as u64 <= offset);
    let mut needed = length;
    let mut selected = Vec::new();
    for chunk in &chunks[first..] {
        if needed == 0 {
            break;
        }
        let start = usize::try_from(offset.saturating_sub(chunk.offset))
            .expect("offset within memory chunk");
        let take = needed.min(chunk.len() - start);
        selected.push(chunk.slice(start..start + take));
        needed -= take;
    }
    selected
}
fn matching_memory(
    state: &StoreState,
    key: BodyKey,
    offset: u64,
    bytes: &[u8],
) -> Option<Vec<MemoryChunk>> {
    let opposite = match key.boundary {
        BoundaryKey::ClientRequest => BoundaryKey::UpstreamRequest,
        BoundaryKey::UpstreamRequest => BoundaryKey::ClientRequest,
        BoundaryKey::ClientResponse => BoundaryKey::UpstreamResponse,
        BoundaryKey::UpstreamResponse => BoundaryKey::ClientResponse,
    };
    let record = state.records.get(&BodyKey {
        boundary: opposite,
        ..key
    })?;
    let available = usize::try_from(record.retained_bytes.saturating_sub(offset))
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    if available == 0 {
        return None;
    }
    let chunks = memory_range_chunks(record.memory.as_ref()?, offset, available);
    let mut remaining = &bytes[..available];
    for chunk in &chunks {
        if !remaining.starts_with(chunk) {
            return None;
        }
        remaining = &remaining[chunk.len()..];
    }
    remaining.is_empty().then_some(chunks)
}

struct MemoryBodyReader {
    chunks: std::vec::IntoIter<MemoryChunk>,
    current: MemoryChunk,
    offset: usize,
}
impl MemoryBodyReader {
    fn new(chunks: Vec<MemoryChunk>) -> Self {
        Self {
            chunks: chunks.into_iter(),
            current: MemoryChunk::default(),
            offset: 0,
        }
    }
}
impl Read for MemoryBodyReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        while self.offset == self.current.len() {
            let Some(chunk) = self.chunks.next() else {
                return Ok(0);
            };
            self.current = chunk;
            self.offset = 0;
        }
        let take = buffer.len().min(self.current.len() - self.offset);
        buffer[..take].copy_from_slice(&self.current[self.offset..self.offset + take]);
        self.offset += take;
        Ok(take)
    }
}

pub(crate) trait SavedBodySource: Send + Sync + std::fmt::Debug {
    fn open(&self) -> std::io::Result<Box<dyn Read + Send>>;
    fn open_at(&self, offset: u64) -> std::io::Result<Box<dyn Read + Send>> {
        let mut reader = self.open()?;
        if std::io::copy(&mut reader.by_ref().take(offset), &mut std::io::sink())? != offset {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(reader)
    }
    fn length(&self) -> Option<u64>;
    fn prepare_ranges(&self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct SavedBodyPrefix {
    source: Arc<dyn SavedBodySource>,
    length: u64,
}

impl SavedBodySource for SavedBodyPrefix {
    fn open(&self) -> std::io::Result<Box<dyn Read + Send>> {
        self.open_at(0)
    }

    fn open_at(&self, offset: u64) -> std::io::Result<Box<dyn Read + Send>> {
        let remaining = self
            .length
            .checked_sub(offset)
            .ok_or(std::io::ErrorKind::UnexpectedEof)?;
        Ok(Box::new(self.source.open_at(offset)?.take(remaining)))
    }

    fn length(&self) -> Option<u64> {
        Some(self.length)
    }
}

#[derive(Debug)]
struct StoreState {
    memory_bytes: Arc<AtomicU64>,
    mode: RetentionMode,
    buffer: BufferStatus,
    exchange_modes: HashMap<ExchangeId, ExchangeRetention>,
    records: HashMap<BodyKey, StoredBody>,
    terminal_order: VecDeque<BodyKey>,
    decoded_order: VecDeque<BodyKey>,
    exchange_loss_reasons: HashMap<ExchangeId, &'static str>,
    completed_bodies: HashMap<ExchangeId, HashSet<BoundaryKey>>,
    last_sequences: HashMap<ExchangeId, u64>,
    // Only live stores need to reconcile independent catalog and body observers.
    finished: Option<HashSet<ExchangeId>>,
    exports: Vec<Arc<HashSet<ExchangeId>>>,
    pending_replays: HashMap<ExchangeId, transmog_session::SessionCatalog>,
    discarded: HashSet<ExchangeId>,
    // The internal retained-byte field counts disk storage. Memory is charged
    // by allocation lifetime and combined when publishing counters.
    counters: BodyStoreCounters,
}

#[derive(Clone, Copy, Debug)]
struct ExchangeRetention {
    mode: RetentionMode,
    requests: bool,
    responses: bool,
    request_limit: u64,
}

impl ExchangeRetention {
    fn for_direction(self, direction: BodyDirection) -> RetentionMode {
        let enabled = match direction {
            BodyDirection::Request => self.requests,
            BodyDirection::Response => self.responses,
        };
        if enabled {
            self.mode
        } else {
            RetentionMode::Off
        }
    }
}

enum WorkerCommand {
    Track(pressure::LiveHistory),
    Event(Box<ObserverEvent>),
    Flush(mpsc::Sender<()>),
    Shutdown,
}

impl StoreState {
    fn exporting(&self, id: ExchangeId) -> bool {
        self.exports.iter().any(|selection| selection.contains(&id))
    }

    fn leased(&self, id: ExchangeId) -> bool {
        self.exporting(id)
            || BodyKey::for_exchange(id).any(|key| {
                self.records
                    .get(&key)
                    .is_some_and(|record| record.leases > 0)
            })
    }

    fn forget(&mut self, ids: &HashSet<ExchangeId>, unsynchronized: bool, live_eviction: bool) {
        for &id in ids {
            // The catalog and body observers drain independently. If eviction
            // wins the race, ignore even a late start until its terminal event.
            let finished = self.finished.as_mut().is_some_and(|ids| ids.remove(&id));
            let started = self.exchange_modes.remove(&id).is_some();
            if unsynchronized || started || (live_eviction && !finished) {
                self.discarded.insert(id);
            }
            self.last_sequences.remove(&id);
            self.exchange_loss_reasons.remove(&id);
            self.completed_bodies.remove(&id);
            for key in BodyKey::for_exchange(id) {
                if let Some(record) = self.records.remove(&key) {
                    remove_record_file(&record);
                    if record.source.is_none() && record.memory.is_none() {
                        self.counters.retained_bytes = self
                            .counters
                            .retained_bytes
                            .saturating_sub(record.retained_bytes);
                    }
                }
            }
        }
        self.terminal_order
            .retain(|key| !ids.contains(&key.exchange_id));
        self.decoded_order
            .retain(|key| !ids.contains(&key.exchange_id));
    }

    fn retained_bytes(&self) -> u64 {
        self.counters
            .retained_bytes
            .saturating_add(self.memory_bytes.load(Ordering::Relaxed))
    }

    fn body_completed_without_loss(&self, key: BodyKey) -> bool {
        !self.exchange_loss_reasons.contains_key(&key.exchange_id)
            && self
                .completed_bodies
                .get(&key.exchange_id)
                .is_some_and(|bodies| bodies.contains(&key.boundary))
    }
}

struct BodyStoreInner {
    search_evictions: crate::search::BodyEvictions,
    redact_sensitive: AtomicBool,
    retain_requests: AtomicBool,
    request_limit: AtomicU64,
    retain_responses: AtomicBool,
    config: BodyStoreConfig,
    state: Mutex<StoreState>,
    sender: Option<mpsc::SyncSender<WorkerCommand>>,
}

impl Drop for BodyStoreInner {
    fn drop(&mut self) {
        if let Some(sender) = &self.sender {
            let _ = sender.try_send(WorkerCommand::Shutdown);
        }
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for record in state.records.values() {
            remove_record_file(record);
        }
    }
}

/// Cloneable product-layer response-body cache and runtime observer.
#[derive(Clone)]
pub struct BodyStore {
    fallback: Option<Arc<BodyFallback>>,
    inner: Arc<BodyStoreInner>,
}

pub(crate) struct ExportBodies<'a> {
    store: &'a BodyStore,
    ids: Arc<HashSet<ExchangeId>>,
}

impl Drop for ExportBodies<'_> {
    fn drop(&mut self) {
        let mut state = self.store.lock_state();
        state.exports.retain(|ids| !Arc::ptr_eq(ids, &self.ids));
        enforce_quota(&self.store.inner, &mut state);
        // A replay can leave history while several saves still own its Traffic row.
        // Never enter the catalog with the body store locked.
        let StoreState {
            exports,
            pending_replays,
            ..
        } = &mut *state;
        let ready: Vec<_> = pending_replays
            .extract_if(|id, _| {
                self.ids.contains(id) && !exports.iter().any(|other| other.contains(id))
            })
            .collect();
        drop(state);
        for (id, catalog) in ready {
            self.store.expire_composer(&catalog, id);
        }
    }
}

struct BodyFallback {
    source: BodyStore,
    catalog: transmog_session::SessionCatalog,
}
impl std::fmt::Debug for BodyStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BodyStore")
            .field("root", &self.inner.config.root)
            .field("mode", &self.mode())
            .field("counters", &self.counters())
            .finish_non_exhaustive()
    }
}

impl BodyStore {
    pub(crate) fn watch_search_evictions(&self, registry: &crate::search::SearchRegistry) {
        self.inner.search_evictions.watch(registry);
        if let Some(fallback) = &self.fallback {
            fallback.source.watch_search_evictions(registry);
        }
    }

    pub(crate) fn saved_body_source(
        &self,
        id: ExchangeId,
        boundary: ExchangeBoundary,
    ) -> Option<Arc<dyn SavedBodySource>> {
        self.lock_state()
            .records
            .get(&BodyKey {
                exchange_id: id,
                boundary: BoundaryKey::from_boundary(boundary),
            })?
            .source
            .clone()
    }

    pub(crate) fn with_live_source(
        mut self,
        source: BodyStore,
        catalog: transmog_session::SessionCatalog,
    ) -> Self {
        self.fallback = Some(Arc::new(BodyFallback { source, catalog }));
        self
    }
    fn live_source(&self, id: ExchangeId) -> Option<&Self> {
        self.fallback
            .as_ref()
            .filter(|fallback| fallback.catalog.references(id))
            .map(|fallback| &fallback.source)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_saved(
        &self,
        id: ExchangeId,
        boundary: ExchangeBoundary,
        headers: &HeaderBlock,
        response: Option<ResponseHead>,
        source: Arc<dyn SavedBodySource>,
        bytes: u64,
        complete: bool,
    ) {
        let mut state = self.lock_state();
        let key = BodyKey {
            exchange_id: id,
            boundary: BoundaryKey::from_boundary(boundary),
        };
        observe_headers(&self.inner, &mut state, id, boundary, headers);
        let record = state.records.get_mut(&key).expect("registered head");
        record.source_size_deferred = source.length().is_none();
        let retained = source.length().unwrap_or(bytes);
        record.source = Some(source);
        record.response_head = response;
        record.observed_bytes = bytes;
        record.retained_bytes = retained;
        record.terminal = true;
        record.availability = if complete {
            BodyAvailability::Complete
        } else {
            BodyAvailability::Lost
        };
        record.reason =
            (!complete).then(|| "The saved trace did not retain a complete body".into());
    }

    /// Publishes an already completed Composer boundary using Traffic's body policy.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_composer_body(
        &self,
        id: ExchangeId,
        boundary: ExchangeBoundary,
        headers: &HeaderBlock,
        response: Option<ResponseHead>,
        source: Arc<dyn SavedBodySource>,
        bytes: u64,
    ) {
        let mut state = self.lock_state();
        let key = BodyKey {
            exchange_id: id,
            boundary: BoundaryKey::from_boundary(boundary),
        };
        observe_headers(&self.inner, &mut state, id, boundary, headers);
        let record = state.records.get_mut(&key).expect("registered head");
        record.response_head = response;
        record.observed_bytes = bytes;
        record.terminal = true;
        record.prepared_request = boundary == ExchangeBoundary::ClientRequest;
        if record.availability == BodyAvailability::Disabled && bytes != 0 {
            record.reason = Some("Body retention was disabled".into());
            return;
        }
        let limit = self.inner.request_limit.load(Ordering::Acquire);
        if key.boundary.direction() == BodyDirection::Request && limit > 0 && bytes > limit {
            record.source = Some(Arc::new(SavedBodyPrefix {
                source,
                length: limit,
            }));
            record.retained_bytes = limit;
            record.availability = BodyAvailability::Truncated;
            record.reason = Some("Per-request body retention limit reached".into());
        } else {
            record.source = Some(source);
            record.retained_bytes = bytes;
            record.availability = BodyAvailability::Complete;
        }
    }

    pub(crate) fn mark_prepared_requests(&self, ids: &[ExchangeId]) {
        if ids.is_empty() {
            return;
        }
        let mut state = self.lock_state();
        for &exchange_id in ids {
            if let Some(record) = state.records.get_mut(&BodyKey {
                exchange_id,
                boundary: BoundaryKey::ClientRequest,
            }) {
                record.prepared_request = true;
            }
        }
    }

    /// Coordinate with publication and export selection in catalog-to-store lock order.
    pub(crate) fn expire_composer(
        &self,
        catalog: &transmog_session::SessionCatalog,
        id: ExchangeId,
    ) {
        if !catalog.expire_local_session_if(id, || {
            let mut state = self.lock_state();
            if state.exporting(id) {
                state.pending_replays.insert(id, catalog.clone());
                return false;
            }
            true
        }) {
            return;
        }
        let mut state = self.lock_state();
        for boundary in [BoundaryKey::ClientRequest, BoundaryKey::ClientResponse] {
            state.records.remove(&BodyKey {
                exchange_id: id,
                boundary,
            });
        }
    }
    /// Creates the cache, removes stale temporary files, and starts its bounded
    /// storage worker.
    ///
    /// # Errors
    ///
    /// Returns a typed limit or directory error before starting a worker.
    pub fn new(config: BodyStoreConfig) -> Result<Self, BodyStoreError> {
        Self::create(config, true)
    }

    // Replay evidence is registered synchronously from immutable byte sources.
    // Keeping one worker and channel per replay would exhaust OS resources.
    pub(crate) fn replay() -> Result<Self, BodyStoreError> {
        Self::create(BodyStoreConfig::product_default(PathBuf::new()), false)
    }

    fn create(config: BodyStoreConfig, live: bool) -> Result<Self, BodyStoreError> {
        if config.max_bytes == 0
            || config.max_body_bytes == 0
            || config.max_read_bytes == 0
            || config.max_read_bytes > MAX_BODY_READ_BYTES
        {
            return Err(BodyStoreError::InvalidLimits);
        }
        if config.storage == BufferStorage::Disk {
            fs::create_dir_all(&config.root).map_err(|_| BodyStoreError::DirectoryUnavailable)?;
        }
        if config.root.exists() {
            cleanup_owned_files(&config.root)?;
        }
        let (sender, receiver) = if live {
            let (tx, rx) = mpsc::sync_channel(config.queue_capacity.get());
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let inner = Arc::new(BodyStoreInner {
            search_evictions: crate::search::BodyEvictions::default(),
            redact_sensitive: AtomicBool::new(false),
            retain_requests: AtomicBool::new(config.retain_requests),
            request_limit: AtomicU64::new(0),
            retain_responses: AtomicBool::new(true),
            state: Mutex::new(StoreState {
                memory_bytes: Arc::default(),
                mode: config.mode,
                buffer: BufferStatus {
                    installed_ram: live.then(installed_ram).flatten(),
                    eviction_threshold: None,
                    max_bytes: (config.max_bytes != u64::MAX).then_some(config.max_bytes),
                    storage: config.storage,
                    retained_bytes: 0,
                },
                exchange_modes: HashMap::new(),
                records: HashMap::new(),
                terminal_order: VecDeque::new(),
                decoded_order: VecDeque::new(),
                exchange_loss_reasons: HashMap::new(),
                completed_bodies: HashMap::new(),
                last_sequences: HashMap::new(),
                finished: None,
                exports: Vec::new(),
                pending_replays: HashMap::new(),
                discarded: HashSet::new(),
                counters: BodyStoreCounters::default(),
            }),
            config,
            sender,
        });
        if let Some(receiver) = receiver {
            let worker = Arc::downgrade(&inner);
            std::thread::Builder::new()
                .name("transmog-body-store".to_owned())
                .spawn(move || worker_loop(&worker, &receiver))
                .map_err(|_| BodyStoreError::WorkerUnavailable)?;
        }
        Ok(Self {
            inner,
            fallback: None,
        })
    }

    // Reserve the selected IDs before taking metadata snapshots. Individual
    // body readers open later, potentially minutes apart on a large export.
    pub(crate) fn export_bodies(&self, ids: &[ExchangeId]) -> Vec<ExportBodies<'_>> {
        // A separate inspection window can mix its own imported data and
        // references to live bodies. Protect each body at its owning store.
        let mut local = HashSet::new();
        let mut shared = HashSet::new();
        for &id in ids {
            if self.live_source(id).is_some() {
                shared.insert(id);
            } else {
                local.insert(id);
            }
        }
        let mut holds = vec![self.hold_export(local)];
        if let Some(fallback) = &self.fallback
            && !shared.is_empty()
        {
            holds.push(fallback.source.hold_export(shared));
        }
        holds
    }

    fn hold_export(&self, ids: HashSet<ExchangeId>) -> ExportBodies<'_> {
        // Build and release the selection outside the storage lock. Multiple
        // overlapping saves can finish independently, including on error.
        let ids = Arc::new(ids);
        self.lock_state().exports.push(Arc::clone(&ids));
        ExportBodies { store: self, ids }
    }

    pub(crate) fn track_live_history(
        &self,
        catalog: &transmog_session::SessionCatalog,
    ) -> Result<(), BodyStoreError> {
        self.inner
            .sender
            .as_ref()
            .ok_or(BodyStoreError::WorkerUnavailable)?
            .send(WorkerCommand::Track(pressure::LiveHistory::new(
                catalog,
                &self.inner,
            )))
            .map_err(|_| BodyStoreError::WorkerUnavailable)
    }

    /// Runtime observer settings for exact response bytes and optional request
    /// bytes with flow control when the bounded storage queue fills.
    pub fn observer_config(&self) -> ObserverConfig {
        ObserverConfig {
            interest: ObservationInterest {
                lifecycle: true,
                sensitive_headers: true,
                request_body: BodyObservation::Full,
                response_body: BodyObservation::Full,
            },
            queue_capacity: self.inner.config.queue_capacity,
            delivery: ObserverDeliveryPolicy::WaitForCapacity,
            callback_timeout: None,
        }
    }

    /// Current retention mode. Changes apply only to subsequently observed
    /// bytes and never silently delete prior blobs.
    pub fn mode(&self) -> RetentionMode {
        self.lock_state().mode
    }

    /// Changes retention behavior without deleting existing terminal blobs.
    pub fn set_mode(&self, mode: RetentionMode) {
        self.lock_state().mode = mode;
    }

    /// Changes the aggregate policy for future boundaries without spilling existing memory bodies.
    /// Existing leased or active bodies are protected from eviction.
    ///
    /// # Errors
    /// Returns a directory error before selecting disk storage.
    pub(crate) fn prepare_buffer_limit(
        &self,
        limit: BufferLimit,
    ) -> Result<BufferStatus, BodyStoreError> {
        if matches!(limit, BufferLimit::Custom { bytes: 0 }) {
            return Err(BodyStoreError::InvalidLimits);
        }
        let buffer = limit.resolve(self.lock_state().buffer.installed_ram);
        if buffer.storage == BufferStorage::Disk {
            fs::create_dir_all(&self.inner.config.root)
                .map_err(|_| BodyStoreError::DirectoryUnavailable)?;
        }
        Ok(buffer)
    }

    /// Changes the aggregate limit for new bodies; active reads remain protected.
    ///
    /// # Errors
    /// Returns invalid limits or a disk directory failure before changing the cache.
    pub fn set_buffer_limit(&self, limit: BufferLimit) -> Result<BufferStatus, BodyStoreError> {
        let buffer = self.prepare_buffer_limit(limit)?;
        let mut state = self.lock_state();
        state.buffer = buffer;
        enforce_quota(&self.inner, &mut state);
        Ok(BufferStatus {
            retained_bytes: state.retained_bytes(),
            ..state.buffer
        })
    }

    /// Current aggregate storage policy and live byte count.
    pub fn buffer_status(&self) -> BufferStatus {
        let state = self.lock_state();
        BufferStatus {
            retained_bytes: state.retained_bytes(),
            ..state.buffer
        }
    }

    /// Applies saved privacy choices to subsequently observed traffic.
    pub fn set_privacy(&self, requests: bool, responses: bool, redact: bool) {
        self.inner
            .retain_requests
            .store(requests, Ordering::Release);
        self.inner
            .retain_responses
            .store(responses, Ordering::Release);
        self.inner.redact_sensitive.store(redact, Ordering::Release);
    }

    /// Changes the per-request cap for subsequent exchanges; None is Unlimited.
    pub fn set_request_body_limit(&self, limit: Option<u64>) {
        self.inner
            .request_limit
            .store(limit.unwrap_or(0), Ordering::Release);
    }

    /// Returns aggregate retained-byte and loss counters.
    pub fn counters(&self) -> BodyStoreCounters {
        let state = self.lock_state();
        BodyStoreCounters {
            retained_bytes: state.retained_bytes(),
            ..state.counters
        }
    }

    /// Lists known boundaries for one exchange in stable boundary order.
    pub fn metadata(&self, exchange_id: ExchangeId) -> Vec<StoredBodyMetadata> {
        if let Some(source) = self.live_source(exchange_id) {
            return source.metadata(exchange_id);
        }
        let state = self.lock_state();
        [
            BoundaryKey::ClientRequest,
            BoundaryKey::UpstreamRequest,
            BoundaryKey::UpstreamResponse,
            BoundaryKey::ClientResponse,
        ]
        .into_iter()
        .filter_map(|boundary| {
            let key = BodyKey {
                exchange_id,
                boundary,
            };
            state
                .records
                .get(&key)
                .map(|record| record.metadata(key, state.body_completed_without_loss(key)))
        })
        .collect()
    }

    /// Returns one protected exact response head retained for asset creation.
    ///
    /// Values follow the persisted application redaction choice; display DTOs
    /// are bounded separately from this complete head.
    pub(crate) fn response_head(
        &self,
        exchange_id: ExchangeId,
        boundary: ExchangeBoundary,
    ) -> Option<ResponseHead> {
        if let Some(source) = self.live_source(exchange_id) {
            return source.response_head(exchange_id, boundary);
        }
        self.lock_state()
            .records
            .get(&BodyKey {
                exchange_id,
                boundary: BoundaryKey::from_boundary(boundary),
            })
            .and_then(|record| record.response_head.clone())
    }

    /// Reads a bounded retained range while holding an eviction lease.
    ///
    /// # Errors
    ///
    /// Returns a typed lookup, range, limit, or storage failure.
    pub fn read_range(
        &self,
        exchange_id: ExchangeId,
        boundary: ExchangeBoundary,
        offset: u64,
        length: usize,
    ) -> Result<BodyRange, BodyStoreError> {
        self.read_range_inner(exchange_id, boundary, offset, length, false)
    }

    /// Reads one page with an exact source size, preparing compressed archive
    /// random access once. Call from a blocking worker.
    ///
    /// # Errors
    /// Returns a typed lookup, range, limit, or source preparation failure.
    pub fn read_paged_range(
        &self,
        exchange_id: ExchangeId,
        boundary: ExchangeBoundary,
        offset: u64,
        length: usize,
    ) -> Result<BodyRange, BodyStoreError> {
        self.read_range_inner(exchange_id, boundary, offset, length, true)
    }

    /// Per-call byte budget; the full body has no display-size ceiling.
    pub fn range_read_limit(&self) -> usize {
        self.inner.config.max_read_bytes
    }

    fn read_range_inner(
        &self,
        exchange_id: ExchangeId,
        boundary: ExchangeBoundary,
        offset: u64,
        length: usize,
        prepare: bool,
    ) -> Result<BodyRange, BodyStoreError> {
        if let Some(source) = self.live_source(exchange_id) {
            return source.read_range_inner(exchange_id, boundary, offset, length, prepare);
        }
        if length == 0 || length > self.inner.config.max_read_bytes {
            return Err(BodyStoreError::ReadLimitExceeded);
        }
        let key = BodyKey {
            exchange_id,
            boundary: BoundaryKey::from_boundary(boundary),
        };
        let (path, source, memory, retained_bytes, availability) = {
            let mut state = self.lock_state();
            let record = state
                .records
                .get_mut(&key)
                .ok_or(BodyStoreError::UnknownBody)?;
            if offset >= record.retained_bytes && !(offset == 0 && record.retained_bytes == 0) {
                return Err(BodyStoreError::InvalidOffset);
            }
            let path = record.path.clone();
            let source = record.source.clone();
            record.leases = record.leases.saturating_add(1);
            (
                path,
                source,
                record
                    .memory
                    .as_ref()
                    .map(|chunks| memory_range_chunks(chunks, offset, length)),
                record.retained_bytes,
                record.availability,
            )
        };
        let result = if let Some(source) = &source {
            (if prepare {
                source.prepare_ranges()
            } else {
                Ok(())
            })
            .and_then(|()| source.open_at(offset))
            .and_then(|reader| {
                let mut bytes = Vec::new();
                // One additional read observes the ZIP checksum/EOF when this
                // range reaches the end, rather than hiding it behind Take.
                reader.take(length as u64 + 1).read_to_end(&mut bytes)?;
                bytes.truncate(length);
                Ok(bytes)
            })
            .map_err(|_| BodyStoreError::ReadUnavailable)
        } else if let Some(chunks) = memory {
            let reader = MemoryBodyReader::new(chunks);
            (|| -> std::io::Result<Vec<u8>> {
                let mut bytes = Vec::new();
                reader.take(length as u64).read_to_end(&mut bytes)?;
                Ok(bytes)
            })()
            .map_err(|_| BodyStoreError::ReadUnavailable)
        } else {
            path.as_ref()
                .ok_or(BodyStoreError::ReadUnavailable)
                .and_then(|path| read_file_range(path, offset, length))
        };
        let result = result.map(|bytes| BodyRange {
            offset,
            retained_bytes: source
                .as_ref()
                .and_then(|source| source.length())
                .unwrap_or(retained_bytes),
            bytes,
            availability,
        });
        let mut state = self.lock_state();
        if let Some(record) = state.records.get_mut(&key) {
            record.leases = record.leases.saturating_sub(1);
        }
        enforce_quota(&self.inner, &mut state);
        result
    }

    // Called on a blocking worker. Only cache complete, immutable bodies.
    pub(crate) fn decoded(
        &self,
        exchange_id: ExchangeId,
        boundary: ExchangeBoundary,
    ) -> Result<Arc<DecodedBody>, crate::AppError> {
        if let Some(source) = self.live_source(exchange_id) {
            return source.decoded(exchange_id, boundary);
        }
        let key = BodyKey {
            exchange_id,
            boundary: BoundaryKey::from_boundary(boundary),
        };
        let slot = {
            let mut state = self.lock_state();
            let record = state
                .records
                .get_mut(&key)
                .filter(|record| {
                    record.terminal
                        && record.availability == BodyAvailability::Complete
                        && !record.content_codings.is_empty()
                })
                .ok_or_else(decode_unavailable)?;
            let slot = record
                .decoded
                .get_or_insert_with(DecodedSlot::default)
                .clone();
            state.decoded_order.retain(|item| *item != key);
            state.decoded_order.push_back(key);
            // Older entries can always be regenerated from retained bytes.
            if state.decoded_order.len() > 4
                && let Some(old) = state.decoded_order.pop_front()
                && let Some(record) = state.records.get_mut(&old)
            {
                record.decoded = None;
            }
            slot
        };
        let mut cached = slot.lock().map_err(|_| decode_unavailable())?;
        if let Some(body) = cached.as_ref() {
            return Ok(body.clone());
        }
        let mut lease = self
            .open_complete(exchange_id, boundary)
            .map_err(|_| decode_unavailable())?;
        let metadata = lease.metadata().clone();
        let mut output = crate::body_buffer::BodyBuffer::default();
        tokio::runtime::Handle::current().block_on(crate::response_file::decode_into(
            &mut lease,
            &mut output,
            &metadata.content_codings,
            metadata.length_known.then_some(metadata.retained_bytes),
            u64::MAX,
            &AtomicBool::new(false),
        ))?;
        let body = Arc::new(DecodedBody(output));
        *cached = Some(body.clone());
        Ok(body)
    }

    /// Opens a complete retained body while preventing circular eviction.
    ///
    /// # Errors
    /// Returns an unavailable error unless the exact body is terminal,
    /// complete, and readable.
    pub fn open_complete(
        &self,
        exchange_id: ExchangeId,
        boundary: ExchangeBoundary,
    ) -> Result<BodyReadLease, BodyStoreError> {
        self.open_context(exchange_id, boundary, true)
    }

    pub(crate) fn open_context(
        &self,
        exchange_id: ExchangeId,
        boundary: ExchangeBoundary,
        complete: bool,
    ) -> Result<BodyReadLease, BodyStoreError> {
        if let Some(source) = self.live_source(exchange_id) {
            return source.open_context(exchange_id, boundary, complete);
        }
        let key = BodyKey {
            exchange_id,
            boundary: BoundaryKey::from_boundary(boundary),
        };
        let (path, source, memory, metadata, prefix_limit) = {
            let mut state = self.lock_state();
            let body_completed = state.body_completed_without_loss(key);
            let record = state
                .records
                .get_mut(&key)
                .ok_or(BodyStoreError::UnknownBody)?;
            if complete && (record.availability != BodyAvailability::Complete || !record.terminal) {
                return Err(BodyStoreError::ReadUnavailable);
            }
            let path = record.path.clone();
            let source = record.source.clone();
            record.leases = record.leases.saturating_add(1);
            (
                path,
                source,
                record.memory.clone(),
                record.metadata(key, body_completed),
                record.prefix_limit,
            )
        };
        let reader = if let Some(source) = source {
            source.open()
        } else if let Some(chunks) = memory {
            Ok(Box::new(MemoryBodyReader::new(chunks)) as Box<dyn Read + Send>)
        } else if metadata.retained_bytes == 0 {
            Ok(Box::new(std::io::empty()) as Box<dyn Read + Send>)
        } else {
            path.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
                .and_then(std::fs::File::open)
                .map(|file| Box::new(file) as Box<dyn Read + Send>)
        };
        if let Ok(reader) = reader {
            Ok(BodyReadLease {
                reader,
                key,
                inner: Arc::clone(&self.inner),
                metadata,
                prefix_limit,
            })
        } else {
            let mut state = self.lock_state();
            if let Some(record) = state.records.get_mut(&key) {
                record.leases = record.leases.saturating_sub(1);
            }
            Err(BodyStoreError::ReadUnavailable)
        }
    }

    pub(crate) fn register_frozen(
        &self,
        metadata: &StoredBodyMetadata,
        headers: &HeaderBlock,
        response: Option<ResponseHead>,
        source: Arc<dyn SavedBodySource>,
    ) {
        let id = ExchangeId(
            u128::from_str_radix(&metadata.exchange_id, 16).expect("internal exchange identity"),
        );
        let boundary =
            crate::inspector::parse_boundary(metadata.boundary).expect("internal boundary");
        self.register_saved(
            id,
            boundary,
            headers,
            response,
            source,
            metadata.observed_bytes,
            metadata.availability == BodyAvailability::Complete,
        );
        if let Some(record) = self.lock_state().records.get_mut(&BodyKey {
            exchange_id: id,
            boundary: BoundaryKey::from_boundary(boundary),
        }) {
            record.availability = metadata.availability;
            record.reason.clone_from(&metadata.reason);
            record.sha256.clone_from(&metadata.sha256);
        }
    }

    /// Waits until all observer events accepted before this call have reached
    /// the storage worker.
    ///
    /// # Errors
    ///
    /// Returns [`BodyStoreError::WorkerUnavailable`] if the worker exited.
    pub fn flush(&self) -> Result<(), BodyStoreError> {
        if let Some(fallback) = &self.fallback {
            fallback.source.flush()?;
        }
        let Some(worker) = &self.inner.sender else {
            return Ok(());
        };
        let (sender, receiver) = mpsc::channel();
        worker
            .send(WorkerCommand::Flush(sender))
            .map_err(|_| BodyStoreError::WorkerUnavailable)?;
        receiver
            .recv()
            .map_err(|_| BodyStoreError::WorkerUnavailable)
    }

    /// Removes terminal cache blobs outside active reads and exports.
    /// Returns the number of deleted boundaries.
    ///
    /// # Errors
    ///
    /// Returns a worker failure when preceding writes cannot be flushed.
    pub fn purge_terminal(&self) -> Result<usize, BodyStoreError> {
        self.flush()?;
        let mut state = self.lock_state();
        let keys = state
            .records
            .iter()
            .filter_map(|(key, record)| {
                (record.terminal
                    && record.leases == 0
                    && record.source.is_none()
                    && !state.exporting(key.exchange_id))
                .then_some(*key)
            })
            .collect::<Vec<_>>();
        for key in &keys {
            if let Some(record) = state.records.remove(key) {
                self.inner
                    .search_evictions
                    .evicted(key.exchange_id, key.boundary.name());
                remove_record_file(&record);
                state.counters.retained_bytes =
                    state
                        .counters
                        .retained_bytes
                        .saturating_sub(if record.memory.is_none() {
                            record.retained_bytes
                        } else {
                            0
                        });
            }
        }
        state.terminal_order.retain(|key| !keys.contains(key));
        Ok(keys.len())
    }

    pub(crate) fn deferred_forget_entries(
        &self,
    ) -> impl FnOnce(&[ExchangeId]) + Send + 'static + use<> {
        let inner = Arc::downgrade(&self.inner);
        let fallback = self.fallback.as_ref().map(Arc::downgrade);
        move |ids| {
            if let Some(inner) = inner.upgrade() {
                let store = Self {
                    inner,
                    fallback: fallback.and_then(|fallback| fallback.upgrade()),
                };
                let _ = store.forget_entries(ids);
            }
        }
    }

    pub(crate) fn forget_entries(&self, ids: &[ExchangeId]) -> Result<(), BodyStoreError> {
        let synchronized = self.flush();
        let ids = ids.iter().copied().collect::<HashSet<_>>();
        self.lock_state().forget(&ids, synchronized.is_err(), false);
        synchronized
    }

    fn prepare_event(&self, event: ObserverEvent) -> ObserverEvent {
        if self.inner.redact_sensitive.load(Ordering::Acquire) {
            event.redacted()
        } else {
            event
        }
    }

    #[cfg(test)]
    fn enqueue(&self, event: ObserverEvent) {
        if let Err(mpsc::SendError(WorkerCommand::Event(event))) = self
            .inner
            .sender
            .as_ref()
            .unwrap()
            .send(WorkerCommand::Event(Box::new(self.prepare_event(event))))
        {
            mark_dropped_event(&self.inner, &event);
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, StoreState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Observer for BodyStore {
    fn on_event(&self, event: ObserverEvent) -> BoxObserverFuture<'_> {
        Box::pin(async move {
            let command = WorkerCommand::Event(Box::new(self.prepare_event(event)));
            let worker = self
                .inner
                .sender
                .as_ref()
                .ok_or_else(|| ObserverError::new("Replay evidence is read-only"))?;
            let result = match worker.try_send(command) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Full(command)) => {
                    let sender = worker.clone();
                    // Only saturated sends need a blocking-pool task. The
                    // dedicated storage thread drains the finite queue while
                    // the async observer and its producers wait for capacity.
                    tokio::task::spawn_blocking(move || sender.send(command))
                        .await
                        .map_err(|_| ObserverError::new("body-store sender task failed"))?
                }
                Err(mpsc::TrySendError::Disconnected(command)) => Err(mpsc::SendError(command)),
            };
            if let Err(mpsc::SendError(WorkerCommand::Event(event))) = result {
                mark_dropped_event(&self.inner, &event);
                return Err(ObserverError::new("body-store worker disconnected"));
            }
            Ok(())
        })
    }
}

fn worker_loop(inner: &std::sync::Weak<BodyStoreInner>, receiver: &mpsc::Receiver<WorkerCommand>) {
    use std::sync::mpsc::RecvTimeoutError;
    let mut history: Option<pressure::LiveHistory> = None;
    loop {
        let result = match history.as_ref() {
            None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(history) => receiver.recv_timeout(history.until_sample()),
        };
        let Some(inner) = inner.upgrade() else {
            break;
        };
        let mut flush_done = None;
        match result {
            Ok(WorkerCommand::Event(event)) => process_event(&inner, *event),
            Ok(WorkerCommand::Track(watch)) => history = Some(watch),
            Ok(WorkerCommand::Flush(done)) => {
                if let Some(history) = &mut history {
                    history.release_evicted(&inner);
                }
                flush_done = Some(done);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Ok(WorkerCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
        }
        if let Some(history) = &mut history
            && history.until_sample().is_zero()
        {
            history.sample(&inner);
        }
        if let Some(done) = flush_done {
            // The caller can drop its last cache handle as soon as flush returns.
            drop(inner);
            let _ = done.send(());
        }
    }
}

fn process_event(inner: &BodyStoreInner, event: ObserverEvent) {
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.discarded.contains(&event.exchange_id) {
        if matches!(
            event.kind,
            ObserverEventKind::Completed(_) | ObserverEventKind::Failed(_)
        ) {
            state.discarded.remove(&event.exchange_id);
        }
        return;
    }
    let prior = state
        .last_sequences
        .insert(event.exchange_id, event.sequence)
        .unwrap_or(0);
    if event.sequence > prior.saturating_add(1) {
        mark_exchange_loss(
            &mut state,
            event.exchange_id,
            "observer delivery sequence gap",
        );
    }
    match event.kind {
        ObserverEventKind::BodyCompleted { boundary } => {
            state
                .completed_bodies
                .entry(event.exchange_id)
                .or_default()
                .insert(BoundaryKey::from_boundary(boundary));
        }
        ObserverEventKind::ExchangeStarted { .. } => {
            let retention = ExchangeRetention {
                mode: state.mode,
                requests: inner.retain_requests.load(Ordering::Acquire),
                request_limit: inner.request_limit.load(Ordering::Acquire),
                responses: inner.retain_responses.load(Ordering::Acquire),
            };
            state.exchange_modes.insert(event.exchange_id, retention);
        }
        ObserverEventKind::ResponseHeadObserved { boundary, head, .. } => {
            observe_head(inner, &mut state, event.exchange_id, boundary, &head);
        }
        ObserverEventKind::RequestHeadObserved { boundary, head } => {
            observe_headers(
                inner,
                &mut state,
                event.exchange_id,
                boundary,
                &head.headers,
            );
        }
        ObserverEventKind::ResponseHeadFinalized(head) => observe_head(
            inner,
            &mut state,
            event.exchange_id,
            ExchangeBoundary::ClientResponse,
            &head,
        ),
        ObserverEventKind::BodyChunk(chunk) => {
            let key = BodyKey {
                exchange_id: event.exchange_id,
                boundary: BoundaryKey::from_boundary(chunk.boundary),
            };
            let after_end = state
                .completed_bodies
                .get(&event.exchange_id)
                .is_some_and(|boundaries| boundaries.contains(&key.boundary));
            observe_chunk(inner, &mut state, key, chunk, after_end);
            if after_end
                && let Some(record) = state.records.get_mut(&key)
                && record.availability != BodyAvailability::Disabled
            {
                record.availability = BodyAvailability::Lost;
                record.reason = Some("body bytes were observed after its completion marker".into());
            }
        }
        ObserverEventKind::Completed(_) => {
            finalize_exchange(inner, &mut state, event.exchange_id, None);
            state.exchange_modes.remove(&event.exchange_id);
            state.last_sequences.remove(&event.exchange_id);
            state.exchange_loss_reasons.remove(&event.exchange_id);
        }
        ObserverEventKind::Failed(failure) => {
            finalize_exchange(inner, &mut state, event.exchange_id, Some(&failure));
            state.exchange_modes.remove(&event.exchange_id);
            state.last_sequences.remove(&event.exchange_id);
            state.exchange_loss_reasons.remove(&event.exchange_id);
        }
        _ => {}
    }
}

fn exchange_mode(
    inner: &BodyStoreInner,
    state: &StoreState,
    id: ExchangeId,
    direction: BodyDirection,
) -> RetentionMode {
    state
        .exchange_modes
        .get(&id)
        .copied()
        .unwrap_or(ExchangeRetention {
            mode: state.mode,
            requests: inner.retain_requests.load(Ordering::Acquire),
            request_limit: inner.request_limit.load(Ordering::Acquire),
            responses: inner.retain_responses.load(Ordering::Acquire),
        })
        .for_direction(direction)
}

fn observe_head(
    inner: &BodyStoreInner,
    state: &mut StoreState,
    exchange_id: ExchangeId,
    boundary: ExchangeBoundary,
    head: &ResponseHead,
) {
    observe_headers(inner, state, exchange_id, boundary, &head.headers);
    if let Some(record) = state.records.get_mut(&BodyKey {
        exchange_id,
        boundary: BoundaryKey::from_boundary(boundary),
    }) {
        record.response_head = Some(head.clone());
    }
}

fn observe_headers(
    inner: &BodyStoreInner,
    state: &mut StoreState,
    exchange_id: ExchangeId,
    boundary: ExchangeBoundary,
    headers: &HeaderBlock,
) {
    let key = BodyKey {
        exchange_id,
        boundary: BoundaryKey::from_boundary(boundary),
    };
    let mode = exchange_mode(inner, state, exchange_id, key.boundary.direction());
    let storage = state.buffer.storage;
    let loss_reason = state.exchange_loss_reasons.get(&exchange_id).copied();
    let record = state
        .records
        .entry(key)
        .or_insert_with(|| StoredBody::for_capture(mode, storage, loss_reason));
    let content_type = header_text(headers, "content-type");
    if let Some(content_type) = content_type {
        record.media_type = content_type
            .split(';')
            .next()
            .map(|value| value.trim().to_ascii_lowercase());
        record.charset =
            content_type_charset(&content_type).map(|value| value.to_ascii_lowercase());
    }
    record.content_codings = crate::response_assets::asset_codings(headers);
}

fn observe_chunk(
    inner: &BodyStoreInner,
    state: &mut StoreState,
    key: BodyKey,
    chunk: ObservedBodyChunk,
    after_end: bool,
) {
    let exchange_id = key.exchange_id;
    let mode = exchange_mode(inner, state, exchange_id, key.boundary.direction());
    let request_limit = state.exchange_modes.get(&exchange_id).map_or_else(
        || inner.request_limit.load(Ordering::Acquire),
        |retention| retention.request_limit,
    );
    let boundary_limit = if key.boundary.direction() == BodyDirection::Request && request_limit > 0
    {
        inner.config.max_body_bytes.min(request_limit)
    } else {
        inner.config.max_body_bytes
    };
    let loss_reason = state.exchange_loss_reasons.get(&exchange_id).copied();
    let storage = state.buffer.storage;
    let record = state
        .records
        .entry(key)
        .or_insert_with(|| StoredBody::for_capture(mode, storage, loss_reason));
    if loss_reason.is_some() || after_end || record.retained_bytes < record.observed_bytes {
        record.prefix_limit = record.prefix_limit.min(record.retained_bytes);
    }
    record.observed_bytes = record
        .observed_bytes
        .saturating_add(u64::try_from(chunk.byte_count).unwrap_or(u64::MAX));
    if mode == RetentionMode::Off {
        record.availability = BodyAvailability::Disabled;
        record.reason = Some("body retention was disabled".to_owned());
        return;
    }
    // An empty frame omits no bytes and needs no quota allocation.
    if chunk.byte_count == 0 && chunk.sample.as_ref().is_none_or(bytes::Bytes::is_empty) {
        return;
    }
    if loss_reason.is_some()
        || chunk.truncated
        || chunk
            .sample
            .as_ref()
            .is_none_or(|sample| sample.len() != chunk.byte_count)
    {
        record.availability = BodyAvailability::Lost;
        record
            .reason
            .get_or_insert_with(|| "observer did not provide every body byte".to_owned());
    }
    let Some(sample) = chunk.sample else {
        return;
    };
    let sample = &sample[..sample.len().min(chunk.byte_count)];
    if sample.is_empty() {
        return;
    }
    let per_body_remaining = boundary_limit.saturating_sub(record.retained_bytes);
    let desired = u64::try_from(sample.len())
        .unwrap_or(u64::MAX)
        .min(per_body_remaining);
    if desired == 0 {
        record.availability = BodyAvailability::Truncated;
        record.reason = Some("per-body retention limit reached".to_owned());
        return;
    }
    retain_chunk(inner, state, key, sample, desired, mode);
}

fn retain_chunk(
    inner: &BodyStoreInner,
    state: &mut StoreState,
    key: BodyKey,
    sample: &[u8],
    desired: u64,
    mode: RetentionMode,
) {
    let record = state.records.get(&key).expect("record exists");
    let shared = if record.memory.is_some() {
        let offset = record.retained_bytes;
        matching_memory(
            state,
            key,
            offset,
            &sample[..usize::try_from(desired).unwrap_or(sample.len())],
        )
    } else {
        None
    };
    let shared_bytes = shared.as_ref().map_or(0, |chunks| {
        chunks.iter().map(|chunk| chunk.len() as u64).sum::<u64>()
    });
    make_capacity(inner, state, desired - shared_bytes, Some(key), mode);
    let aggregate_remaining = state
        .buffer
        .max_bytes
        .unwrap_or(u64::MAX)
        .saturating_sub(state.retained_bytes());
    let take = usize::try_from(desired.min(shared_bytes.saturating_add(aggregate_remaining)))
        .unwrap_or(sample.len());
    if take == 0 {
        let record = state.records.get_mut(&key).expect("record exists");
        record.availability = if mode == RetentionMode::StopWhenFull {
            BodyAvailability::QuotaOmitted
        } else {
            BodyAvailability::Truncated
        };
        record.reason = Some("aggregate retention quota reached".to_owned());
        return;
    }
    let record = state.records.get_mut(&key).expect("record exists");
    if append_body(
        record,
        &inner.config.root,
        key,
        &sample[..take],
        shared,
        &state.memory_bytes,
    )
    .is_err()
    {
        record.availability = BodyAvailability::Lost;
        record.reason = Some("body cache write failed".to_owned());
        state.counters.storage_failures = state.counters.storage_failures.saturating_add(1);
        return;
    }
    record.retained_bytes = record
        .retained_bytes
        .saturating_add(u64::try_from(take).unwrap_or(u64::MAX));
    record.hasher.update(&sample[..take]);
    state.counters.retained_bytes =
        state
            .counters
            .retained_bytes
            .saturating_add(if record.memory.is_none() {
                u64::try_from(take).unwrap_or(u64::MAX)
            } else {
                0
            });
    if take < sample.len() || desired < u64::try_from(sample.len()).unwrap_or(u64::MAX) {
        record.availability = BodyAvailability::Truncated;
        record.reason = Some("body retention quota reached".to_owned());
    }
}

fn append_body(
    record: &mut StoredBody,
    root: &Path,
    key: BodyKey,
    bytes: &[u8],
    shared: Option<Vec<MemoryChunk>>,
    resident: &Arc<AtomicU64>,
) -> std::io::Result<()> {
    if let Some(chunks) = &mut record.memory {
        // Own exactly these bytes: a short retained prefix must not pin a larger source sample.
        let shared_bytes = shared
            .as_ref()
            .map_or(0, |parts| parts.iter().map(|part| part.len()).sum());
        if let Some(shared) = shared {
            chunks.extend(shared);
        }
        if shared_bytes < bytes.len() {
            chunks.push(MemoryChunk::owned(
                &bytes[shared_bytes..],
                record.retained_bytes + shared_bytes as u64,
                resident,
            ));
        }
    } else {
        let path = partial_path(root, key);
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?
            .write_all(bytes)?;
        record.path = Some(path);
    }
    Ok(())
}

fn make_capacity(
    inner: &BodyStoreInner,
    state: &mut StoreState,
    desired: u64,
    protected: Option<BodyKey>,
    mode: RetentionMode,
) {
    if mode != RetentionMode::Circular {
        return;
    }
    while state.retained_bytes().saturating_add(desired)
        > state.buffer.max_bytes.unwrap_or(u64::MAX)
    {
        let Some(candidate) = state.terminal_order.iter().copied().find(|key| {
            Some(*key) != protected
                && !state.exporting(key.exchange_id)
                && state
                    .records
                    .get(key)
                    .is_some_and(|record| record.terminal && record.leases == 0)
        }) else {
            break;
        };
        state.terminal_order.retain(|key| *key != candidate);
        if let Some(record) = state.records.get_mut(&candidate) {
            if let Some(path) = record.path.take() {
                let _ = fs::remove_file(path);
            }
            state.counters.retained_bytes =
                state
                    .counters
                    .retained_bytes
                    .saturating_sub(if record.memory.is_none() {
                        record.retained_bytes
                    } else {
                        0
                    });
            record.memory = None;
            record.retained_bytes = 0;
            record.availability = BodyAvailability::Evicted;
            inner
                .search_evictions
                .evicted(candidate.exchange_id, candidate.boundary.name());
            record.decoded = None;
            record.reason = Some("evicted by circular response-body quota".to_owned());
            record.sha256 = None;
            state.counters.evicted_bodies = state.counters.evicted_bodies.saturating_add(1);
        }
    }
}

fn enforce_quota(inner: &BodyStoreInner, state: &mut StoreState) {
    make_capacity(inner, state, 0, None, RetentionMode::Circular);
}

fn finalize_exchange(
    inner: &BodyStoreInner,
    state: &mut StoreState,
    exchange_id: ExchangeId,
    failure: Option<&transmog_core::intercept::ExchangeFailure>,
) {
    if let Some(finished) = &mut state.finished {
        finished.insert(exchange_id);
    }
    let completed_bodies = state
        .completed_bodies
        .remove(&exchange_id)
        .unwrap_or_default();
    for key in BodyKey::for_exchange(exchange_id) {
        let Some(record) = state.records.get_mut(&key) else {
            continue;
        };
        record.terminal = true;
        if let Some(path) = record.path.clone() {
            let final_path = final_path(&inner.config.root, key);
            if fs::rename(&path, &final_path).is_ok() {
                record.path = Some(final_path);
            } else {
                record.availability = BodyAvailability::Lost;
                record.reason = Some("body cache finalization failed".to_owned());
                state.counters.storage_failures = state.counters.storage_failures.saturating_add(1);
            }
        }
        if record.retained_bytes > 0 {
            record.sha256 = Some(hex::encode(record.hasher.clone().finalize()));
            state.terminal_order.push_back(key);
        }
        if record.availability == BodyAvailability::Capturing {
            record.availability = match failure {
                Some(failure) if !completed_bodies.contains(&key.boundary) => {
                    record.reason = Some(format!(
                        "exchange failed at {:?} ({:?}) before this body completed",
                        failure.stage, failure.kind
                    ));
                    BodyAvailability::Lost
                }
                _ => BodyAvailability::Complete,
            };
        }
    }
    enforce_quota(inner, state);
}

fn mark_dropped_event(inner: &BodyStoreInner, event: &ObserverEvent) {
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.counters.dropped_events = state.counters.dropped_events.saturating_add(1);
    if let ObserverEventKind::BodyChunk(chunk) = &event.kind {
        let key = BodyKey {
            exchange_id: event.exchange_id,
            boundary: BoundaryKey::from_boundary(chunk.boundary),
        };
        let storage = state.buffer.storage;
        let record = state
            .records
            .entry(key)
            .or_insert_with(|| StoredBody::new(BodyAvailability::Lost, storage));
        record.observed_bytes = record
            .observed_bytes
            .saturating_add(u64::try_from(chunk.byte_count).unwrap_or(u64::MAX));
    }
    mark_exchange_loss(
        &mut state,
        event.exchange_id,
        "body-store worker disconnected",
    );
}

fn mark_exchange_loss(state: &mut StoreState, exchange_id: ExchangeId, reason: &'static str) {
    state
        .exchange_loss_reasons
        .entry(exchange_id)
        .or_insert(reason);
    for key in BodyKey::for_exchange(exchange_id) {
        if let Some(record) = state.records.get_mut(&key)
            && !record.terminal
            && matches!(
                record.availability,
                BodyAvailability::Capturing | BodyAvailability::Complete | BodyAvailability::Lost
            )
        {
            record.availability = BodyAvailability::Lost;
            record.reason.get_or_insert_with(|| reason.to_owned());
        }
    }
}

fn header_text(headers: &HeaderBlock, name: &str) -> Option<String> {
    headers
        .iter()
        .find(|field| field.name_eq(name))
        .and_then(|field| std::str::from_utf8(field.value()).ok())
        .map(ToOwned::to_owned)
}

fn partial_path(root: &Path, key: BodyKey) -> PathBuf {
    root.join(format!(
        "{:032x}-{}.part",
        key.exchange_id.0,
        key.boundary.name()
    ))
}

fn final_path(root: &Path, key: BodyKey) -> PathBuf {
    root.join(format!(
        "{:032x}-{}.body",
        key.exchange_id.0,
        key.boundary.name()
    ))
}

fn cleanup_owned_files(root: &Path) -> Result<(), BodyStoreError> {
    for entry in fs::read_dir(root).map_err(|_| BodyStoreError::DirectoryUnavailable)? {
        let entry = entry.map_err(|_| BodyStoreError::DirectoryUnavailable)?;
        let path = entry.path();
        let owned = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| matches!(extension, "part" | "body" | "preview"));
        if owned && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            fs::remove_file(path).map_err(|_| BodyStoreError::DirectoryUnavailable)?;
        }
    }
    Ok(())
}

fn read_file_range(path: &Path, offset: u64, length: usize) -> Result<Vec<u8>, BodyStoreError> {
    let mut file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|_| BodyStoreError::ReadUnavailable)?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| BodyStoreError::ReadUnavailable)?;
    let mut bytes = vec![0; length];
    let read = file
        .read(&mut bytes)
        .map_err(|_| BodyStoreError::ReadUnavailable)?;
    bytes.truncate(read);
    Ok(bytes)
}

fn remove_record_file(record: &StoredBody) {
    if let Some(path) = &record.path {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::poll_fn,
        net::SocketAddr,
        task::Poll,
        time::{Duration, SystemTime},
    };

    use bytes::Bytes;
    use transmog_core::{
        ConnectionId, HeaderField, HttpLegVersion, SessionId, SessionMetadata, StreamId, Target,
        intercept::{
            CompletedExchange, ExchangeFailure, ExchangeFailureKind, ExchangeMetadata,
            ExchangeStage,
        },
        observe::ObservedBodyChunk,
        performance::{Milestone, PerformanceEvidence, TimingPoint},
    };

    use super::*;

    fn root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "transmog-body-store-{}-{}-{name}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn config(root: PathBuf, max_bytes: u64) -> BodyStoreConfig {
        BodyStoreConfig {
            root,
            storage: BufferStorage::Disk,
            use_product_preferences: false,
            mode: RetentionMode::Circular,
            max_bytes,
            max_body_bytes: max_bytes,
            queue_capacity: NonZeroUsize::new(8).unwrap(),
            max_read_bytes: 1024,
            retain_requests: false,
        }
    }

    fn event(id: u128, sequence: u64, kind: ObserverEventKind) -> ObserverEvent {
        ObserverEvent {
            exchange_id: ExchangeId(id),
            sequence,
            kind,
        }
    }

    fn started(id: u128) -> ObserverEvent {
        event(
            id,
            1,
            ObserverEventKind::ExchangeStarted {
                metadata: metadata(id),
            },
        )
    }

    fn metadata(id: u128) -> Arc<ExchangeMetadata> {
        let session = SessionMetadata {
            session_id: SessionId(id),
            downstream_connection_id: ConnectionId(id),
            stream_id: StreamId(id),
            client_addr: "127.0.0.1:1".parse::<SocketAddr>().unwrap(),
            client_identity: transmog_core::ClientIdentity::default(),
            proxy_addr: "127.0.0.1:2".parse::<SocketAddr>().unwrap(),
            ingress_version: HttpLegVersion::Http1,
            egress_version: None,
        };
        Arc::new(ExchangeMetadata::from_session(
            &session,
            Target {
                scheme: "https".to_owned(),
                authority: "example.test".to_owned(),
                host: "example.test".to_owned(),
                port: 443,
                path: "/".to_owned(),
                query: None,
            },
        ))
    }

    fn head(id: u128, sequence: u64) -> ObserverEvent {
        event(
            id,
            sequence,
            ObserverEventKind::ResponseHeadObserved {
                boundary: ExchangeBoundary::UpstreamResponse,
                ended_at_headers: false,
                head: transmog_core::ResponseHead {
                    status: 200,
                    source_version: HttpLegVersion::Http1,
                    headers: HeaderBlock::from_fields(vec![
                        HeaderField::try_new("content-type", "text/plain; charset=utf-8").unwrap(),
                        HeaderField::try_new("content-encoding", "br").unwrap(),
                    ]),
                },
            },
        )
    }

    fn chunk(id: u128, sequence: u64, bytes: &'static [u8]) -> ObserverEvent {
        event(
            id,
            sequence,
            ObserverEventKind::BodyChunk(ObservedBodyChunk {
                boundary: ExchangeBoundary::UpstreamResponse,
                byte_count: bytes.len(),
                sample: Some(Bytes::from_static(bytes)),
                truncated: false,
            }),
        )
    }

    fn completed(id: u128, sequence: u64) -> ObserverEvent {
        event(
            id,
            sequence,
            ObserverEventKind::Completed(CompletedExchange {
                metadata: metadata(id),
                request_head: transmog_core::RequestHead {
                    method: "GET".to_owned(),
                    target: Target {
                        scheme: "https".to_owned(),
                        authority: "example.test".to_owned(),
                        host: "example.test".to_owned(),
                        port: 443,
                        path: "/".to_owned(),
                        query: None,
                    },
                    source_version: HttpLegVersion::Http1,
                    headers: HeaderBlock::default(),
                },
                response_head: transmog_core::ResponseHead {
                    status: 200,
                    source_version: HttpLegVersion::Http1,
                    headers: HeaderBlock::default(),
                },
            }),
        )
    }

    fn push(store: &BodyStore, events: impl IntoIterator<Item = ObserverEvent>) {
        for event in events {
            store.enqueue(event);
        }
        store.flush().unwrap();
    }

    fn boundary_chunk(
        id: u128,
        sequence: u64,
        boundary: ExchangeBoundary,
        bytes: &[u8],
    ) -> ObserverEvent {
        event(
            id,
            sequence,
            ObserverEventKind::BodyChunk(ObservedBodyChunk {
                boundary,
                byte_count: bytes.len(),
                sample: Some(Bytes::copy_from_slice(bytes)),
                truncated: false,
            }),
        )
    }

    #[test]
    fn paired_memory_sharing_handles_interleaved_different_chunk_boundaries_at_full_quota() {
        for reverse in [false, true] {
            let root = root("paired-memory");
            let mut settings = config(root.clone(), 8);
            settings.storage = BufferStorage::Memory;
            settings.mode = RetentionMode::StopWhenFull;
            let store = BodyStore::new(settings).unwrap();
            let mut a = ExchangeBoundary::UpstreamResponse;
            let mut b = ExchangeBoundary::ClientResponse;
            if reverse {
                std::mem::swap(&mut a, &mut b);
            }
            push(
                &store,
                [
                    started(1),
                    boundary_chunk(1, 2, a, b"ab"),
                    boundary_chunk(1, 3, b, b"abcd"),
                    boundary_chunk(1, 4, a, b"cdefgh"),
                    boundary_chunk(1, 5, b, b"efgh"),
                    completed(1, 6),
                ],
            );
            assert_eq!(store.counters().retained_bytes, 8);
            assert_eq!(store.buffer_status().retained_bytes, 8);
            for boundary in [a, b] {
                let range = store.read_range(ExchangeId(1), boundary, 0, 8).unwrap();
                assert_eq!(range.bytes, b"abcdefgh");
                assert_eq!(range.availability, BodyAvailability::Complete);
            }
            // Clearing rows cannot undercount bytes still pinned by a reader.
            let mut lease = store.open_complete(ExchangeId(1), b).unwrap();
            store.forget_entries(&[ExchangeId(1)]).unwrap();
            assert_eq!(store.counters().retained_bytes, 8);
            let mut bytes = Vec::new();
            lease.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"abcdefgh");
            drop(lease);
            assert_eq!(store.counters().retained_bytes, 0);
            drop(store);
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn arbitrary_stream_splits_keep_only_one_unchanged_body_allocation() {
        let root = root("paired-random-splits");
        let mut settings = config(root.clone(), 1024);
        settings.storage = BufferStorage::Memory;
        settings.mode = RetentionMode::StopWhenFull;
        let store = BodyStore::new(settings).unwrap();
        let bytes = (0..1024_u32)
            .map(|i| i.to_le_bytes()[0])
            .collect::<Vec<_>>();
        let mut random = 0x1234_5678_u64;
        for id in 0..20 {
            push(&store, [started(id)]);
            let mut positions = [0, 0];
            let mut sequence = 2;
            while positions != [bytes.len(); 2] {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let side = usize::from(random & 1 != 0);
                let start = positions[side];
                if start == bytes.len() {
                    continue;
                }
                let end = (start + 1 + usize::from(random.to_le_bytes()[1]) % 83).min(bytes.len());
                let boundary = if side == 0 {
                    ExchangeBoundary::UpstreamResponse
                } else {
                    ExchangeBoundary::ClientResponse
                };
                push(
                    &store,
                    [boundary_chunk(id, sequence, boundary, &bytes[start..end])],
                );
                sequence += 1;
                positions[side] = end;
            }
            push(&store, [completed(id, sequence)]);
            assert_eq!(store.counters().retained_bytes, bytes.len() as u64);
            for boundary in [
                ExchangeBoundary::UpstreamResponse,
                ExchangeBoundary::ClientResponse,
            ] {
                assert_eq!(
                    store
                        .read_range(ExchangeId(id), boundary, 0, bytes.len())
                        .unwrap()
                        .bytes,
                    bytes
                );
            }
            store.forget_entries(&[ExchangeId(id)]).unwrap();
            assert_eq!(store.counters().retained_bytes, 0);
        }
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn paired_memory_sharing_preserves_modifications_and_does_not_cross_exchanges() {
        let root = root("paired-modified");
        let mut settings = config(root.clone(), 64);
        settings.storage = BufferStorage::Memory;
        settings.retain_requests = true;
        let store = BodyStore::new(settings).unwrap();
        let up = ExchangeBoundary::UpstreamResponse;
        let client = ExchangeBoundary::ClientResponse;
        push(
            &store,
            [
                started(1),
                boundary_chunk(1, 2, up, b"abcdefgh"),
                boundary_chunk(1, 3, client, b"ABCD"),
                boundary_chunk(1, 4, client, b"efgh"),
                completed(1, 5),
                started(2),
                boundary_chunk(2, 2, up, b"abcdefgh"),
                completed(2, 3),
            ],
        );
        assert_eq!(store.counters().retained_bytes, 20);
        assert_eq!(
            store.read_range(ExchangeId(1), client, 0, 8).unwrap().bytes,
            b"ABCDefgh"
        );
        assert_eq!(
            store.read_range(ExchangeId(1), up, 0, 8).unwrap().bytes,
            b"abcdefgh"
        );
        store.forget_entries(&[ExchangeId(1)]).unwrap();
        assert_eq!(store.counters().retained_bytes, 8);
        assert_eq!(store.purge_terminal().unwrap(), 1);
        assert_eq!(store.counters().retained_bytes, 0);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn shared_memory_eviction_keeps_a_leased_opposite_boundary_readable() {
        let root = root("paired-eviction");
        let mut settings = config(root.clone(), 8);
        settings.storage = BufferStorage::Memory;
        let store = BodyStore::new(settings).unwrap();
        let up = ExchangeBoundary::UpstreamResponse;
        let client = ExchangeBoundary::ClientResponse;
        push(
            &store,
            [
                started(1),
                boundary_chunk(1, 2, up, b"abcdefgh"),
                boundary_chunk(1, 3, client, b"abcdefgh"),
                completed(1, 4),
            ],
        );
        let mut lease = store.open_complete(ExchangeId(1), client).unwrap();
        push(
            &store,
            [
                started(2),
                boundary_chunk(2, 2, up, b"12345678"),
                completed(2, 3),
            ],
        );
        assert_eq!(store.counters().retained_bytes, 8);
        let mut bytes = Vec::new();
        lease.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"abcdefgh");
        drop(lease);
        store.purge_terminal().unwrap();
        assert_eq!(store.counters().retained_bytes, 0);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn saturated_storage_queue_waits_and_retains_the_exact_complete_body() {
        let root = root("flow-control");
        let mut settings = config(root.clone(), 1024);
        settings.queue_capacity = NonZeroUsize::new(1).unwrap();
        let store = BodyStore::new(settings).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let inner = store.inner.clone();
        let blocker = std::thread::spawn(move || {
            let _guard = inner.state.lock().unwrap();
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The first event is taken by the worker, which waits for the state
        // lock. The second occupies the only queue slot.
        store.enqueue(started(1));
        store.enqueue(head(1, 2));
        let mut delivery = store.on_event(chunk(1, 3, b"exact bytes"));
        let early = poll_fn(|cx| Poll::Ready(delivery.as_mut().poll(cx))).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let late = if early.is_pending() {
            poll_fn(|cx| Poll::Ready(delivery.as_mut().poll(cx))).await
        } else {
            Poll::Pending
        };
        release_tx.send(()).unwrap();
        blocker.join().unwrap();
        let waited = early.is_pending() && late.is_pending();
        match early {
            Poll::Ready(result) => result.unwrap(),
            Poll::Pending => match late {
                Poll::Ready(result) => result.unwrap(),
                Poll::Pending => delivery.as_mut().await.unwrap(),
            },
        }
        store
            .on_event(event(
                1,
                4,
                ObserverEventKind::BodyCompleted {
                    boundary: ExchangeBoundary::UpstreamResponse,
                },
            ))
            .await
            .unwrap();
        store.on_event(completed(1, 5)).await.unwrap();
        store.flush().unwrap();
        assert!(
            waited,
            "body retention discarded data instead of slowing the producer"
        );
        let body = &store.metadata(ExchangeId(1))[0];
        assert_eq!(body.availability, BodyAvailability::Complete);
        assert_eq!(body.retained_bytes, 11);
        assert_eq!(store.counters().dropped_events, 0);
        assert_eq!(
            store
                .read_range(ExchangeId(1), ExchangeBoundary::UpstreamResponse, 0, 11)
                .unwrap()
                .bytes,
            b"exact bytes"
        );
        drop(delivery);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    fn request_head(id: u128, sequence: u64) -> ObserverEvent {
        let ObserverEventKind::Completed(exchange) = completed(id, sequence).kind else {
            unreachable!()
        };
        let mut head = exchange.request_head;
        head.method = "POST".into();
        head.headers = HeaderBlock::from_fields(vec![
            HeaderField::try_new("content-type", "application/json").unwrap(),
        ]);
        event(
            id,
            sequence,
            ObserverEventKind::RequestHeadObserved {
                boundary: ExchangeBoundary::ClientRequest,
                head,
            },
        )
    }

    fn request_chunk(id: u128, sequence: u64, bytes: &'static [u8]) -> ObserverEvent {
        let mut event = chunk(id, sequence, bytes);
        let ObserverEventKind::BodyChunk(chunk) = &mut event.kind else {
            unreachable!()
        };
        chunk.boundary = ExchangeBoundary::ClientRequest;
        event
    }

    fn body_done(id: u128, sequence: u64, boundary: ExchangeBoundary) -> ObserverEvent {
        event(id, sequence, ObserverEventKind::BodyCompleted { boundary })
    }

    fn upstream_failed(id: u128, sequence: u64) -> ObserverEvent {
        event(
            id,
            sequence,
            ObserverEventKind::Failed(ExchangeFailure {
                metadata: metadata(id),
                stage: ExchangeStage::Upstream,
                kind: ExchangeFailureKind::Upstream,
                request_committed: true,
                response_committed: false,
                message: "client error (Connect)".into(),
            }),
        )
    }

    #[test]
    fn complete_client_request_survives_upstream_failure_in_memory_and_on_disk() {
        const BODY: &[u8] = &[b'x'; 629];
        for storage in [BufferStorage::Memory, BufferStorage::Disk] {
            let root = root("failed-post");
            let mut settings = config(root.clone(), 4096);
            settings.storage = storage;
            settings.retain_requests = true;
            let store = BodyStore::new(settings).unwrap();
            let evidence = [
                request_chunk(1, 3, BODY),
                body_done(1, 4, ExchangeBoundary::ClientRequest),
            ];
            push(
                &store,
                [started(1), request_head(1, 2)].into_iter().chain(evidence),
            );
            let body = &store.metadata(ExchangeId(1))[0];
            assert_eq!(body.availability, BodyAvailability::Capturing);
            assert_eq!(body.wire_body_bytes, Some(629));
            let preview = store
                .open_context(ExchangeId(1), ExchangeBoundary::ClientRequest, false)
                .unwrap();
            assert_eq!(preview.metadata().wire_body_bytes, body.wire_body_bytes);
            drop(preview);

            push(&store, [upstream_failed(1, 5)]);
            let body = &store.metadata(ExchangeId(1))[0];
            assert_eq!(body.availability, BodyAvailability::Complete, "{body:?}");
            assert_eq!(body.observed_bytes, 629);
            assert_eq!(body.retained_bytes, 629);
            assert_eq!(body.wire_body_bytes, Some(629));
            assert_eq!(body.reason, None);
            assert_eq!(
                body.sha256.as_deref(),
                Some(hex::encode(Sha256::digest(BODY)).as_str())
            );
            let mut retained = Vec::new();
            store
                .open_complete(ExchangeId(1), ExchangeBoundary::ClientRequest)
                .unwrap()
                .read_to_end(&mut retained)
                .unwrap();
            assert_eq!(retained, BODY);
            assert!(store.lock_state().completed_bodies.is_empty());
            drop(store);
            if root.exists() {
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn completed_truncated_body_needs_contiguous_evidence_to_report_wire_size_early() {
        let boundary = ExchangeBoundary::UpstreamResponse;
        for (completion_sequence, expected_size) in [(4, Some(8)), (5, None)] {
            let root = tempfile::tempdir().unwrap();
            let store = BodyStore::new(config(root.path().into(), 4)).unwrap();
            push(
                &store,
                [
                    started(1),
                    head(1, 2),
                    chunk(1, 3, b"original"),
                    body_done(1, completion_sequence, boundary),
                ],
            );
            let metadata = &store.metadata(ExchangeId(1))[0];
            assert_eq!(metadata.availability, BodyAvailability::Truncated);
            assert_eq!(metadata.wire_body_bytes, expected_size);
            let preview = store.open_context(ExchangeId(1), boundary, false).unwrap();
            assert_eq!(preview.metadata().wire_body_bytes, expected_size);
        }
    }

    #[tokio::test]
    async fn initial_delivery_gap_preserves_partial_bytes_without_claiming_completeness() {
        for storage in [BufferStorage::Memory, BufferStorage::Disk] {
            for boundary in [
                ExchangeBoundary::ClientRequest,
                ExchangeBoundary::UpstreamRequest,
                ExchangeBoundary::UpstreamResponse,
                ExchangeBoundary::ClientResponse,
            ] {
                for failed in [true, false] {
                    let root = root("initial-body-gap");
                    let mut settings = config(root.clone(), 4096);
                    settings.storage = storage;
                    settings.retain_requests = true;
                    let store = BodyStore::new(settings).unwrap();
                    let mut suffix = chunk(1, 4, b"tail");
                    let ObserverEventKind::BodyChunk(body) = &mut suffix.kind else {
                        unreachable!()
                    };
                    body.boundary = boundary;
                    push(
                        &store,
                        [
                            suffix,
                            body_done(1, 5, boundary),
                            if failed {
                                upstream_failed(1, 6)
                            } else {
                                completed(1, 6)
                            },
                        ],
                    );
                    let metadata = &store.metadata(ExchangeId(1))[0];
                    assert_eq!(
                        metadata.availability,
                        BodyAvailability::Lost,
                        "{metadata:?}"
                    );
                    assert_eq!(
                        metadata.reason.as_deref(),
                        Some("observer delivery sequence gap")
                    );
                    assert_eq!(metadata.observed_bytes, 4);
                    assert_eq!(metadata.retained_bytes, 4);
                    assert_eq!(metadata.wire_body_bytes, None);
                    assert_eq!(
                        metadata.sha256.as_deref(),
                        Some(hex::encode(Sha256::digest(b"tail")).as_str())
                    );
                    assert!(store.open_complete(ExchangeId(1), boundary).is_err());
                    assert_eq!(
                        store
                            .open_context(ExchangeId(1), boundary, false)
                            .unwrap()
                            .contiguous_bytes(),
                        0
                    );
                    let retained = store.read_range(ExchangeId(1), boundary, 0, 4).unwrap();
                    assert_eq!(retained.bytes, b"tail");
                    assert_eq!(retained.availability, BodyAvailability::Lost);
                    let inspection = crate::inspector::inspect_body(
                        Some(&store),
                        crate::BodyInspectionRequest {
                            session_id: format!("{:032x}", 1),
                            boundary: BoundaryKey::from_boundary(boundary).name().into(),
                            representation: crate::BodyRepresentation::Bytes,
                            decode_content: false,
                            offset: 0,
                            max_bytes: Some(4),
                        },
                    )
                    .await
                    .unwrap();
                    assert_eq!(inspection.bytes_base64.as_deref(), Some("dGFpbA=="));
                    assert_eq!(inspection.display_bytes, 4);
                    assert_eq!(inspection.metadata.availability, BodyAvailability::Lost);
                    assert_eq!(inspection.metadata.reason, metadata.reason);
                    drop(store);
                    if root.exists() {
                        fs::remove_dir_all(root).unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn initial_gap_is_inherited_by_later_head_and_empty_frame_records() {
        for first in ["head", "empty-frame", "completion"] {
            let root = root("initial-empty-body-gap");
            let mut settings = config(root.clone(), 1024);
            settings.retain_requests = true;
            let store = BodyStore::new(settings).unwrap();
            match first {
                "head" => push(&store, [request_head(1, 4)]),
                "empty-frame" => push(&store, [request_chunk(1, 4, b"")]),
                "completion" => push(&store, [body_done(1, 4, ExchangeBoundary::ClientRequest)]),
                _ => unreachable!(),
            }
            push(
                &store,
                [
                    request_head(1, 5),
                    body_done(1, 6, ExchangeBoundary::ClientRequest),
                    upstream_failed(1, 7),
                ],
            );
            let metadata = &store.metadata(ExchangeId(1))[0];
            assert_eq!(
                metadata.availability,
                BodyAvailability::Lost,
                "{first}: {metadata:?}"
            );
            assert_eq!(
                metadata.reason.as_deref(),
                Some("observer delivery sequence gap")
            );
            assert_eq!(metadata.observed_bytes, 0);
            assert_eq!(metadata.retained_bytes, 0);
            assert_eq!(metadata.wire_body_bytes, None);
            assert_eq!(metadata.media_type.as_deref(), Some("application/json"));
            assert!(
                store
                    .open_complete(ExchangeId(1), ExchangeBoundary::ClientRequest)
                    .is_err()
            );
            drop(store);
            if root.exists() {
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn body_completion_does_not_complete_other_boundaries_in_the_failed_exchange() {
        let root = root("boundary-completion");
        let mut settings = config(root.clone(), 1024);
        settings.retain_requests = true;
        let store = BodyStore::new(settings).unwrap();
        let mut failure = upstream_failed(1, 7);
        let ObserverEventKind::Failed(outcome) = &mut failure.kind else {
            unreachable!()
        };
        outcome.stage = ExchangeStage::ResponseBody;
        push(
            &store,
            [
                started(1),
                request_head(1, 2),
                request_chunk(1, 3, b"post"),
                body_done(1, 4, ExchangeBoundary::ClientRequest),
                head(1, 5),
                chunk(1, 6, b"partial"),
                failure,
            ],
        );
        let bodies = store.metadata(ExchangeId(1));
        let request = bodies
            .iter()
            .find(|body| body.boundary == "client-request")
            .unwrap();
        let response = bodies
            .iter()
            .find(|body| body.boundary == "upstream-response")
            .unwrap();
        assert_eq!(request.availability, BodyAvailability::Complete);
        assert_eq!(request.reason, None);
        assert_eq!(response.availability, BodyAvailability::Lost);
        assert!(response.reason.as_ref().unwrap().contains("ResponseBody"));
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn flush_releases_the_worker_reference_before_returning() {
        let root = tempfile::tempdir().unwrap();
        let store = BodyStore::new(config(root.path().to_path_buf(), 1024)).unwrap();
        for _ in 0..128 {
            store.flush().unwrap();
            assert_eq!(Arc::strong_count(&store.inner), 1);
        }
    }

    #[test]
    fn failed_exchange_preserves_actual_capture_loss_and_limits() {
        for (limit, finished, gap, expected, reason) in [
            (
                1024,
                false,
                false,
                BodyAvailability::Lost,
                "exchange failed at Upstream (Upstream) before this body completed",
            ),
            (
                1024,
                true,
                true,
                BodyAvailability::Lost,
                "observer delivery sequence gap",
            ),
            (
                2,
                true,
                false,
                BodyAvailability::Truncated,
                "body retention quota reached",
            ),
        ] {
            let root = root("failed-body-evidence");
            let mut settings = config(root.clone(), limit);
            settings.retain_requests = true;
            let store = BodyStore::new(settings).unwrap();
            push(
                &store,
                [
                    started(1),
                    request_head(1, 2),
                    request_chunk(1, if gap { 4 } else { 3 }, b"body"),
                ],
            );
            let mut sequence = if gap { 5 } else { 4 };
            if finished {
                push(
                    &store,
                    [body_done(1, sequence, ExchangeBoundary::ClientRequest)],
                );
                sequence += 1;
            }
            push(&store, [upstream_failed(1, sequence)]);
            let body = &store.metadata(ExchangeId(1))[0];
            assert_eq!(body.availability, expected, "{body:?}");
            assert_eq!(body.reason.as_deref(), Some(reason));
            assert!(
                store
                    .open_complete(ExchangeId(1), ExchangeBoundary::ClientRequest)
                    .is_err()
            );
            drop(store);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn transport_eof_does_not_complete_unconsumed_response_frames() {
        let root = root("transport-read-ahead");
        let store = BodyStore::new(config(root.clone(), 1024)).unwrap();
        let mut failure = upstream_failed(1, 5);
        let ObserverEventKind::Failed(outcome) = &mut failure.kind else {
            unreachable!()
        };
        outcome.stage = ExchangeStage::ResponseBody;
        push(
            &store,
            [
                started(1),
                head(1, 2),
                chunk(1, 3, b"prefix"),
                event(
                    1,
                    4,
                    ObserverEventKind::Performance(PerformanceEvidence {
                        points: vec![TimingPoint {
                            milestone: Milestone::UpstreamResponseDone,
                            unix_millis: 1,
                            offset_micros: 1,
                        }],
                        ..PerformanceEvidence::default()
                    }),
                ),
                failure,
            ],
        );
        let body = &store.metadata(ExchangeId(1))[0];
        assert_eq!(body.availability, BodyAvailability::Lost, "{body:?}");
        assert_eq!(body.wire_body_bytes, None);
        assert!(
            store
                .open_complete(ExchangeId(1), ExchangeBoundary::UpstreamResponse)
                .is_err()
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn body_data_after_completion_cannot_be_promoted_to_complete() {
        let root = root("late-body-data");
        let store = BodyStore::new(config(root.clone(), 1024)).unwrap();
        push(
            &store,
            [
                started(1),
                head(1, 2),
                chunk(1, 3, b"first"),
                body_done(1, 4, ExchangeBoundary::UpstreamResponse),
                chunk(1, 5, b"late"),
                upstream_failed(1, 6),
            ],
        );
        let body = &store.metadata(ExchangeId(1))[0];
        assert_eq!(body.availability, BodyAvailability::Lost, "{body:?}");
        assert_eq!(
            body.reason.as_deref(),
            Some("body bytes were observed after its completion marker")
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn memory_buffer_never_creates_files_and_leases_protect_chunks() {
        let root = root("memory-only").join("must-not-exist");
        let mut settings = config(root.clone(), 8);
        settings.storage = BufferStorage::Memory;
        let store = BodyStore::new(settings).unwrap();
        push(
            &store,
            [
                started(1),
                head(1, 1),
                chunk(1, 2, b"secret"),
                completed(1, 3),
            ],
        );
        assert!(!root.exists());
        let mut lease = store
            .open_complete(ExchangeId(1), ExchangeBoundary::UpstreamResponse)
            .unwrap();
        let mut text = String::new();
        lease.read_to_string(&mut text).unwrap();
        assert_eq!(text, "secret");
        assert_eq!(
            store
                .read_range(ExchangeId(1), ExchangeBoundary::UpstreamResponse, 2, 3)
                .unwrap()
                .bytes,
            b"cre"
        );
        push(
            &store,
            [
                started(2),
                head(2, 1),
                chunk(2, 2, b"newest"),
                completed(2, 3),
            ],
        );
        assert_eq!(
            store.metadata(ExchangeId(1))[0].availability,
            BodyAvailability::Complete
        );
        drop(lease);
        push(
            &store,
            [
                started(3),
                head(3, 1),
                chunk(3, 2, b"newest"),
                completed(3, 3),
            ],
        );
        assert_eq!(
            store.metadata(ExchangeId(1))[0].availability,
            BodyAvailability::Evicted
        );
        assert!(!root.exists());
    }

    #[test]
    fn automatic_trims_whole_entries_only_above_threshold_and_keeps_oversized_traffic() {
        let root = root("pressure");
        let store = BodyStore::new(BodyStoreConfig::product_default(root.clone())).unwrap();
        let catalog =
            transmog_session::SessionCatalog::new(transmog_session::SessionLimits::default());
        let mut history = pressure::LiveHistory::new(&catalog, &store.inner);
        store.lock_state().buffer = BufferLimit::Automatic.resolve(Some(32));
        for id in 1..=3 {
            let events = [
                started(id),
                boundary_chunk(id, 2, ExchangeBoundary::ClientRequest, &[1; 32]),
                chunk(id, 3, &[2; 48]),
                completed(id, 4),
            ];
            for event in &events {
                catalog.apply(event.clone());
            }
            push(&store, events);
        }
        history.sample_with(&store.inner, || Some(16));
        assert_eq!(store.buffer_status().retained_bytes, 240);
        let lease = store
            .open_complete(ExchangeId(1), ExchangeBoundary::UpstreamResponse)
            .unwrap();
        history.sample_with(&store.inner, || Some(17));
        assert!(catalog.get(ExchangeId(2)).is_none());
        assert_eq!(store.metadata(ExchangeId(2)), [] as [StoredBodyMetadata; 0]);
        assert_eq!(store.buffer_status().retained_bytes, 160);
        drop(lease);
        history.sample_with(&store.inner, || None);
        assert!(catalog.get(ExchangeId(1)).is_some());
        store.set_buffer_limit(BufferLimit::Memory).unwrap();
        history.sample_with(&store.inner, || panic!("disabled"));
        assert_eq!(store.buffer_status().retained_bytes, 160);
        store.set_buffer_limit(BufferLimit::Automatic).unwrap();
        history.sample_with(&store.inner, || Some(u64::MAX));
        assert_eq!(catalog.retained_ids(), [ExchangeId(3)]);
        assert_eq!(store.buffer_status().retained_bytes, 80);
        assert!(
            store
                .metadata(ExchangeId(3))
                .iter()
                .all(|body| body.availability == BodyAvailability::Complete)
        );
        assert_eq!(store.counters().dropped_events, 0);
        assert!(!root.exists());
    }

    #[test]
    fn oversized_request_survives_real_worker_cleanup_and_idle_resampling() {
        let store = BodyStore::new(BodyStoreConfig::product_default(root("oversized"))).unwrap();
        let catalog =
            transmog_session::SessionCatalog::new(transmog_session::SessionLimits::default());
        store.track_live_history(&catalog).unwrap();
        // Simulate tiny physical RAM, leaving sampling, observer delivery and
        // eviction on the real storage worker.
        store.lock_state().buffer.installed_ram = Some(32);
        store.set_buffer_limit(BufferLimit::Automatic).unwrap();
        for event in [started(1), chunk(1, 2, b"old"), completed(1, 3), started(2)] {
            catalog.apply(event.clone());
            store.enqueue(event);
        }
        let bytes = 25_000_001;
        push(
            &store,
            [
                boundary_chunk(2, 2, ExchangeBoundary::ClientRequest, &vec![5; bytes]),
                completed(2, 3),
            ],
        );
        catalog.apply(completed(2, 3));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while catalog.get(ExchangeId(1)).is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not trim live history"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        store.flush().unwrap();
        assert_eq!(store.buffer_status().retained_bytes, bytes as u64);
        assert_eq!(
            store.metadata(ExchangeId(2))[0].availability,
            BodyAvailability::Complete
        );
        assert_eq!(catalog.retained_ids(), [ExchangeId(2)]);
    }

    #[test]
    fn exporting_a_shared_view_holds_live_bodies_only_at_the_source() {
        let source = BodyStore::new(BodyStoreConfig::product_default(root("source"))).unwrap();
        let catalog =
            transmog_session::SessionCatalog::new(transmog_session::SessionLimits::default());
        let view =
            transmog_session::SessionCatalog::new(transmog_session::SessionLimits::default());
        for id in 1..=2 {
            catalog.apply(started(id));
            catalog.apply(completed(id, 2));
            push(
                &source,
                [started(id), chunk(id, 2, b"payload"), completed(id, 3)],
            );
        }
        view.reference_exchanges(&catalog, &[ExchangeId(1)], Arc::new(|_| {}))
            .unwrap();
        let reader = BodyStore::new(BodyStoreConfig::product_default(root("viewer")))
            .unwrap()
            .with_live_source(source.clone(), view);
        let export = reader.export_bodies(&[ExchangeId(1), ExchangeId(2)]);
        assert_eq!(source.purge_terminal().unwrap(), 1);
        assert_eq!(
            source.metadata(ExchangeId(1))[0].availability,
            BodyAvailability::Complete
        );
        drop(export);
        assert_eq!(source.purge_terminal().unwrap(), 1);
    }

    #[test]
    fn overlapping_exports_protect_only_selected_bodies_and_release_on_drop() {
        let store = BodyStore::new(BodyStoreConfig::product_default(root("exports"))).unwrap();
        for id in 1..=3 {
            push(
                &store,
                [started(id), chunk(id, 2, b"payload"), completed(id, 3)],
            );
        }
        let first = store.export_bodies(&[ExchangeId(1), ExchangeId(2)]);
        let second = store.export_bodies(&[ExchangeId(1)]);
        store
            .set_buffer_limit(BufferLimit::Custom { bytes: 1 })
            .unwrap();
        assert_eq!(store.buffer_status().retained_bytes, 14);
        assert_eq!(
            store.metadata(ExchangeId(3))[0].availability,
            BodyAvailability::Evicted
        );
        drop(first);
        assert_eq!(store.buffer_status().retained_bytes, 7);
        assert_eq!(
            store.metadata(ExchangeId(1))[0].availability,
            BodyAvailability::Complete
        );
        drop(second);
        assert_eq!(store.buffer_status().retained_bytes, 0);
    }

    #[tokio::test]
    async fn native_saves_stop_at_the_first_gap_even_when_later_samples_are_inspectable() {
        use transmog_capture::{CaptureLimits, CaptureRecordKind, recover};
        for storage in [BufferStorage::Memory, BufferStorage::Disk] {
            let root = tempfile::tempdir().unwrap();
            let mut settings = config(root.path().join("cache"), 4096);
            settings.storage = storage;
            let app = crate::Application::new(crate::AppConfig {
                body_store: Some(settings),
                ..Default::default()
            })
            .unwrap();
            let store = app.body_store().unwrap();
            let catalog = app.service.catalog();
            for id in 1..=3 {
                let mut first = chunk(id, 2, b"abc");
                if id == 2
                    && let ObserverEventKind::BodyChunk(part) = &mut first.kind
                {
                    part.byte_count = 5;
                    part.truncated = true;
                }
                let next = if id == 1 { 4 } else { 3 };
                for event in [
                    started(id),
                    first,
                    chunk(id, next, b"xyz"),
                    completed(id, next + 1),
                ] {
                    catalog.apply(event.clone());
                    store.enqueue(event);
                }
            }
            store.flush().unwrap();
            let boundary = ExchangeBoundary::UpstreamResponse;
            assert_eq!(
                store
                    .read_range(ExchangeId(1), boundary, 0, 6)
                    .unwrap()
                    .bytes,
                b"abcxyz"
            );
            let review = app.review_traffic_export(None).unwrap();
            let path = root.path().join("saved.tmcap");
            let result = app
                .save_workspace_capture(path.clone(), review.id)
                .await
                .unwrap();
            assert_eq!(result.incomplete_bodies, 2);
            let saved =
                recover(std::fs::File::open(path).unwrap(), CaptureLimits::default()).unwrap();
            for id in 1..=3 {
                let mut retained = Vec::new();
                let mut observed = 0;
                for record in &saved.records {
                    if record.exchange_id == id
                        && let CaptureRecordKind::BodySegment {
                            bytes, byte_count, ..
                        } = &record.kind
                    {
                        retained.extend_from_slice(bytes.as_deref().unwrap_or_default());
                        observed += byte_count;
                    }
                }
                assert_eq!(observed, if id == 2 { 8 } else { 6 });
                assert_eq!(
                    retained,
                    if id == 3 { &b"abcxyz"[..] } else { b"abc" },
                    "exchange {id}"
                );
            }
        }
    }

    #[tokio::test]
    async fn saving_traffic_protects_later_bodies_until_the_writer_finishes() {
        let root = tempfile::tempdir().unwrap();
        let app = crate::Application::new(crate::AppConfig {
            body_store: Some(BodyStoreConfig::product_default(root.path().join("cache"))),
            ..Default::default()
        })
        .unwrap();
        let store = app.body_store().unwrap();
        let catalog = app.service.catalog().clone();
        for id in 1..=3 {
            for event in [started(id), chunk(id, 2, b"payload"), completed(id, 3)] {
                catalog.apply(event.clone());
                store.enqueue(event);
            }
        }
        let writer_store = store.clone();
        let writer_catalog = catalog.clone();
        let result = app
            .save_traffic_trace_with_progress(
                root.path().join("saved.tmcap"),
                crate::TraceSaveOptions::default(),
                Arc::new(move |progress| {
                    if progress.phase == "writing" && progress.completed == 1 {
                        assert_eq!(
                            writer_catalog.evict_live_history(3, |id| Some(
                                !writer_store.lock_state().leased(id)
                            )),
                            0
                        );
                        writer_catalog.set_live_entry_limit(NonZeroUsize::new(1));
                        writer_store.flush().unwrap();
                        assert_eq!(writer_store.buffer_status().retained_bytes, 21);
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(result.entries, 3);
        assert_eq!(result.incomplete_bodies, 0);
        assert_eq!(catalog.retained_ids(), [ExchangeId(3)]);
        store.flush().unwrap();
        assert_eq!(store.buffer_status().retained_bytes, 7);
    }

    #[test]
    fn an_evicted_entry_releases_its_bytes_after_the_last_read() {
        let store = BodyStore::new(BodyStoreConfig::product_default(root("leased"))).unwrap();
        let catalog =
            transmog_session::SessionCatalog::new(transmog_session::SessionLimits::default());
        let mut history = pressure::LiveHistory::new(&catalog, &store.inner);
        for event in [started(1), chunk(1, 2, b"old"), completed(1, 3)] {
            catalog.apply(event.clone());
            store.enqueue(event);
        }
        store.flush().unwrap();
        catalog.set_live_entry_limit(NonZeroUsize::new(1));
        catalog.apply(started(2));
        let mut lease = store
            .open_complete(ExchangeId(1), ExchangeBoundary::UpstreamResponse)
            .unwrap();
        history.release_evicted(&store.inner);
        let mut original = Vec::new();
        lease.read_to_end(&mut original).unwrap();
        assert_eq!(&original, b"old");
        assert_eq!(store.metadata(ExchangeId(1)).len(), 1);
        drop(lease);
        history.release_evicted(&store.inner);
        assert_eq!(store.buffer_status().retained_bytes, 0);
    }

    #[tokio::test]
    async fn shutdown_finishes_partial_bodies_and_retires_late_event_tracking() {
        let store = BodyStore::new(BodyStoreConfig::product_default(root("shutdown"))).unwrap();
        let service = transmog_session::ApplicationSessionService::with_body_observer(
            transmog_session::ServiceConfig::default(),
            Some((Arc::new(store.clone()), store.observer_config())),
        )
        .unwrap();
        let catalog = service.catalog();
        store.track_live_history(catalog).unwrap();
        for event in [
            started(1),
            chunk(1, 2, b"partial"),
            started(2),
            chunk(2, 2, b"newest"),
        ] {
            store.enqueue(event.clone());
            catalog.apply(event);
        }
        catalog.set_live_entry_limit(NonZeroUsize::new(1));
        service.stop().await.unwrap();
        store.flush().unwrap();
        assert_eq!(catalog.retained_ids(), [ExchangeId(2)]);
        assert_eq!(
            store.metadata(ExchangeId(2))[0].availability,
            BodyAvailability::Lost
        );
        assert_eq!(store.buffer_status().retained_bytes, 6);
        let state = store.lock_state();
        assert!(state.discarded.is_empty());
        assert!(state.exchange_modes.is_empty());
        assert_eq!(state.finished, Some(HashSet::from([ExchangeId(2)])));
    }

    #[test]
    fn count_eviction_releases_bodies_even_when_the_body_observer_lags() {
        // An embedding can supply its own byte quota and still trim whole live entries.
        let mut config = BodyStoreConfig::product_default(root("lag"));
        config.use_product_preferences = false;
        config.max_bytes = 1024;
        let app = crate::Application::new(crate::AppConfig {
            body_store: Some(config),
            ..Default::default()
        })
        .unwrap();
        let store = app.body_store().unwrap();
        let catalog = app.service.catalog();
        let mut removed = catalog.track_live_evictions();
        drop(catalog.track_live_evictions());
        catalog.set_live_entry_limit(NonZeroUsize::new(1));
        for id in 1..=3 {
            catalog.apply(started(id));
            catalog.apply(completed(id, 2));
            if id == 2 {
                push(store, [started(id), chunk(id, 2, b"old"), completed(id, 3)]);
            }
        }
        store.flush().unwrap();
        assert_eq!(removed.try_recv().unwrap(), ExchangeId(1));
        assert_eq!(removed.try_recv().unwrap(), ExchangeId(2));
        push(store, [started(1), chunk(1, 2, b"late"), completed(1, 3)]);
        assert_eq!(store.buffer_status().retained_bytes, 0);
        let state = store.lock_state();
        assert!(state.records.is_empty());
        assert!(state.discarded.is_empty());
        assert!(state.finished.as_ref().unwrap().is_empty());
    }

    #[test]
    fn buffer_policy_uses_installed_ram_and_only_large_limits_write_disk() {
        let auto = BufferLimit::Automatic.resolve(Some(32_000));
        assert_eq!(auto.max_bytes, None);
        assert_eq!(auto.eviction_threshold, Some(16_000));
        assert_eq!(auto.storage, BufferStorage::Memory);
        assert_eq!(
            BufferLimit::Automatic.resolve(None).eviction_threshold,
            None
        );
        let memory = BufferLimit::Memory.resolve(Some(32_000));
        assert_eq!(memory.storage, BufferStorage::Memory);
        assert_eq!(memory.max_bytes, None);
        assert_eq!(memory.eviction_threshold, None);
        assert_eq!(
            BufferLimit::Custom { bytes: 16_000 }
                .resolve(Some(32_000))
                .storage,
            BufferStorage::Memory
        );
        assert_eq!(
            BufferLimit::Custom { bytes: 16_001 }
                .resolve(Some(32_000))
                .storage,
            BufferStorage::Disk
        );
        assert_eq!(BufferLimit::Unlimited.resolve(Some(32_000)).max_bytes, None);
        assert_eq!(
            BufferLimit::Unlimited.resolve(Some(32_000)).storage,
            BufferStorage::Disk
        );
    }

    #[test]
    fn request_limit_snapshots_and_unlimited_keeps_the_aggregate_budget() {
        let root = root("request-cap");
        let store = BodyStore::new(config(root.clone(), 64)).unwrap();
        store.set_privacy(true, true, false);
        store.set_request_body_limit(Some(16));
        push(&store, [started(1)]);
        store.set_request_body_limit(None);
        let request_chunk = |id, sequence, len| {
            event(
                id,
                sequence,
                ObserverEventKind::BodyChunk(ObservedBodyChunk {
                    boundary: ExchangeBoundary::ClientRequest,
                    byte_count: len,
                    sample: Some(Bytes::from(vec![b'x'; len])),
                    truncated: false,
                }),
            )
        };
        push(&store, [request_chunk(1, 2, 32), completed(1, 3)]);
        let first = store.metadata(ExchangeId(1));
        assert_eq!(first[0].observed_bytes, 32);
        assert_eq!(first[0].retained_bytes, 16);
        assert_eq!(first[0].availability, BodyAvailability::Truncated);
        push(
            &store,
            [started(2), request_chunk(2, 2, 48), completed(2, 3)],
        );
        let second = store.metadata(ExchangeId(2));
        assert_eq!(second[0].retained_bytes, 48);
        assert_eq!(second[0].availability, BodyAvailability::Complete);
        push(
            &store,
            [started(3), request_chunk(3, 2, 80), completed(3, 3)],
        );
        let third = store.metadata(ExchangeId(3));
        assert_eq!(third[0].observed_bytes, 80);
        assert_eq!(third[0].retained_bytes, 64);
        assert_eq!(third[0].availability, BodyAvailability::Truncated);
        assert!(store.counters().retained_bytes <= 64);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn content_coding_metadata_preserves_repeated_header_fields_in_order() {
        let root = root("coding-stack");
        let store = BodyStore::new(config(root.clone(), 32)).unwrap();
        let mut response = head(1, 2);
        if let ObserverEventKind::ResponseHeadObserved { head, .. } = &mut response.kind {
            head.headers
                .push(HeaderField::try_new("Content-Encoding", "gzip, zstd").unwrap());
        }
        push(
            &store,
            [started(1), response, chunk(1, 3, b"hello"), completed(1, 4)],
        );
        assert_eq!(
            store.metadata(ExchangeId(1))[0].content_codings,
            ["br", "gzip", "zstd"]
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn complete_response_is_range_readable_with_representation_metadata() {
        let root = root("read");
        let store = BodyStore::new(config(root.clone(), 32)).unwrap();
        push(
            &store,
            [
                started(1),
                head(1, 2),
                chunk(1, 3, b"hello"),
                completed(1, 4),
            ],
        );
        let metadata = store.metadata(ExchangeId(1));
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata[0].availability, BodyAvailability::Complete);
        assert_eq!(metadata[0].media_type.as_deref(), Some("text/plain"));
        assert_eq!(metadata[0].charset.as_deref(), Some("utf-8"));
        assert_eq!(metadata[0].content_codings, ["br"]);
        assert_eq!(
            store
                .read_range(ExchangeId(1), ExchangeBoundary::UpstreamResponse, 1, 3)
                .unwrap()
                .bytes,
            b"ell"
        );
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn empty_frames_do_not_truncate_complete_bodies_or_consume_quota() {
        let root = root("empty-frames");
        let store = BodyStore::new(config(root.clone(), 4)).unwrap();
        push(
            &store,
            [
                started(1),
                head(1, 2),
                chunk(1, 3, b""),
                chunk(1, 4, b"1234"),
                chunk(1, 5, b""),
                completed(1, 6),
            ],
        );
        let body = &store.metadata(ExchangeId(1))[0];
        assert_eq!(body.availability, BodyAvailability::Complete, "{body:?}");
        assert_eq!(body.observed_bytes, 4);
        assert_eq!(body.retained_bytes, 4);
        assert_eq!(body.reason, None);
        assert_eq!(
            store
                .read_range(ExchangeId(1), ExchangeBoundary::UpstreamResponse, 0, 4)
                .unwrap()
                .bytes,
            b"1234"
        );
        push(
            &store,
            [started(2), head(2, 2), chunk(2, 3, b""), completed(2, 4)],
        );
        let body = &store.metadata(ExchangeId(2))[0];
        assert_eq!(body.availability, BodyAvailability::Complete, "{body:?}");
        assert_eq!(body.retained_bytes, 0);
        assert_eq!(body.reason, None);
        assert_eq!(
            store.metadata(ExchangeId(1))[0].availability,
            BodyAvailability::Complete
        );
        assert_eq!(store.counters().retained_bytes, 4);
        assert_eq!(store.counters().evicted_bodies, 0);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn nonempty_html_with_an_empty_final_frame_stays_complete_under_default_limits() {
        let root = root("html-empty-final-frame");
        let store = BodyStore::new(BodyStoreConfig::product_default(root.clone())).unwrap();
        let body = Bytes::from(format!(
            "<!DOCTYPE html><html><title>Error 403</title><div>{}</div>",
            "x".repeat(1772)
        ));
        push(
            &store,
            [
                started(1),
                event(
                    1,
                    2,
                    ObserverEventKind::ResponseHeadObserved {
                        boundary: ExchangeBoundary::UpstreamResponse,
                        ended_at_headers: false,
                        head: ResponseHead {
                            status: 403,
                            source_version: HttpLegVersion::Http2,
                            headers: HeaderBlock::from_fields(vec![
                                HeaderField::try_new("content-type", "text/html; charset=utf-8")
                                    .unwrap(),
                            ]),
                        },
                    },
                ),
                event(
                    1,
                    3,
                    ObserverEventKind::BodyChunk(ObservedBodyChunk {
                        boundary: ExchangeBoundary::UpstreamResponse,
                        byte_count: body.len(),
                        sample: Some(body.clone()),
                        truncated: false,
                    }),
                ),
                chunk(1, 4, b""),
                completed(1, 5),
            ],
        );
        let retained = store.metadata(ExchangeId(1));
        assert_eq!(
            retained[0].availability,
            BodyAvailability::Complete,
            "{:?}",
            retained[0]
        );
        assert_eq!(retained[0].observed_bytes, body.len() as u64);
        assert_eq!(retained[0].retained_bytes, body.len() as u64);
        assert_eq!(retained[0].reason, None);
        assert_eq!(
            store
                .read_range(
                    ExchangeId(1),
                    ExchangeBoundary::UpstreamResponse,
                    0,
                    body.len()
                )
                .unwrap()
                .bytes,
            body
        );
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_releases_records_even_when_the_cache_worker_has_stopped() {
        let root = root("failed-cleanup");
        let store = BodyStore::new(config(root.clone(), 1024)).unwrap();
        push(
            &store,
            [
                started(1),
                head(1, 2),
                chunk(1, 3, b"placeholder"),
                completed(1, 4),
            ],
        );
        assert_ne!(
            store.metadata(ExchangeId(1)),
            [] as [crate::StoredBodyMetadata; 0]
        );
        store
            .inner
            .sender
            .as_ref()
            .unwrap()
            .send(WorkerCommand::Shutdown)
            .unwrap();
        assert!(store.flush().is_err());
        assert!(store.forget_entries(&[ExchangeId(1)]).is_err());
        assert_eq!(
            store.metadata(ExchangeId(1)),
            [] as [crate::StoredBodyMetadata; 0]
        );
        assert_eq!(store.counters().retained_bytes, 0);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delivery_gaps_preserve_the_specific_retention_reason() {
        let root = root("reasons");
        let store = BodyStore::new(config(root.clone(), 4)).unwrap();
        push(
            &store,
            [
                started(1),
                head(1, 2),
                chunk(1, 4, b"1234"),
                completed(1, 5),
            ],
        );
        let body = &store.metadata(ExchangeId(1))[0];
        assert_eq!(body.availability, BodyAvailability::Lost);
        assert_eq!(
            body.reason.as_deref(),
            Some("observer delivery sequence gap")
        );
        push(
            &store,
            [
                started(2),
                head(2, 2),
                chunk(2, 3, b"123456"),
                completed(2, 5),
            ],
        );
        let body = &store.metadata(ExchangeId(2))[0];
        assert_eq!(body.availability, BodyAvailability::Truncated);
        assert_eq!(body.reason.as_deref(), Some("body retention quota reached"));
        store.set_mode(RetentionMode::Off);
        push(
            &store,
            [
                started(3),
                head(3, 2),
                chunk(3, 4, b"1234"),
                completed(3, 5),
            ],
        );
        let body = &store.metadata(ExchangeId(3))[0];
        assert_eq!(body.availability, BodyAvailability::Disabled);
        assert_eq!(body.reason.as_deref(), Some("body retention was disabled"));
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn incomplete_compressed_body_explains_why_and_keeps_raw_hex_available() {
        let root = root("incomplete-preview");
        let store = BodyStore::new(config(root.clone(), 4)).unwrap();
        push(
            &store,
            [
                started(1),
                head(1, 2),
                chunk(1, 3, b"123456"),
                completed(1, 4),
            ],
        );
        let mut request = crate::BodyInspectionRequest {
            session_id: format!("{:032x}", 1),
            boundary: "upstream-response".to_owned(),
            representation: crate::BodyRepresentation::Auto,
            decode_content: true,
            offset: 0,
            max_bytes: Some(16),
        };
        let error = crate::inspector::inspect_body(Some(&store), request.clone())
            .await
            .unwrap_err();
        assert!(error.message.contains("4 of 6 observed bytes retained"));
        assert!(error.message.contains("body retention quota reached"));
        request.representation = crate::BodyRepresentation::Bytes;
        request.decode_content = false;
        let hex = crate::inspector::inspect_body(Some(&store), request.clone())
            .await
            .unwrap();
        assert_eq!(hex.display_bytes, 4);
        assert_eq!(hex.representation, "bytes");
        assert!(!hex.decoded);
        assert_eq!(hex.bytes_base64.as_deref(), Some("MTIzNA=="));
        assert_eq!(hex.byte_offset, 0);
        request.representation = crate::BodyRepresentation::Metadata;
        let metadata = crate::inspector::inspect_body(Some(&store), request)
            .await
            .unwrap()
            .metadata;
        assert_eq!(metadata.availability, BodyAvailability::Truncated);
        assert_eq!(metadata.retained_bytes, 4);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn xssi_json_inspection_preserves_compressed_source_edits_and_saved_files() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let directory = tempfile::tempdir().unwrap();
        let store = BodyStore::new(config(directory.path().join("bodies"), 1024)).unwrap();
        for (id, prefix) in [(1, ")]}'\n"), (2, ")]}',\n")] {
            let original = format!("{prefix}{{\"ok\":true}}");
            let encoded = crate::inspector::encode_content(
                &["gzip".to_owned()],
                original.as_bytes().to_vec(),
            )
            .await
            .unwrap();
            push(
                &store,
                [
                    started(id),
                    event(
                        id,
                        2,
                        ObserverEventKind::ResponseHeadObserved {
                            boundary: ExchangeBoundary::UpstreamResponse,
                            ended_at_headers: false,
                            head: ResponseHead {
                                status: 200,
                                source_version: HttpLegVersion::Http1,
                                headers: HeaderBlock::from_fields(vec![
                                    HeaderField::try_new(
                                        "content-type",
                                        "application/json; charset=utf-8",
                                    )
                                    .unwrap(),
                                    HeaderField::try_new("content-encoding", "gzip").unwrap(),
                                ]),
                            },
                        },
                    ),
                    boundary_chunk(id, 3, ExchangeBoundary::UpstreamResponse, &encoded),
                    completed(id, 4),
                ],
            );
            let mut request = crate::BodyInspectionRequest {
                session_id: format!("{id:032x}"),
                boundary: "upstream-response".into(),
                representation: crate::BodyRepresentation::Auto,
                decode_content: true,
                offset: 0,
                max_bytes: Some(1024),
            };
            let formatted = crate::inspector::inspect_body(Some(&store), request.clone())
                .await
                .unwrap();
            assert_eq!(formatted.representation, "formatted-json");
            assert_eq!(formatted.display, "{\n  \"ok\": true\n}");
            assert_eq!(formatted.original_text.as_deref(), Some(original.as_str()));
            assert!(formatted.warning.unwrap().contains("XSSI prefix omitted"));
            assert!(formatted.decoded);
            assert!(!formatted.truncated);
            assert_eq!(formatted.display_bytes, original.len());

            request.max_bytes = Some(original.len() - 1);
            let limited = crate::inspector::inspect_body(Some(&store), request.clone())
                .await
                .unwrap();
            assert_eq!(limited.representation, "original-text");
            assert!(limited.display.starts_with(prefix));
            assert!(limited.truncated);
            assert_eq!(limited.original_text, None);
            assert_eq!(limited.warning, None);

            request.max_bytes = Some(1024);
            request.representation = crate::BodyRepresentation::Editable;
            let editable = crate::inspector::inspect_body(Some(&store), request.clone())
                .await
                .unwrap();
            assert_eq!(editable.display, original);
            assert_eq!(editable.warning, None);
            assert_eq!(
                STANDARD.decode(editable.bytes_base64.unwrap()).unwrap(),
                original.as_bytes()
            );
            request.representation = crate::BodyRepresentation::Bytes;
            request.decode_content = false;
            let raw = crate::inspector::inspect_body(Some(&store), request.clone())
                .await
                .unwrap();
            assert_eq!(STANDARD.decode(raw.bytes_base64.unwrap()).unwrap(), encoded);

            let saved = directory.path().join(format!("response-{id}.json"));
            crate::response_file::prepare_with_path(
                Some(&store),
                &request.session_id,
                &request.boundary,
                "/result.json",
            )
            .unwrap()
            .save_to(saved.clone())
            .await
            .unwrap();
            assert_eq!(fs::read(saved).unwrap(), original.as_bytes());
        }
    }

    #[tokio::test]
    async fn byte_preview_returns_exact_bounded_bytes_and_offsets() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let root = root("byte-preview");
        let store = BodyStore::new(config(root.clone(), 32)).unwrap();
        push(
            &store,
            [
                started(1),
                head(1, 2),
                chunk(1, 3, b"\0A\xffBCD"),
                completed(1, 4),
            ],
        );
        let mut request = crate::BodyInspectionRequest {
            session_id: format!("{:032x}", 1),
            boundary: "upstream-response".to_owned(),
            representation: crate::BodyRepresentation::Auto,
            decode_content: false,
            offset: 0,
            max_bytes: Some(4),
        };
        let automatic = crate::inspector::inspect_body(Some(&store), request.clone())
            .await
            .unwrap();
        assert_eq!(automatic.representation, "bytes");
        assert_eq!(
            STANDARD.decode(automatic.bytes_base64.unwrap()).unwrap(),
            b"\0A\xffB"
        );
        assert_eq!(automatic.byte_offset, 0);
        assert_eq!(automatic.display_bytes, 4);
        assert_eq!(automatic.next_offset, Some(4));
        assert!(automatic.truncated);
        request.representation = crate::BodyRepresentation::Bytes;
        request.offset = 2;
        request.max_bytes = Some(3);
        let range = crate::inspector::inspect_body(Some(&store), request.clone())
            .await
            .unwrap();
        assert_eq!(
            STANDARD.decode(range.bytes_base64.unwrap()).unwrap(),
            b"\xffBC"
        );
        assert_eq!(range.byte_offset, 2);
        assert_eq!(range.display_bytes, 3);
        assert_eq!(range.next_offset, Some(5));
        request.representation = crate::BodyRepresentation::Metadata;
        let metadata = crate::inspector::inspect_body(Some(&store), request)
            .await
            .unwrap();
        assert!(metadata.bytes_base64.is_none());
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn protected_client_response_head_survives_without_exposing_it_in_metadata() {
        let root = root("protected-head");
        let store = BodyStore::new(config(root.clone(), 32)).unwrap();
        let response_head = ResponseHead {
            status: 204,
            source_version: HttpLegVersion::Http1,
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("set-cookie", "session=secret").unwrap(),
                HeaderField::try_new("content-type", "text/plain").unwrap(),
            ]),
        };
        push(
            &store,
            [
                started(9),
                event(
                    9,
                    2,
                    ObserverEventKind::ResponseHeadObserved {
                        boundary: ExchangeBoundary::ClientResponse,
                        ended_at_headers: false,
                        head: response_head.clone(),
                    },
                ),
                completed(9, 3),
            ],
        );
        let metadata = store.metadata(ExchangeId(9));
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata[0].boundary, "client-response");
        assert_eq!(metadata[0].availability, BodyAvailability::Complete);
        assert_eq!(metadata[0].retained_bytes, 0);
        let retained = store
            .response_head(ExchangeId(9), ExchangeBoundary::ClientResponse)
            .unwrap();
        assert_eq!(retained.status, 204);
        assert_eq!(
            retained.headers.values("set-cookie").next(),
            Some(&b"session=secret"[..])
        );
        assert!(!serde_json::to_string(&metadata).unwrap().contains("secret"));
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn circular_mode_evicts_oldest_terminal_blob_but_keeps_metadata() {
        let root = root("evict");
        let store = BodyStore::new(config(root.clone(), 5)).unwrap();
        push(&store, [started(1), chunk(1, 2, b"12345"), completed(1, 3)]);
        push(&store, [started(2), chunk(2, 2, b"abcde"), completed(2, 3)]);
        assert_eq!(
            store.metadata(ExchangeId(1))[0].availability,
            BodyAvailability::Evicted
        );
        assert_eq!(
            store.metadata(ExchangeId(2))[0].availability,
            BodyAvailability::Complete
        );
        assert_eq!(store.counters().retained_bytes, 5);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn disabled_mode_keeps_metadata_and_explicit_purge_is_separate() {
        let root = root("off");
        let mut settings = config(root.clone(), 32);
        settings.mode = RetentionMode::Off;
        let store = BodyStore::new(settings).unwrap();
        push(
            &store,
            [started(1), chunk(1, 2, b"secret"), completed(1, 3)],
        );
        let metadata = store.metadata(ExchangeId(1));
        assert_eq!(metadata[0].availability, BodyAvailability::Disabled);
        assert_eq!(metadata[0].retained_bytes, 0);
        assert_eq!(store.purge_terminal().unwrap(), 1);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn per_body_and_read_limits_fail_closed() {
        let root = root("limits");
        let store = BodyStore::new(config(root.clone(), 4)).unwrap();
        push(
            &store,
            [started(1), chunk(1, 2, b"oversized"), completed(1, 3)],
        );
        let metadata = store.metadata(ExchangeId(1));
        assert_eq!(metadata[0].availability, BodyAvailability::Truncated);
        assert_eq!(metadata[0].retained_bytes, 4);
        assert_eq!(
            store
                .read_range(ExchangeId(1), ExchangeBoundary::UpstreamResponse, 0, 1025)
                .unwrap_err(),
            BodyStoreError::ReadLimitExceeded
        );
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn retention_changes_apply_only_to_new_exchanges() {
        let root = root("policy-snapshot");
        let store = BodyStore::new(config(root.clone(), 32)).unwrap();
        store.enqueue(started(1));
        store.flush().unwrap();
        store.set_mode(RetentionMode::Off);
        push(&store, [chunk(1, 2, b"kept"), completed(1, 3)]);
        push(
            &store,
            [started(2), chunk(2, 2, b"omitted"), completed(2, 3)],
        );
        assert_eq!(
            store.metadata(ExchangeId(1))[0].availability,
            BodyAvailability::Complete
        );
        assert_eq!(
            store.metadata(ExchangeId(2))[0].availability,
            BodyAvailability::Disabled
        );
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn request_privacy_toggle_never_revives_a_partially_omitted_body() {
        let root = root("request-privacy");
        let store = BodyStore::new(config(root.clone(), 1024)).unwrap();
        push(&store, [started(1)]);
        store.set_privacy(true, true, false);
        let mut omitted = chunk(1, 2, b"omitted");
        if let ObserverEventKind::BodyChunk(ref mut chunk) = omitted.kind {
            chunk.boundary = ExchangeBoundary::ClientRequest;
        }
        push(&store, [omitted, completed(1, 3)]);
        assert_eq!(
            store.metadata(ExchangeId(1))[0].availability,
            BodyAvailability::Disabled
        );
        let mut kept = chunk(2, 2, b"kept");
        if let ObserverEventKind::BodyChunk(ref mut chunk) = kept.kind {
            chunk.boundary = ExchangeBoundary::ClientRequest;
        }
        push(&store, [started(2), kept, completed(2, 3)]);
        assert_eq!(
            store.metadata(ExchangeId(2))[0].availability,
            BodyAvailability::Complete
        );
        drop(store);
        let _ = fs::remove_dir_all(root);
    }
}
