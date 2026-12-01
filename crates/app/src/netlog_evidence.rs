//! Bounded diagnostic projections for a locally loaded Chromium `NetLog`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

const MAX_EVENT_PAGE: usize = 100;

/// A capture-wide `NetLog` summary that can travel with native traces.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogSummary {
    /// Original event count, including events that could not be indexed.
    pub event_count: usize,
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetlogField {
    /// Display name.
    pub label: &'static str,
    /// Bounded value.
    pub value: String,
}

/// A group of diagnostic observations recorded for one `NetLog` source.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogSummarySource {
    /// Source ID scoped to the import.
    pub source_id: u64,
    /// Decoded source type.
    pub source_type: String,
    /// Zero-based event index in the original import.
    pub event_index: usize,
    /// Selected details from the related events.
    pub fields: Vec<NetlogField>,
    /// Portable original IDs for linked request hops in this capture.
    pub original_request_ids: Vec<String>,
}

/// A page of Chromium events from one loaded `NetLog`.
#[derive(Clone, Debug, Serialize)]
pub struct NetlogEventPage {
    /// Number of indexed events matching the filters before paging.
    pub total: usize,
    /// Event rows in original capture order.
    pub events: Vec<NetlogEvent>,
}

/// Filters for the local `NetLog` event index.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogEventQuery {
    /// Case-insensitive substring in projected event, source or request fields.
    pub search: Option<String>,
    /// Category to match. Omit to include all categories.
    pub category: Option<String>,
    /// Include only events with a recorded failure.
    #[serde(default)]
    pub failures_only: bool,
    /// Skip this many matching indexed events.
    pub offset: Option<usize>,
    /// Maximum rows to return, up to 100.
    pub limit: Option<usize>,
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
    pub category: &'static str,
    /// The event contains a recorded failure.
    pub failed: bool,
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
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogDependency {
    /// ID scoped to the same import.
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
    /// Recorded cookie exclusion decisions.
    pub cookies: Vec<NetlogCookieExclusion>,
    /// Recorded browser or network redirect evidence.
    pub redirects: Vec<NetlogRedirect>,
    /// Informational 103 response observations.
    pub early_hints: Vec<NetlogEarlyHint>,
}

/// Reasons recorded for an excluded cookie operation.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetlogCookieExclusion {
    /// Zero-based original event index.
    pub event_index: usize,
    /// Recorded operation, such as `send` or `store`.
    pub operation: &'static str,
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
    /// JSON re-encoded from the original record. Large records return a prefix.
    pub json: String,
    /// The JSON was shortened to the local per-event or aggregate budget.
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

#[derive(Debug, Default)]
pub(crate) struct SourceRequests {
    pub(crate) entries: Vec<usize>,
    pub(crate) limited: bool,
}

#[derive(Debug)]
pub(crate) struct NetlogEvidence {
    pub(crate) events: Vec<NetlogEvent>,
    pub(crate) raw: Vec<Option<NetlogRawEvent>>,
    pub(crate) exact_requests: Vec<Option<usize>>,
    pub(crate) source_requests: HashMap<u64, SourceRequests>,
    pub(crate) request_refs: Vec<NetlogRequestRef>,
    pub(crate) index_bytes: usize,
}

impl NetlogEvidence {
    pub(crate) fn events(
        &self,
        query: &NetlogEventQuery,
        link_available: impl Fn(&str) -> bool,
    ) -> NetlogEventPage {
        let search = query.search.as_deref().map_or_else(String::new, |search| {
            search
                .trim()
                .chars()
                .take(256)
                .collect::<String>()
                .to_ascii_lowercase()
        });
        let offset = query.offset.unwrap_or(0);
        let limit = query.limit.unwrap_or(50).clamp(1, MAX_EVENT_PAGE);
        let mut page = NetlogEventPage {
            total: 0,
            events: Vec::new(),
        };
        for event in &self.events {
            if query
                .category
                .as_deref()
                .is_some_and(|category| category != event.category)
                || query.failures_only && !event.failed
            {
                continue;
            }
            let (requests, limited) = self.requests_for(event);
            if !search.is_empty() && !self.matches(event, requests, &search, &link_available) {
                continue;
            }
            if page.total >= offset && page.events.len() < limit {
                let mut row = event.clone();
                row.requests = requests
                    .iter()
                    .map(|&index| &self.request_refs[index])
                    .filter(|request| link_available(&request.id))
                    .cloned()
                    .collect();
                row.requests_limited = limited;
                page.events.push(row);
            }
            page.total += 1;
        }
        page
    }

    pub(crate) fn raw_event(&self, index: usize) -> Option<NetlogRawEvent> {
        self.raw.get(index).and_then(Clone::clone)
    }

    pub(crate) fn requests_for(&self, event: &NetlogEvent) -> (&[usize], bool) {
        if let Some(request) = self
            .exact_requests
            .get(event.index)
            .and_then(Option::as_ref)
        {
            return (std::slice::from_ref(request), false);
        }
        event
            .source_id
            .and_then(|source| self.source_requests.get(&source))
            .map_or((&[], false), |requests| {
                (requests.entries.as_slice(), requests.limited)
            })
    }

    fn matches(
        &self,
        event: &NetlogEvent,
        requests: &[usize],
        search: &str,
        link_available: impl Fn(&str) -> bool,
    ) -> bool {
        let matches = |value: &str| value.to_ascii_lowercase().contains(search);
        [&event.event_type, &event.source_type, &event.phase]
            .into_iter()
            .any(|value| matches(value))
            || event.category.contains(search)
            || event.source_original_id.as_deref().is_some_and(matches)
            || event.source_scope.as_deref().is_some_and(matches)
            || event
                .original_record_index
                .is_some_and(|index| index.to_string().contains(search))
            || event
                .source_id
                .is_some_and(|id| id.to_string().contains(search))
            || event.index.to_string().contains(search)
            || event
                .timestamp_ms
                .is_some_and(|time| time.to_string().contains(search))
            || event
                .fields
                .iter()
                .any(|field| matches(field.label) || matches(&field.value))
            || event.dependencies.iter().any(|dependency| {
                matches(&dependency.source_type)
                    || dependency.source_id.to_string().contains(search)
            })
            || requests.iter().any(|&index| {
                let request = &self.request_refs[index];
                matches(&request.original_id) || matches(&request.id) && link_available(&request.id)
            })
    }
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
                            Some("Host" | "Address" | "Local address" | "Remote address")
                        )
                    });
                }
            }
        }
    }
}
