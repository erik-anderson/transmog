//! Bounded diagnostic projections for a locally loaded Chromium `NetLog`.

use crate::AppError;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;
#[path = "netlog_request_context.rs"]
mod request_context;
use crate::traces::json::netlog_store::{Event, Lease, Reader, Request, Requests};
pub(crate) use request_context::has_context_event;
pub use request_context::{NetlogFinding, NetlogRequestContext};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

const MAX_EVENT_PAGE: usize = 50;
const MAX_PAGE_BYTES: usize = 256 * 1024;
const LINKS_PER_PAGE: usize = 32;
const MAX_RECENT_CANCELLATIONS: usize = 128;
pub(crate) const MAX_REQUEST_EVIDENCE_BYTES: usize = 512 * 1024;
pub(crate) const FOLLOWED_BROWSER_REDIRECT: &str = "Browser followed the redirect";

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum WireSourceId {
    Number(u64),
    Decimal(String),
}

impl WireSourceId {
    fn from_id(id: u64) -> Self {
        // The WebView can round JSON integers beyond its safe range.
        if id < (1 << 53) {
            Self::Number(id)
        } else {
            Self::Decimal(id.to_string())
        }
    }

    fn into_id<E: de::Error>(self) -> Result<u64, E> {
        match self {
            Self::Number(id) => Ok(id),
            Self::Decimal(id) => id.parse().map_err(E::custom),
        }
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde passes a field reference"
)]
fn serialize_source_id<S: Serializer>(id: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    WireSourceId::from_id(*id).serialize(serializer)
}

fn deserialize_source_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    WireSourceId::deserialize(deserializer)?.into_id()
}

#[expect(clippy::ref_option, reason = "Serde passes a field reference")]
fn serialize_optional_source_id<S: Serializer>(
    id: &Option<u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    id.map(WireSourceId::from_id).serialize(serializer)
}

fn deserialize_optional_source_id<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    Option::<WireSourceId>::deserialize(deserializer)?
        .map(WireSourceId::into_id)
        .transpose()
}

/// A capture-wide `NetLog` summary that can travel with native traces.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogSummary {
    /// Original event count, including events that could not be indexed.
    pub event_count: usize,
    /// Original events with recorded failures across all categories.
    pub failed_event_count: usize,
    /// Number present in the original import's local event index.
    pub indexed_event_count: usize,
    /// Number of imported request hops.
    pub request_count: usize,
    /// Observed resolver request starts, or DNS transaction starts when those are unavailable.
    pub dns_lookups: usize,
    /// DNS events with recorded errors.
    pub dns_failures: usize,
    /// Distinct socket sources.
    pub socket_count: usize,
    /// Observed SSL handshake starts and QUIC TLS handshake completions.
    pub tls_handshakes: usize,
    /// TLS events with recorded errors.
    pub tls_failures: usize,
    /// Recorded browser and platform fields.
    pub browser: Vec<NetlogField>,
    /// Recorded extension information, when present.
    pub extensions: Vec<NetlogField>,
    /// Bounded rows of observed resolver activity.
    pub dns: Vec<NetlogSummarySource>,
    /// Bounded rows of observed sockets and TLS activity.
    pub connections: Vec<NetlogSummarySource>,
    /// Request observations keyed by portable original request ID within this source.
    pub requests: BTreeMap<String, NetlogRequestEvidence>,
    /// Some per-hop observations exceeded the retained summary budget.
    pub request_evidence_limited: bool,
}

/// A named field projected from the original capture.
#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetlogField {
    /// Display name.
    pub label: String,
    /// Bounded value.
    pub value: String,
}

/// A group of diagnostic observations recorded for one `NetLog` source.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogSummarySource {
    /// Source ID scoped to the import.
    #[serde(serialize_with = "serialize_source_id")]
    pub source_id: u64,
    /// Decoded source type.
    pub source_type: String,
    /// Zero-based event index in the original import.
    pub event_index: usize,
    /// Records backing the displayed observations.
    pub supporting_records: Vec<usize>,
    /// Selected details from the related events.
    pub fields: Vec<NetlogField>,
    /// Portable original IDs for linked request hops in this capture.
    pub original_request_ids: Vec<String>,
}

/// A page of Chromium events from one loaded `NetLog`.
#[derive(Clone, Debug, Serialize)]
pub struct NetlogEventPage {
    /// Number of rows returned in this page.
    pub total: usize,
    /// Fetch the next page after this original record.
    #[serde(rename = "nextCursor")]
    pub next_cursor: Option<usize>,
    /// Fetch the previous page before this original record.
    #[serde(rename = "previousCursor")]
    pub previous_cursor: Option<usize>,
    /// Event rows in original capture order.
    pub events: Vec<NetlogEvent>,
}

/// Filters for the local `NetLog` event index.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogEventQuery {
    /// Case-insensitive substring in projected event, source or request fields.
    pub search: Option<String>,
    /// Also search the original JSON bytes, including private parameters.
    #[serde(default)]
    pub include_original: bool,
    /// Number of request links already displayed for each selected event.
    #[serde(default)]
    pub request_offset: usize,
    /// Category to match. Omit to include all categories.
    pub category: Option<String>,
    /// Include only events with a recorded failure.
    #[serde(default)]
    pub failures_only: bool,
    /// Continue after this record (exclusive).
    pub after: Option<usize>,
    /// Continue before this record (exclusive) in reverse.
    pub before: Option<usize>,
    /// Match one exact source within the selected capture.
    #[serde(default, deserialize_with = "deserialize_optional_source_id")]
    pub source_id: Option<u64>,
    /// Match one request hop and its recorded dependencies.
    pub original_request_id: Option<String>,
    /// Restrict navigation to the supplied original record IDs.
    #[serde(default)]
    pub records: Vec<usize>,
    /// Client token for canceling a search when its view is closed.
    pub search_id: Option<String>,
    /// Maximum rows to return, up to 50.
    pub limit: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SharedAttribution {
    Source,
    Unattributed,
}

/// An original event's bounded display projection.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogEvent {
    /// Zero-based index in the original event sequence.
    pub index: usize,
    /// Event name or unresolved identifier from the capture.
    pub event_type: String,
    /// Source type or unresolved identifier from the capture.
    pub source_type: String,
    /// Source ID scoped to the import.
    #[serde(serialize_with = "serialize_optional_source_id")]
    pub source_id: Option<u64>,
    /// Original source identifier when the input needed normalization.
    pub source_original_id: Option<String>,
    /// Original source scope when recorded by the input format.
    pub source_scope: Option<String>,
    /// Zero-based position in the original Chromium traceEvents array, when recorded.
    pub original_record_index: Option<usize>,
    /// Monotonic capture clock in milliseconds, if available.
    pub timestamp_ms: Option<f64>,
    /// Recorded event phase.
    pub phase: String,
    /// Event category used for filtering.
    pub category: String,
    /// The event contains a recorded failure.
    pub failed: bool,
    // Stream rows and reciprocal pool attachments cannot identify the owning request.
    #[serde(skip)]
    pub(crate) shared_attribution: SharedAttribution,
    /// Selected diagnostic fields, without generic raw parameters.
    pub fields: Vec<NetlogField>,
    /// Explicit dependency sources from the capture.
    pub dependencies: Vec<NetlogDependency>,
    /// Available request hops linked within the same import.
    pub requests: Vec<NetlogRequestRef>,
    /// Further request links exceeded the bounded view.
    pub requests_limited: bool,
    /// A bounded raw JSON view is available for this event.
    pub raw_available: bool,
}

/// A request hop that can be opened in the current workspace.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogRequestRef {
    /// Workspace exchange identifier.
    pub id: String,
    /// Portable identifier of the original request hop within this capture.
    pub original_id: String,
}

/// A source named in an event's explicit dependency.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogDependency {
    /// ID scoped to the same import.
    #[serde(
        serialize_with = "serialize_source_id",
        deserialize_with = "deserialize_source_id"
    )]
    pub source_id: u64,
    /// Decoded source type, when recorded.
    pub source_type: String,
}

/// Browser observations associated with one imported request hop.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogRequestEvidence {
    /// One-based hop number in the request source.
    pub hop: usize,
    /// Recorded cookie inclusion and exclusion decisions.
    pub cookies: Vec<NetlogCookieDecision>,
    /// Recorded browser or network redirect evidence.
    pub redirects: Vec<NetlogRedirect>,
    /// Informational 103 response observations.
    pub early_hints: Vec<NetlogEarlyHint>,
    /// Final response, recorded network failure or cancellation for this hop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<NetlogRequestOutcome>,
}

impl NetlogRequestEvidence {
    pub(crate) fn has_diagnostics(&self) -> bool {
        self.cookies.iter().any(|cookie| !cookie.included)
            || !self.redirects.is_empty()
            || !self.early_hints.is_empty()
            || self
                .outcome
                .as_ref()
                .is_some_and(|outcome| outcome.network_error.is_some() || outcome.cancelled)
    }

    pub(crate) fn priority(&self) -> Option<RequestEvidencePriority> {
        RequestEvidencePriority::for_observations(
            self.has_diagnostics(),
            !self.cookies.is_empty(),
            self.outcome.is_some(),
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RequestEvidencePriority {
    HttpOutcome,
    CookieInclusion,
    Diagnostic,
}

impl RequestEvidencePriority {
    fn for_observations(diagnostic: bool, cookies: bool, outcome: bool) -> Option<Self> {
        if diagnostic {
            Some(Self::Diagnostic)
        } else if cookies {
            Some(Self::CookieInclusion)
        } else {
            outcome.then_some(Self::HttpOutcome)
        }
    }
}

#[derive(Default)]
struct EvictableEvidence {
    bytes: usize,
    rows: Vec<(String, usize)>,
}

#[derive(Default)]
pub(crate) struct RequestEvidenceBudget {
    bytes: usize,
    // Diagnostic rows are never evicted. Lower priorities are indexed by
    // RequestEvidencePriority in order from the first to the last to evict.
    evictable: [EvictableEvidence; RequestEvidencePriority::Diagnostic as usize],
    pub(crate) limited: bool,
}

impl RequestEvidenceBudget {
    pub(crate) fn insert<T>(
        &mut self,
        rows: &mut BTreeMap<String, T>,
        id: &str,
        row: T,
        row_bytes: usize,
        priority: RequestEvidencePriority,
    ) {
        let size = row_bytes + id.len() + 4;
        let budget = MAX_REQUEST_EVIDENCE_BYTES - 2; // Surrounding JSON object.
        let priority = priority as usize;
        let evictable = &mut self.evictable[..priority];
        let reclaimable: usize = evictable.iter().map(|tier| tier.bytes).sum();
        if self.bytes - reclaimable + size > budget {
            self.limited = true;
            return;
        }
        // HTTP status is also available in Traffic. Free space for browser
        // observations, keeping exclusions ahead of cookie inclusion.
        for tier in evictable {
            while self.bytes + size > budget {
                let Some((id, bytes)) = tier.rows.pop() else {
                    break;
                };
                rows.remove(&id);
                tier.bytes -= bytes;
                self.bytes -= bytes;
                self.limited = true;
            }
        }
        if let Some(tier) = self.evictable.get_mut(priority) {
            tier.bytes += size;
            tier.rows.push((id.into(), size));
        }
        self.bytes += size;
        rows.insert(id.into(), row);
    }
}

#[cfg(test)]
#[test]
fn netlog_request_evidence_reclaims_lower_priorities_in_order() {
    use RequestEvidencePriority::{CookieInclusion, Diagnostic, HttpOutcome};

    let mut budget = RequestEvidenceBudget::default();
    let mut rows = BTreeMap::new();
    let size = MAX_REQUEST_EVIDENCE_BYTES / 2 - 16;
    budget.insert(&mut rows, "http", "status", size, HttpOutcome);
    budget.insert(&mut rows, "included", "include", size, CookieInclusion);
    assert!(!budget.limited);

    budget.insert(&mut rows, "excluded", "exclude", size, Diagnostic);
    assert!(budget.limited);
    assert!(rows.contains_key("included"));
    assert!(!rows.contains_key("http"));

    budget.insert(&mut rows, "redirect", "followed", size, Diagnostic);
    budget.insert(&mut rows, "later", "include", size, CookieInclusion);
    assert_eq!(
        rows.keys().map(String::as_str).collect::<Vec<_>>(),
        ["excluded", "redirect"]
    );
}

/// A portable request outcome with its supporting record.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogRequestOutcome {
    /// Zero-based original event index.
    pub event_index: usize,
    /// Recorded HTTP status, when available.
    pub status: Option<u16>,
    /// Recorded final network error, when available.
    pub network_error: Option<i64>,
    /// Original record containing the network error when it differs from the outcome record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_error_event_index: Option<usize>,
    /// The browser explicitly canceled the request.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

pub(crate) const BROWSER_CANCELLED_REQUEST: &str = "The browser canceled the request.";

/// A recorded inclusion or exclusion decision for a cookie operation.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogCookieDecision {
    /// Zero-based original event index.
    pub event_index: usize,
    /// Recorded operation, such as `send` or `store`.
    pub operation: &'static str,
    /// Chromium explicitly recorded inclusion.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub included: bool,
    /// Recorded exclusion flags.
    pub reasons: Vec<String>,
}

/// Redirect attribution supported by the recorded events.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogRedirect {
    /// Zero-based original event index.
    pub event_index: usize,
    /// Whether Chromium recorded a browser redirect or only a redirect observation.
    pub kind: &'static str,
    /// Recorded HTTP status when a response head survives.
    pub status: Option<u16>,
    /// Recognized browser-generated reason when explicitly recorded.
    pub reason: Option<&'static str>,
}

/// An informational 103 response, separate from the final response head.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogEarlyHint {
    /// Zero-based original event index.
    pub event_index: usize,
    /// Recorded or expressly identified informational status.
    pub status: u16,
    /// Names of recorded informational headers.
    pub header_names: Vec<String>,
}

/// Raw event JSON available only via the explicit local desktop action.
#[derive(Clone, Serialize)]
pub struct NetlogRawEvent {
    /// Original JSON from the capture. Large records return a prefix.
    pub json: String,
    /// The JSON was shortened to the per-event preview limit.
    pub truncated: bool,
}

impl std::fmt::Debug for NetlogRawEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NetlogRawEvent")
            .field("bytes", &self.json.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}

impl NetlogEvent {
    pub(crate) fn searchable_text(&self, text: &mut String) {
        // The separator cannot appear in a projected field or a search term.
        text.clear();
        let mut append = |field: &str| {
            text.push_str(field);
            text.push('\0');
        };
        for field in [
            &self.event_type,
            &self.source_type,
            &self.phase,
            &self.category,
        ] {
            append(field);
        }
        if let Some(source) = &self.source_original_id {
            append(source);
        }
        if let Some(scope) = &self.source_scope {
            append(scope);
        }
        for index in self
            .original_record_index
            .into_iter()
            .chain(Some(self.index))
        {
            append(&index.to_string());
        }
        if let Some(source) = self.source_id {
            append(&source.to_string());
        }
        if let Some(time) = self.timestamp_ms {
            append(&time.to_string());
        }
        for field in &self.fields {
            append(&field.label);
            append(&field.value);
        }
        for dependency in &self.dependencies {
            append(&dependency.source_type);
            append(&dependency.source_id.to_string());
        }
        if text.is_ascii() {
            text.make_ascii_lowercase();
        } else {
            *text = text.to_lowercase();
        }
    }
}

#[derive(Debug)]
pub(crate) struct NetlogEvidence {
    lease: Lease,
    body_memory_bytes: u64,
    searches: Mutex<Searches>,
    read_cancellations: tokio::sync::Notify,
    revision: AtomicU64,
}

#[derive(Debug, Default)]
struct Searches {
    active: HashMap<String, Weak<AtomicBool>>,
    anonymous: Vec<Weak<AtomicBool>>,
    recent_cancellations: VecDeque<String>,
}

impl Searches {
    fn start(&mut self, id: Option<&str>) -> Arc<AtomicBool> {
        self.active.retain(|_, token| token.strong_count() != 0);
        self.anonymous.retain(|token| token.strong_count() != 0);
        let Some(id) = id else {
            let token = Arc::default();
            self.anonymous.push(Arc::downgrade(&token));
            return token;
        };
        if let Some(token) = self.active.get(id).and_then(Weak::upgrade) {
            return token;
        }
        let token = Arc::new(AtomicBool::new(
            self.recent_cancellations.iter().any(|recent| recent == id),
        ));
        self.active.insert(id.to_owned(), Arc::downgrade(&token));
        token
    }

    fn cancel(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            if let Some(token) = self.active.remove(id).and_then(|token| token.upgrade()) {
                token.store(true, Ordering::Release);
            }
            if !self.recent_cancellations.iter().any(|recent| recent == id) {
                if self.recent_cancellations.len() == MAX_RECENT_CANCELLATIONS {
                    self.recent_cancellations.pop_front();
                }
                self.recent_cancellations.push_back(id.to_owned());
            }
        } else {
            for token in self
                .active
                .values()
                .chain(&self.anonymous)
                .filter_map(Weak::upgrade)
            {
                token.store(true, Ordering::Release);
            }
        }
    }
}

impl NetlogEvidence {
    pub(crate) fn new(lease: Lease, body_memory_bytes: u64) -> Self {
        Self {
            lease,
            body_memory_bytes,
            searches: Mutex::default(),
            read_cancellations: tokio::sync::Notify::new(),
            revision: AtomicU64::new(0),
        }
    }

    pub(crate) fn begin_read(&self, id: Option<&str>) -> Arc<AtomicBool> {
        self.searches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .start(id.filter(|id| id.len() <= 64))
    }

    pub(crate) fn cancel_search(&self, id: Option<&str>) {
        if id.is_none_or(|id| id.len() <= 64) {
            self.searches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cancel(id);
            self.read_cancellations.notify_waiters();
        }
    }

    pub(crate) async fn read_canceled(&self, canceled: &AtomicBool) {
        loop {
            let notification = self.read_cancellations.notified();
            if canceled.load(Ordering::Acquire) {
                return;
            }
            notification.await;
        }
    }

    pub(crate) fn suspend(&self, suspended: bool) {
        self.revision
            .try_update(Ordering::AcqRel, Ordering::Acquire, |revision| {
                (revision.is_multiple_of(2) == suspended).then_some(revision.wrapping_add(1))
            })
            .ok();
        if suspended {
            self.cancel_search(None);
        }
    }

    pub(crate) fn retained_bytes(&self) -> u64 {
        self.lease.retained_bytes()
    }

    pub(crate) fn retained_memory_bytes(&self) -> u64 {
        self.lease
            .retained_memory_bytes()
            .saturating_add(self.body_memory_bytes)
    }

    pub(crate) fn active_revision(&self) -> Option<u64> {
        let revision = self.revision.load(Ordering::Acquire);
        revision.is_multiple_of(2).then_some(revision)
    }

    pub(crate) fn request_context(
        &self,
        original: &str,
        exchange: &str,
        canceled: &AtomicBool,
    ) -> Result<NetlogRequestContext, AppError> {
        self.lease.read(canceled, |reader, requests| {
            request_context::read(reader, requests, original, exchange)
        })
    }

    pub(crate) fn saved_observations(
        &self,
        included: &HashSet<String>,
    ) -> Result<serde_json::Map<String, Value>, AppError> {
        let mut rows = serde_json::Map::new();
        for request in self
            .lease
            .requests()
            .iter()
            .filter(|request| included.contains(&request.original))
        {
            let row: Value = serde_json::from_str(&request.observations).map_err(|_| {
                crate::traces::invalid("The recorded request observations are invalid")
            })?;
            if RequestEvidencePriority::for_observations(
                request.diagnostic_observations,
                row["cookies"]
                    .as_array()
                    .is_some_and(|cookies| !cookies.is_empty()),
                !row["outcome"].is_null(),
            )
            .is_some()
            {
                rows.insert(request.original.clone(), row);
            }
        }
        Ok(rows)
    }

    #[cfg(test)]
    pub(crate) fn events(
        &self,
        query: &NetlogEventQuery,
        link_available: impl Fn(&str) -> bool,
    ) -> NetlogEventPage {
        self.search(query, &Arc::default(), link_available).unwrap()
    }

    pub(crate) fn search(
        &self,
        query: &NetlogEventQuery,
        canceled: &Arc<AtomicBool>,
        link_available: impl Fn(&str) -> bool,
    ) -> Result<NetlogEventPage, AppError> {
        self.lease.read(canceled, |reader, requests| {
            search(reader, requests, query, link_available)
        })
    }

    #[cfg(test)]
    pub(crate) fn raw_event(&self, index: usize) -> Option<NetlogRawEvent> {
        self.preview(index, None, &Arc::default()).ok()
    }

    pub(crate) fn preview(
        &self,
        index: usize,
        offset: Option<usize>,
        canceled: &Arc<AtomicBool>,
    ) -> Result<NetlogRawEvent, AppError> {
        self.lease.read(canceled, |reader, _| {
            self.lease.preview(reader, index, offset)
        })
    }
}

#[cfg(test)]
#[test]
fn netlog_cancellation_is_scoped_when_commands_arrive_out_of_order() {
    let mut searches = Searches::default();
    searches.cancel(Some("superseded"));
    let current = searches.start(Some("current"));
    let superseded = searches.start(Some("superseded"));
    let preview = searches.start(None);
    assert!(superseded.load(Ordering::Acquire));
    assert!(!current.load(Ordering::Acquire));
    searches.cancel(None);
    assert!(current.load(Ordering::Acquire));
    assert!(preview.load(Ordering::Acquire));
}

pub(crate) fn links_for(
    requests: &Requests,
    event: &NetlogEvent,
    meta: Event,
    link_available: &impl Fn(&str) -> bool,
    mut skip: usize,
    page_size: usize,
) -> (Vec<NetlogRequestRef>, bool) {
    let Some(source) = meta.source() else {
        return (Vec::new(), false);
    };
    let exact = requests.exact(source, meta, event.index);
    let endpoint = requests.endpoint_link(event.index);
    if exact.is_some() || endpoint.is_some() {
        let links = exact
            .into_iter()
            .chain(
                endpoint
                    .filter(|owner| exact.is_none_or(|request| owner.original != request.original)),
            )
            .filter(|request| link_available(&request.exchange))
            .skip(skip)
            .map(request_ref)
            .collect();
        return (links, false);
    }
    if event.shared_attribution == SharedAttribution::Unattributed {
        return (Vec::new(), false);
    }
    let mut links = Vec::new();
    for request in requests
        .linked(source)
        .filter(|request| request.shared(meta, event.index))
    {
        if link_available(&request.exchange) {
            if skip != 0 {
                skip -= 1;
                continue;
            }
            if links.len() == page_size {
                return (links, true);
            }
            links.push(request_ref(request));
        }
    }
    (links, false)
}

// A shared event matches if at least one linked request has a matching ID
// and its setup window includes the record. Keep the union of those windows.
#[derive(Default)]
struct SetupWindows {
    unbounded: bool,
    latest_time: Option<(f64, usize)>,
    latest_record: Option<usize>,
    latest_untimed_record: Option<usize>,
}

impl SetupWindows {
    fn include(&mut self, setup: Option<(Option<f64>, usize)>) {
        let Some((time, record)) = setup else {
            self.unbounded = true;
            return;
        };
        self.latest_record = self.latest_record.max(Some(record));
        if let Some(time) = time {
            let end = (time, record);
            if self.latest_time.is_none_or(|latest| end > latest) {
                self.latest_time = Some(end);
            }
        } else {
            self.latest_untimed_record = self.latest_untimed_record.max(Some(record));
        }
    }

    fn includes(&self, time: Option<f64>, record: usize) -> bool {
        self.unbounded
            || match time {
                Some(time) => {
                    self.latest_time.is_some_and(|end| (time, record) <= end)
                        || self.latest_untimed_record.is_some_and(|end| record <= end)
                }
                None => self.latest_record.is_some_and(|end| record <= end),
            }
    }
}

#[derive(Default)]
struct RequestMatches<'a> {
    direct: HashSet<&'a str>,
    shared: HashMap<u64, SetupWindows>,
}

impl<'a> RequestMatches<'a> {
    fn new(
        requests: &'a Requests,
        text: &str,
        link_available: &impl Fn(&str) -> bool,
        check: impl Fn() -> Result<(), AppError>,
    ) -> Result<Self, AppError> {
        let mut result = Self::default();
        if text.is_empty() {
            return Ok(result);
        }
        for request in requests.iter() {
            check()?;
            let matches = request.original.contains(text)
                || (request.exchange.contains(text) && link_available(&request.exchange));
            if !matches {
                continue;
            }
            result.direct.insert(&request.original);
            for &source in &request.linked {
                result
                    .shared
                    .entry(source)
                    .or_default()
                    .include(request.setup);
            }
        }
        Ok(result)
    }

    fn includes(&self, requests: &Requests, meta: Event, record: usize) -> bool {
        if requests
            .endpoint_link(record)
            .is_some_and(|request| self.direct.contains(request.original.as_str()))
        {
            return true;
        }
        let Some(source) = meta.source() else {
            return false;
        };
        requests.exact(source, meta, record).map_or_else(
            || {
                self.shared
                    .get(&source)
                    .is_some_and(|windows| windows.includes(meta.time(), record))
            },
            |request| self.direct.contains(request.original.as_str()),
        )
    }
}

fn request_ref(request: &Request) -> NetlogRequestRef {
    NetlogRequestRef {
        id: request.exchange.clone(),
        original_id: request.original.clone(),
    }
}

#[allow(clippy::too_many_lines)]
fn search(
    reader: &mut Reader<'_>,
    requests: &Requests,
    query: &NetlogEventQuery,
    link_available: impl Fn(&str) -> bool,
) -> Result<NetlogEventPage, AppError> {
    let text = query
        .search
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let exact = query
        .original_request_id
        .as_deref()
        .and_then(|id| requests.get(id));
    if text.contains('\0') || (query.original_request_id.is_some() && exact.is_none()) {
        return Ok(NetlogEventPage {
            total: 0,
            next_cursor: None,
            previous_cursor: None,
            events: Vec::new(),
        });
    }
    let limit = query
        .limit
        .unwrap_or(MAX_EVENT_PAGE)
        .clamp(1, MAX_EVENT_PAGE);
    let reverse = query.before.is_some();
    let first = query.after.map_or(0, |record| record.saturating_add(1));
    let stop = query
        .before
        .unwrap_or(reader.len())
        .min(reader.len())
        .max(first);
    let mut selected = query
        .records
        .iter()
        .copied()
        .filter(|record| (first..stop).contains(record))
        .collect::<Vec<_>>();
    selected.sort_unstable();
    selected.dedup();
    let count = if query.records.is_empty() {
        stop - first
    } else {
        selected.len()
    };
    let request_matches = RequestMatches::new(requests, &text, &link_available, || reader.check())?;
    let mut blocks = if query.include_original {
        None
    } else {
        reader.search_blocks(&text)?
    };
    let mut projected_text = String::new();
    let mut events = Vec::new();
    // Reserve room for the cursor fields and surrounding object.
    let mut bytes = 128_usize;
    let mut more = false;
    for ordinal in 0..count {
        reader.check()?;
        let ordinal = if reverse {
            count - ordinal - 1
        } else {
            ordinal
        };
        let record = if query.records.is_empty() {
            first + ordinal
        } else {
            selected[ordinal]
        };
        let could_match = match &mut blocks {
            Some(blocks) => blocks.could_match(record)?,
            None => true,
        };
        if !could_match && request_matches.direct.is_empty() {
            continue;
        }
        let meta = reader.meta(record)?;
        if query.source_id.is_some_and(|id| meta.source() != Some(id))
            || query
                .category
                .as_deref()
                .is_some_and(|category| meta.category() != category)
            || (query.failures_only && !meta.failed())
            || exact.is_some_and(|request| {
                requests.read_error_owner(record).map_or_else(
                    || {
                        !request.exact(meta, record)
                            && !request.shared(meta, record)
                            && requests
                                .endpoint_link(record)
                                .is_none_or(|owner| owner.original != request.original)
                    },
                    |owner| owner.original != request.original,
                )
            })
        {
            continue;
        }
        let projected = could_match
            .then(|| reader.projection(record, meta))
            .transpose()?;
        let match_event = projected.as_ref().is_some_and(|event| {
            if text.is_empty() {
                return true;
            }
            event.searchable_text(&mut projected_text);
            projected_text.contains(&text)
                || query.include_original && reader.original_contains(&text)
        });
        if !match_event && !request_matches.includes(requests, meta, record) {
            continue;
        }
        let mut event = match projected {
            Some(event) => event,
            None => reader.projection(record, meta)?,
        };
        if event.shared_attribution == SharedAttribution::Unattributed
            && requests.read_error_owner(record).is_none()
            && (exact.is_some() || !match_event)
        {
            continue;
        }
        let (links, links_limited) = links_for(
            requests,
            &event,
            meta,
            &link_available,
            query.request_offset,
            LINKS_PER_PAGE,
        );
        event.requests = links;
        event.requests_limited = links_limited;
        let row_bytes = serde_json::to_vec(&event)
            .map_err(|_| crate::traces::invalid("The event page could not be encoded"))?
            .len()
            + 1;
        if events.len() == limit
            || !events.is_empty() && bytes.saturating_add(row_bytes) > MAX_PAGE_BYTES
        {
            more = true;
            break;
        }
        bytes += row_bytes;
        events.push(event);
    }
    if reverse {
        events.reverse();
    }
    let next_cursor = (if reverse {
        query.before.is_some()
    } else {
        more
    })
    .then(|| events.last().map(|event| event.index))
    .flatten();
    let previous_cursor = (if reverse { more } else { query.after.is_some() })
        .then(|| events.first().map(|event| event.index))
        .flatten();
    Ok(NetlogEventPage {
        total: events.len(),
        next_cursor,
        previous_cursor,
        events,
    })
}

/// Remove private diagnostic identifiers from the structured source context.
pub(crate) fn redact_netlog_context(context: &mut Value) {
    let Some(context) = context
        .as_object_mut()
        .filter(|context| context.contains_key("netlog"))
    else {
        return;
    };
    context.remove("polledData");
    if let Some(constants) = context.get_mut("constants").and_then(Value::as_object_mut) {
        constants.remove("clientInfo");
    }
    let Some(summary) = context.get_mut("netlog").and_then(Value::as_object_mut) else {
        return;
    };
    summary.insert("extensions".into(), Value::Array(Vec::new()));
    for collection in ["dns", "connections"] {
        if let Some(rows) = summary.get_mut(collection).and_then(Value::as_array_mut) {
            for row in rows {
                if let Some(fields) = row.get_mut("fields").and_then(Value::as_array_mut) {
                    fields.retain(|field| {
                        !matches!(
                            field["label"].as_str(),
                            Some("Host" | "Address" | "Local address" | "Remote address" | "Proxy")
                        )
                    });
                }
            }
        }
    }
}
