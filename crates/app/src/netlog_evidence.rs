//! Bounded diagnostic projections for a locally loaded Chromium `NetLog`.

use crate::AppError;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;
#[path = "netlog_request_context.rs"]
mod request_context;
#[path = "netlog_sources.rs"]
mod sources;
#[path = "netlog_window.rs"]
mod window;
use crate::traces::json::netlog_store::{Event, Lease, Reader, Request, Requests};
pub(crate) use request_context::has_context_event;
pub use request_context::{NetlogFinding, NetlogRequestContext};
pub(crate) use sources::SourceIndex;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
pub use window::{EventWindow, WindowRequest};

const MAX_EVENT_PAGE: usize = 50;
const MAX_PAGE_BYTES: usize = 256 * 1024;
const LINKS_PER_PAGE: usize = 32;
const MAX_RECENT_CANCELLATIONS: usize = 128;
pub(crate) const MAX_REQUEST_EVIDENCE_BYTES: usize = 512 * 1024;
pub(crate) const CACHED_RESPONSE: &str = "Served from browser cache";
pub(crate) const CACHED_REDIRECT: &str = "Browser followed a cached redirect";
pub(crate) const ENDED_WITHOUT_HEAD: &str = "Request ended. Response details unavailable.";
pub(crate) const END_MISSING: &str = "Request end was not recorded";
pub(crate) const FOLLOWED_BROWSER_REDIRECT: &str = "Browser followed the redirect";

// Trace track IDs can be decimal or hexadecimal. Use the same interpretation
// when assigning internal identities and ordering the visible source IDs.
pub(crate) fn numeric_source_id(id: &str) -> Option<u64> {
    id.strip_prefix("0x")
        .or_else(|| id.strip_prefix("0X"))
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .or_else(|| id.parse().ok())
}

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

fn deserialize_source_ids<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<u64>, D::Error> {
    Vec::<WireSourceId>::deserialize(deserializer)?
        .into_iter()
        .map(WireSourceId::into_id)
        .collect()
}

/// A capture-wide `NetLog` summary that can travel with native traces.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogSummary {
    // Request, resolver and transport starts, socket bytes in/out, failures,
    // timed events, cache bytes read/written and peak concurrent sockets.
    pub(crate) activity: BTreeMap<i64, [u64; 10]>,
    pub(crate) interval_ms: i64,
    pub(crate) time_tick_offset: Option<f64>,
    pub(crate) earlier_event_count: usize,
    pub(crate) request_failures: usize,
    pub(crate) other_failures: usize,
    pub(crate) outcomes: BTreeMap<String, usize>,
    pub(crate) request_source_count: usize,
    pub(crate) diagnostic_groups: BTreeMap<String, usize>,
    pub(crate) failure_examples: BTreeMap<String, NetlogSummarySource>,
    pub(crate) capture_start_ms: Option<f64>,
    pub(crate) capture_end_ms: Option<f64>,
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
    /// Socket and connection-job events with recorded failures.
    pub socket_failures: usize,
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
    /// Original ID and scope for a source normalized during trace import.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_display_id: Option<String>,
    /// Decoded source type.
    pub source_type: String,
    /// Zero-based event index in the original import.
    pub event_index: usize,
    /// Records backing the displayed observations.
    pub supporting_records: Vec<usize>,
    /// Source result at the last recorded operation, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Selected details from the related events.
    pub fields: Vec<NetlogField>,
    /// Portable original IDs for linked request hops in this capture.
    pub original_request_ids: Vec<String>,
}

// The desktop must be able to distinguish adjacent whole milliseconds.
// Use the same bounds for indexing, the capture origin and plotted bins.
pub(crate) fn usable_tick(tick: f64) -> bool {
    tick.abs() < 9_007_199_254_740_992.0
}

/// Coarsen the time axis to at most 48 equal intervals.
#[derive(Default, Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Activity {
    last_tick: Option<f64>,
    #[serde(skip)]
    origin: Option<i64>,
    pub(crate) width: i64,
    pub(crate) bins: BTreeMap<i64, [u64; 10]>,
}

impl Activity {
    #[allow(clippy::cast_possible_truncation)] // A bucket begins on a whole millisecond.
    fn set_origin(&mut self, time: f64) {
        if usable_tick(time) {
            self.origin = Some(time.floor() as i64);
        }
    }

    pub(crate) fn counts(event: &NetlogEvent, params: &Value) -> [u64; 10] {
        let mut sample = [0; 10];
        if event.phase != "PHASE_END" {
            match event.event_type.as_str() {
                "URL_REQUEST_START_JOB" => sample[0] = 1,
                "HOST_RESOLVER_MANAGER_REQUEST"
                | "HOST_RESOLVER_IMPL_REQUEST"
                | "HOST_RESOLVER_SERVICE_ENDPOINT_REQUEST"
                | "DNS_TRANSACTION" => sample[1] = 1,
                "TCP_CONNECT_ATTEMPT" | "SSL_CONNECT" | "QUIC_SESSION" => sample[2] = 1,
                "SOCKET_BYTES_RECEIVED" | "UDP_BYTES_RECEIVED" => {
                    sample[3] = params["byte_count"].as_u64().unwrap_or_default();
                }
                "SOCKET_BYTES_SENT" | "UDP_BYTES_SENT" => {
                    sample[4] = params["byte_count"].as_u64().unwrap_or_default();
                }
                _ => {}
            }
        }
        // A begin can describe buffer capacity. Only completed or
        // instantaneous transfers report measured cache I/O.
        if event.phase != "PHASE_BEGIN"
            && !event.failed
            && let Some(bytes) = params["bytes_copied"]
                .as_u64()
                .or_else(|| params["byte_count"].as_u64())
        {
            match event.event_type.as_str() {
                "HTTP_CACHE_READ_DATA" | "DISK_CACHE_ENTRY_READ_DATA" => sample[7] = bytes,
                "HTTP_CACHE_WRITE_DATA" | "DISK_CACHE_ENTRY_WRITE_DATA" => sample[8] = bytes,
                _ => {}
            }
        }
        sample[5] = u64::from(event.failed);
        sample[6] = 1;
        sample
    }

    #[allow(clippy::cast_possible_truncation)] // A bucket begins on a whole millisecond.
    pub(crate) fn sample(&mut self, time: Option<f64>, sample: [u64; 10]) {
        let Some(time) = time.filter(|&t| usable_tick(t)) else {
            return;
        };
        self.last_tick = Some(self.last_tick.map_or(time, |last| last.max(time)));
        self.width = self.width.max(1);
        self.include(time.floor() as i64, sample);
        while let (Some(first), Some(last)) =
            (self.bins.keys().next(), self.bins.keys().next_back())
        {
            if (last - first) / self.width < 48 {
                break;
            }
            self.width *= 2;
            for (stamp, values) in std::mem::take(&mut self.bins) {
                self.include(stamp, values);
            }
        }
    }
    fn include(&mut self, time: i64, values: [u64; 10]) {
        let slot = self
            .bins
            .entry({
                let origin = *self.origin.get_or_insert(time);
                origin + (time - origin).div_euclid(self.width) * self.width
            })
            .or_default();
        for (v, extra) in slot.iter_mut().zip(values) {
            *v = v.saturating_add(extra);
        }
    }
}

/// A page of Chromium events from one loaded `NetLog`.
#[derive(Clone, Debug, Serialize)]
pub struct NetlogEventPage {
    /// Position and group metadata for a virtualized result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<EventWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) activity: Option<Activity>,
    /// Number of rows returned in this page.
    pub total: usize,
    /// Matches across all pages when requested on the first page.
    #[serde(rename = "matched", skip_serializing_if = "Option::is_none")]
    pub matched: Option<usize>,
    /// Fetch the next page after this original record.
    #[serde(rename = "nextCursor")]
    pub next_cursor: Option<usize>,
    /// Fetch the previous page before this original record.
    #[serde(rename = "previousCursor")]
    pub previous_cursor: Option<usize>,
    /// Event rows in the requested order, retaining original record IDs.
    pub events: Vec<NetlogEvent>,
}

/// Filters for the local `NetLog` event index.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent filter, grouping and count options"
)]
pub struct NetlogEventQuery {
    /// Seek by visible position with optional folding and compound filters.
    pub window: Option<WindowRequest>,
    /// Case-insensitive substring in projected event, source or request fields.
    pub search: Option<String>,
    /// Also search the original JSON bytes, including private parameters.
    #[serde(default)]
    pub include_original: bool,
    /// Return the first matching event per source, in source order.
    #[serde(default)]
    pub group_sources: bool,
    /// Order events by timestamp with original record ID as the tie breaker.
    #[serde(default)]
    pub chronological: bool,
    /// Restrict event searches to these linked internal source identities.
    #[serde(default, deserialize_with = "deserialize_source_ids")]
    pub linked_sources: Vec<u64>,
    /// Open an unfiltered source history at this record, keeping earlier pages reachable.
    pub focus_record: Option<usize>,
    /// Source order, optionally prefixed with - for descending.
    pub source_sort: Option<String>,
    /// Match only records owned by request steps with this outcome.
    pub request_outcome: Option<String>,
    /// Source histories to merge on the capture clock. Independent of list filters.
    #[serde(default, deserialize_with = "deserialize_source_ids")]
    pub compare_sources: Vec<u64>,
    /// Exact source types, matched without regard to ASCII case.
    #[serde(default)]
    pub source_types: Vec<String>,
    /// Exact displayed source IDs, including scoped trace identifiers.
    #[serde(default)]
    pub source_ids: Vec<String>,
    /// Inclusive start and exclusive end on the recorded monotonic clock.
    pub start_ms: Option<f64>,
    /// Exclusive interval end in milliseconds.
    pub end_ms: Option<f64>,
    /// Count matches beyond the first page for the Events status.
    #[serde(default)]
    pub count_matches: bool,
    /// Number of request links already displayed for each selected event.
    #[serde(default)]
    pub request_offset: usize,
    /// Category to match. Omit to include all categories.
    pub category: Option<String>,
    /// Include only events with a recorded failure.
    #[serde(default)]
    pub failures_only: bool,
    /// Match snapshots of existing requests and records before the timeline origin.
    #[serde(default)]
    pub earlier_only: bool,
    /// Records without a plotted timestamp that aren't earlier observations.
    #[serde(default)]
    pub untimed_only: bool,
    /// Re-bin the selected interval using indexed timestamps and failure flags only.
    #[serde(default)]
    pub timeline_only: bool,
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
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent facts about the event and its display projection"
)]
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
    /// Offset from the first timestamp in this log.
    pub offset_ms: Option<f64>,
    /// Snapshot of a request already alive when recording began.
    pub already_active: bool,
    /// Legacy passive records predate the start of active logging.
    pub passive: bool,
    /// Elapsed time for a paired operation, on its end record.
    pub duration_ms: Option<f64>,
    pub(crate) source_info: Option<sources::SourceInfo>,
    /// Recorded event phase.
    pub phase: String,
    // Only known instantaneous events can fold when the exporter omits
    // the phase. Keep an explicit but undecodable phase distinct.
    #[serde(skip)]
    pub(crate) phase_missing: bool,
    /// Event category used for filtering.
    pub category: String,
    /// The event contains a recorded failure.
    pub failed: bool,
    // Keep the normalized ID for pairing without parsing display labels.
    #[serde(skip)]
    pub(crate) stream_id: Option<i64>,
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
    /// Original ID and scope of the target, when normalized during trace import.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_display_id: Option<String>,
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
    /// Delivery from cache without recorded network headers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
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

fn dns_response_label(code: &str) -> String {
    if code == "3" {
        "NXDOMAIN".into()
    } else {
        format!("DNS response {code}")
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
            if field.label == "DNS response code" && field.value != "0" {
                // Index the displayed reason as well as the raw numeric code.
                append(&dns_response_label(&field.value));
            }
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
    sources: SourceIndex,
    body_memory_bytes: u64,
    source_memory_bytes: u64,
    searches: Mutex<Searches>,
    windows: Mutex<window::Cache>,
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
    pub(crate) fn new(lease: Lease, sources: SourceIndex, body_memory_bytes: u64) -> Self {
        Self {
            lease,
            source_memory_bytes: sources.bytes(),
            sources,
            body_memory_bytes,
            searches: Mutex::default(),
            windows: Mutex::default(),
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
            *self
                .windows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = window::Cache::default();
        }
    }

    pub(crate) fn retained_bytes(&self) -> u64 {
        self.lease
            .retained_bytes()
            .saturating_add(self.source_memory_bytes)
    }

    pub(crate) fn retained_memory_bytes(&self) -> u64 {
        self.lease
            .retained_memory_bytes()
            .saturating_add(self.body_memory_bytes)
            .saturating_add(self.source_memory_bytes)
            .saturating_add(
                self.windows
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .bytes(),
            )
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
            if let Some(options) = &query.window {
                return window::read(self, reader, requests, query, options, &link_available);
            }
            search(
                reader,
                requests,
                &self.sources,
                query,
                &link_available,
                None,
                None,
            )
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestRelation {
    Direct,
    Related,
}

fn request_relation(
    request: &Request,
    requests: &Requests,
    meta: Event,
    record: usize,
) -> Option<RequestRelation> {
    // A response read error belongs exclusively to the request holding
    // the socket lease, even if another request shares earlier setup.
    if let Some(owner) = requests.read_error_owner(record) {
        return (owner.original == request.original).then_some(RequestRelation::Direct);
    }
    if request.exact(meta, record)
        || requests
            .endpoint_link(record)
            .is_some_and(|r| r.original == request.original)
    {
        return Some(RequestRelation::Direct);
    }
    request
        .shared(meta, record)
        .then_some(RequestRelation::Related)
}

// Recorded attribution is independent of which Traffic rows are still visible.
pub(crate) fn requests_for<'a>(
    requests: &'a Requests,
    event: &NetlogEvent,
    meta: Event,
) -> impl Iterator<Item = &'a Request> + use<'a> {
    let source = meta.source();
    let index = event.index;
    let exact = source.and_then(|id| requests.exact(id, meta, index));
    let endpoint = source
        .and_then(|_| requests.endpoint_link(index))
        .filter(|owner| exact.is_none_or(|request| owner.original != request.original));
    let shared = source.filter(|_| {
        exact.is_none()
            && endpoint.is_none()
            && event.shared_attribution != SharedAttribution::Unattributed
    });
    exact.into_iter().chain(endpoint).chain(
        shared
            .into_iter()
            .flat_map(move |id| requests.linked(id))
            .filter(move |request| request.shared(meta, index)),
    )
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

// Request text is searchable independently of the shortened labels in
// Sources. A path supplies context on its own step but never a shared socket.
fn match_request(request: &Request, text: &str, available: &impl Fn(&str) -> bool) -> (bool, bool) {
    let host = request
        .host
        .as_ref()
        .is_some_and(|host| host.to_lowercase().contains(text));
    let context = host || request.destination.to_lowercase().contains(text);
    let linked = host
        || request.original.contains(text)
        || (request.exchange.contains(text) && available(&request.exchange));
    (context, linked)
}

#[derive(Default)]
struct RequestMatches<'a> {
    context: HashSet<&'a str>,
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
            let (context, matches) = match_request(request, text, link_available);
            if context {
                result.context.insert(&request.original);
            }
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
    sources: &SourceIndex,
    query: &NetlogEventQuery,
    link_available: &impl Fn(&str) -> bool,
    mut collect: Option<&mut Vec<usize>>,
    ordered: Option<&[usize]>,
) -> Result<NetlogEventPage, AppError> {
    if query.timeline_only {
        let (Some(start), Some(end)) = (query.start_ms, query.end_ms) else {
            return Err(crate::traces::invalid("Select a time interval first"));
        };
        // Align finer bins to the selected boundary. Otherwise the first
        // matching tick can shift the last bin past the selected end and
        // "View events in range" can pick up records outside this zoom.
        let mut activity = Activity::default();
        activity.set_origin(start);
        for index in reader.chronological_records(None, None, Some(start), Some(end))? {
            reader.check()?;
            let index = index?;
            let meta = reader.meta(index)?;
            if !meta.earlier()
                && let Some(tick) = meta.time()
                && (start..end).contains(&tick)
            {
                activity.sample(Some(tick), reader.activity_sample(index, meta)?);
            }
        }
        sources.socket_counts(&mut activity, start..end, || reader.check())?;
        return Ok(NetlogEventPage {
            window: None,
            activity: Some(activity),
            total: 0,
            matched: None,
            next_cursor: None,
            previous_cursor: None,
            events: Vec::new(),
        });
    }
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
    let comparing = !query.compare_sources.is_empty();
    let chronological = query.chronological && !query.group_sources && !comparing;
    let linked: HashSet<_> = query.linked_sources.iter().copied().collect();
    if linked.len() > MAX_EVENT_PAGE {
        return Err(crate::traces::invalid("Choose up to 50 linked sources"));
    }
    if text.contains('\0')
        || (query.original_request_id.is_some() && exact.is_none())
        || ((query.group_sources || comparing || chronological)
            && query
                .after
                .into_iter()
                .chain(query.before)
                .any(|i| i >= reader.len()))
    {
        return Ok(NetlogEventPage {
            window: None,
            activity: None,
            total: 0,
            matched: Some(0),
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
    let has_interval = query.start_ms.is_some() || query.end_ms.is_some();
    let structured = !query.source_ids.is_empty() || !query.source_types.is_empty();
    let event_filters = structured
        || query.request_outcome.is_some()
        || query.untimed_only
        || query.earlier_only
        || has_interval
        || !text.is_empty()
        || query.category.is_some()
        || query.failures_only
        || exact.is_some()
        || !query.records.is_empty();
    let filtered = event_filters || !linked.is_empty() || query.source_id.is_some();
    let count_matches = query.count_matches && query.after.is_none() && !reverse && !comparing;
    let history = match query.source_id {
        Some(id) if linked.is_empty() => vec![id],
        None => linked.iter().copied().collect(),
        Some(_) => Vec::new(), // Intersecting source filters use the normal search.
    };
    // A focused history or a full match count would otherwise scan the entire
    // capture, even when the selected sources only contain a handful of rows.
    let mut anchor = None;
    let indexed = if ordered.is_some() || collect.is_some() {
        None
    } else if comparing {
        if query.compare_sources.len() > MAX_EVENT_PAGE
            || query.group_sources
            || filtered
            || query.before.is_some() && query.after.is_some()
        {
            return Err(crate::traces::invalid(
                "Choose up to 50 sources for an unfiltered history",
            ));
        }
        let mut ids = query.compare_sources.clone();
        ids.sort_unstable();
        ids.dedup();
        Some(reader.source_page(&ids, query.after, query.before, None, limit + 1)?)
    } else if chronological
        && !event_filters
        && !history.is_empty()
        && query.after.is_none()
        && !reverse
        && (count_matches || query.focus_record.is_some())
    {
        if let Some(record) = query.focus_record
            && record < reader.len()
            && reader
                .meta(record)?
                .source()
                .is_some_and(|id| history.contains(&id))
        {
            anchor = Some(record);
        }
        // A dependency may have finished just before the link was recorded.
        let context = if linked.is_empty() {
            0
        } else {
            (limit / 4).min(4)
        };
        Some(reader.source_page(
            &history,
            None,
            None,
            anchor.map(|i| (i, context)),
            limit + 1,
        )?)
    } else {
        None
    };
    let mut has_previous = indexed
        .as_ref()
        .map_or(query.after.is_some(), |page| page.has_previous);
    let indexed_count = indexed.as_ref().map(|page| page.total);
    // A small source history is cheaper to merge than a full scan. Dense
    // histories and time selections already have the chronological index.
    let sparse = collect.is_some()
        && chronological
        && !history.is_empty()
        && query.records.is_empty()
        && !has_interval
        && query.after.is_none()
        && !reverse
        && sources.history_size(&history) <= reader.len() / 4;
    let explicit = sparse || indexed.is_some() || !query.records.is_empty() || ordered.is_some();
    let selected = if sparse {
        reader.history_records(&history)?
    } else if let Some(slice) = ordered {
        slice.to_vec()
    } else if let Some(page) = indexed {
        page.records
    } else if chronological && explicit {
        reader.chronological_selection(&query.records, query.after, query.before)?
    } else {
        let mut records: Vec<_> = query
            .records
            .iter()
            .copied()
            .filter(|record| (first..stop).contains(record))
            .collect();
        records.sort_unstable();
        records.dedup();
        records
    };
    let count = if explicit {
        selected.len()
    } else {
        stop - first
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
    let grouped = query.group_sources && query.records.is_empty();
    let list_sources = grouped && ordered.is_none();
    // A socket can have shared setup before a direct failure. Filter
    // before choosing a source's first matching record. The chronological
    // list needs both kinds here for its direct and related totals.
    let direct_only = query
        .window
        .as_ref()
        .is_some_and(|window| window.direct && (grouped || window.source_matches));
    // Seekable lists collect one record per matching source and sort that
    // smaller set after all terms. Cursor reads need the order up front.
    let mut sorted = if list_sources
        && query.source_sort.is_some()
        && (collect.is_none() || query.after.is_some() || reverse)
    {
        let ids = sources.sorted(reader, requests, query, link_available)?;
        Some(reader.ranked_records(ids)?)
    } else {
        None
    };
    let mut order = (list_sources && sorted.is_none())
        .then(|| reader.grouped_records(query.after, query.before))
        .transpose()?;
    let mut timeline = (chronological && !explicit)
        .then(|| {
            reader.chronological_records(query.after, query.before, query.start_ms, query.end_ms)
        })
        .transpose()?;
    let mut awaiting_anchor = anchor;
    let count_filtered = count_matches && filtered && indexed_count.is_none();
    let mut matches = 0;
    let ids: HashSet<_> = query
        .source_ids
        .iter()
        .map(|id| id.to_ascii_lowercase())
        .collect();
    let types: HashSet<_> = query
        .source_types
        .iter()
        .map(|kind| kind.to_ascii_uppercase())
        .collect();
    let matches_source = |id: Option<u64>, kind: &str, original: Option<&str>| {
        (types.is_empty() || types.contains(&kind.to_ascii_uppercase()))
            && (ids.is_empty()
                || original.map_or_else(
                    || id.is_some_and(|id| ids.contains(&id.to_string())),
                    |value| ids.contains(&value.to_ascii_lowercase()),
                ))
    };
    let mut previous = None;
    // A source with missing timestamps is indexed in recording order for
    // request reconstruction. The viewer opens its first chronological hit.
    // Keep checking earlier candidates in this group, replacing the one
    // result in place. All other groups can skip straight to the next ID.
    let mut mixed_hit: Option<(u64, f64)> = None;
    let mut ordinal = 0;
    loop {
        reader.check()?;
        let record = if let Some(next_record) = &mut sorted {
            let Some(record) = next_record(previous)? else {
                break;
            };
            record
        } else if let Some(timeline) = &mut timeline {
            let item = if reverse {
                timeline.next_back()
            } else {
                timeline.next()
            };
            let Some(record) = item else { break };
            record?
        } else if let Some(order) = &mut order {
            let item = if reverse {
                order.next_back()
            } else {
                order.next()
            };
            let Some(item) = item else { break };
            let Some(event) = item? else { continue };
            if previous == Some(event.source) {
                continue;
            }
            event.record()
        } else {
            if ordinal >= count {
                break;
            }
            ordinal += 1;
            let ordinal = ordinal - 1;
            let ordinal = if reverse {
                count - ordinal - 1
            } else {
                ordinal
            };
            if explicit {
                selected[ordinal]
            } else {
                first + ordinal
            }
        };
        let could_match = match &mut blocks {
            Some(blocks) => blocks.could_match(record)?,
            None => true,
        };
        let meta = reader.meta(record)?;
        if let Some((source, best)) = mixed_hit
            && meta.source() == Some(source)
            && meta.time().unwrap_or(f64::INFINITY) >= best
        {
            continue;
        }
        if query.untimed_only && (meta.time().is_some() || meta.earlier())
            || query.earlier_only && !meta.earlier()
            || query.source_id.is_some_and(|id| meta.source() != Some(id))
            || (!linked.is_empty() && meta.source().is_none_or(|id| !linked.contains(&id)))
        {
            continue;
        }
        // Explicit tick queries can still address out-of-order events before
        // the origin. Exclude pre-existing snapshots that overlap the plot.
        if has_interval
            && meta.earlier()
            && meta
                .time()
                .zip(sources.start)
                .is_some_and(|(tick, origin)| tick >= origin)
        {
            continue;
        }
        if has_interval
            && meta.time().is_none_or(|time| {
                query.start_ms.is_some_and(|start| time < start)
                    || query.end_ms.is_some_and(|end| time >= end)
            })
        {
            continue;
        }
        // Count exact source matches without decoding every record (which can
        // include multi-megabyte byte transfers) just to populate the status.
        let identity = if structured {
            meta.source().and_then(|id| sources.identity(id))
        } else {
            None
        };
        if identity.is_some_and(|(kind, original)| !matches_source(meta.source(), kind, original)) {
            continue;
        }
        let hop = meta
            .source()
            .and_then(|id| requests.exact(id, meta, record))
            .filter(|request| Some(request.source) == meta.source());
        if let Some(outcome) = &query.request_outcome
            && hop.is_none_or(|request| request.result_kind != outcome)
        {
            continue;
        }
        let hop_host = hop.and_then(|request| request.host.as_ref());
        let context_match = !text.is_empty()
            && (hop.is_some_and(|request| {
                request_matches.context.contains(request.original.as_str())
            }) || sources.matches(meta.source(), record, &text));
        let could_match = could_match || context_match;
        if !could_match && request_matches.direct.is_empty() {
            continue;
        }
        if query
            .category
            .as_deref()
            .is_some_and(|category| meta.category() != category)
            || (query.failures_only && !meta.failed())
            || exact.is_some_and(|request| {
                request_relation(request, requests, meta, record)
                    .is_none_or(|kind| direct_only && kind == RequestRelation::Related)
            })
        {
            continue;
        }
        let mut collect_hit = |ids: &mut Vec<usize>| {
            if list_sources
                && let Some(id) = meta.source()
                && sources.mixed_clock(id)
            {
                if mixed_hit.is_some_and(|(prior, _)| prior == id) {
                    ids.pop();
                }
                mixed_hit = Some((id, meta.time().unwrap_or(f64::INFINITY)));
                previous = None;
            } else {
                previous = meta.source();
            }
            ids.push(record);
        };
        if let Some(ids) = &mut collect
            && text.is_empty()
            && (!structured || identity.is_some())
            && (exact.is_none() || !meta.has_details())
        {
            collect_hit(ids);
            continue;
        }
        // Count metadata-only matches outside the page without reading their JSON.
        if more && text.is_empty() && (!structured || identity.is_some()) && exact.is_none() {
            previous = meta.source();
            matches += 1;
            continue;
        }
        let projected = could_match
            .then(|| reader.projection(record, meta))
            .transpose()?;
        let match_event = projected.as_ref().is_some_and(|event| {
            if text.is_empty() || context_match {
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
        if structured
            && identity.is_none()
            && !matches_source(
                event.source_id,
                &event.source_type,
                event.source_original_id.as_deref(),
            )
        {
            continue;
        }
        matches += 1;
        if let Some(ids) = &mut collect {
            collect_hit(ids);
            continue;
        }
        previous = event.source_id;
        if more {
            continue;
        }
        // Keep a stable, bounded sample for hostname labels, even when a
        // related request is removed or the user pages through its links.
        let mut recorded = Vec::new();
        let mut visible = requests_for(requests, &event, meta)
            .inspect(|request| {
                if recorded.len() < LINKS_PER_PAGE {
                    recorded.push(&request.original);
                }
            })
            .filter(|request| link_available(&request.exchange))
            .skip(query.request_offset);
        event.requests = visible
            .by_ref()
            .take(LINKS_PER_PAGE)
            .map(request_ref)
            .collect();
        event.requests_limited = visible.next().is_some();
        sources.annotate(
            &mut event,
            grouped || events.is_empty() && query.source_id.is_some(),
            requests,
            recorded,
            hop_host,
            &link_available,
        );
        if !text.is_empty()
            && let Some(info) = &mut event.source_info
        {
            info.mark_matching_steps(&request_matches);
        }
        if event.phase == "PHASE_COMPLETE" {
            event.duration_ms = reader
                .end_time(record)?
                .zip(event.timestamp_ms)
                .map(|(end, begin)| end - begin);
        }
        let row_bytes = serde_json::to_vec(&event)
            .map_err(|_| crate::traces::invalid("The event page could not be encoded"))?
            .len()
            + 1;
        // If oversized context would displace the requested event, drop
        // the prefix. It remains accessible via the previous page.
        if awaiting_anchor.is_some() && bytes.saturating_add(row_bytes) > MAX_PAGE_BYTES {
            events.clear();
            bytes = 128;
            has_previous |= matches > 1;
        }
        if awaiting_anchor == Some(record) {
            awaiting_anchor = None;
        }
        if events.len() == limit
            || !events.is_empty() && bytes.saturating_add(row_bytes) > MAX_PAGE_BYTES
        {
            more = true;
            if count_filtered {
                continue;
            }
            break;
        }
        bytes += row_bytes;
        events.push(event);
    }
    if reverse {
        events.reverse();
        // Single-source pages carry the shared header once, on the first
        // displayed row. Backward reads assemble the page in reverse order.
        if !grouped && query.source_id.is_some() && events.len() > 1 {
            events[0].source_info = events.last_mut().and_then(|row| row.source_info.take());
        }
    }
    let next_cursor = (if reverse {
        query.before.is_some()
    } else {
        more
    })
    .then(|| events.last().map(|event| event.index))
    .flatten();
    let previous_cursor = (if reverse { more } else { has_previous })
        .then(|| events.first().map(|event| event.index))
        .flatten();
    Ok(NetlogEventPage {
        window: None,
        activity: None,
        total: events.len(),
        matched: count_matches.then(|| {
            if filtered {
                indexed_count.unwrap_or(matches)
            } else if grouped {
                sources.len()
            } else {
                reader.len()
            }
        }),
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
    summary.remove("failureExamples");
    summary.remove("diagnosticGroups");
    summary.insert("extensions".into(), Value::Array(Vec::new()));
    for collection in ["dns", "connections"] {
        if let Some(rows) = summary.get_mut(collection).and_then(Value::as_array_mut) {
            for row in rows {
                if let Some(row) = row.as_object_mut() {
                    row.remove("sourceDisplayId");
                }
                if let Some(fields) = row.get_mut("fields").and_then(Value::as_array_mut) {
                    fields.retain(|field| {
                        !matches!(
                            field["label"].as_str(),
                            Some(
                                "Host"
                                    | "Related host"
                                    | "Source host"
                                    | "Address"
                                    | "Local address"
                                    | "Remote address"
                                    | "Proxy"
                            )
                        )
                    });
                }
            }
        }
    }
}
