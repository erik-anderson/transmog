use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use transmog_core::ClientIdentity;
use transmog_session::{
    ApplicationSessionService, CatalogCursor, CatalogQuery, CatalogSubscription, SessionFilter,
    SessionSnapshot, SubscriptionEvent,
};

use crate::traffic_header_columns::{
    HeaderColumn, HeaderColumnSearch, HeaderColumnView, TrafficHeaderCell,
};
use crate::workspace::TrafficColumn;
pub(crate) mod facets;
use crate::{AppError, AutoResponseMatchView, ErrorCategory, inspector::auto_response_match};
pub use facets::{
    TrafficDimension, TrafficFacet, TrafficFacetInput, TrafficFacetOption, TrafficFacetPage,
    TrafficFilterGroup, TrafficFilterValue, TrafficSelectionMode,
};
pub(crate) use facets::{facet_counts, unrestricted_query};

/// Direction of a retained-traffic metadata sort.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SortDirection {
    /// Lower values first.
    Ascending,
    /// Higher values first.
    Descending,
}

/// Sort applied across retained metadata before paging.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionSort {
    /// Metadata field.
    pub column: TrafficColumn,
    /// Sort direction.
    pub direction: SortDirection,
}

/// Supported deterministic column filter operation.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FilterOperator {
    /// Case-insensitive substring.
    Contains,
    /// Exact value.
    Equals,
    /// Inclusive numeric lower bound.
    Minimum,
    /// Inclusive numeric upper bound.
    Maximum,
}

/// One bounded column filter.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionColumnFilter {
    /// Metadata field.
    pub column: TrafficColumn,
    /// Comparison operation.
    pub operator: FilterOperator,
    /// Text or base-ten integer.
    pub value: String,
}

const MAX_CURSOR_TOKENS: usize = 256;
const DEFAULT_PAGE_SIZE: usize = 100;
const MAX_FILTER_CHARS: usize = 255;

#[derive(Default)]
pub(crate) struct CursorRegistry {
    tokens: VecDeque<(String, CatalogCursor)>,
}

impl CursorRegistry {
    fn insert(&mut self, cursor: CatalogCursor) -> Result<String, AppError> {
        let mut bytes = [0_u8; 18];
        getrandom::fill(&mut bytes).map_err(|_| {
            AppError::new(ErrorCategory::Internal, "cursor generation failed", true)
        })?;
        let token = URL_SAFE_NO_PAD.encode(bytes);
        if self.tokens.len() == MAX_CURSOR_TOKENS {
            self.tokens.pop_front();
        }
        self.tokens.push_back((token.clone(), cursor));
        Ok(token)
    }

    fn resolve(&self, token: &str) -> Option<CatalogCursor> {
        self.tokens
            .iter()
            .find_map(|(candidate, cursor)| (candidate == token).then_some(*cursor))
    }
}

/// Bounded session query accepted from presentation layers.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionQueryInput {
    /// Optional original-source incident time/host restriction, applied before paging.
    #[serde(default)]
    pub incident_window: Option<crate::incidents::IncidentWindow>,
    /// Opaque completed content-search snapshot handle.
    #[serde(default)]
    pub search_result_id: Option<String>,
    /// Opaque continuation token returned by the prior page.
    pub cursor: Option<String>,
    /// Return the newest matching bounded window without pagination.
    /// Sorted views return the trailing window of their chosen display order.
    #[serde(default)]
    pub latest: bool,
    /// Requested page length; the session layer applies its configured cap.
    pub limit: Option<usize>,
    /// Optional terminal-state filter.
    pub terminal: Option<bool>,
    /// Optional ASCII-case-insensitive method filter.
    pub method: Option<String>,
    /// Optional ASCII-case-insensitive host filter.
    pub host: Option<String>,
    /// Global metadata substring search.
    #[serde(default)]
    pub search: Option<String>,
    /// Omit script-authored annotation text from metadata matching for restricted readers.
    #[serde(default)]
    pub exclude_script_annotations: bool,
    /// Column filters, combined with AND.
    #[serde(default)]
    pub filters: Vec<SessionColumnFilter>,
    /// Exact alternatives OR within each dimension, AND across dimensions and constraints.
    #[serde(default)]
    pub filter_groups: Vec<TrafficFilterGroup>,
    /// Header-only extension classifications, evaluated only when explicitly filtered.
    #[serde(default)]
    pub extension_filters: Vec<crate::ClassificationFilter>,
    /// Optional literal search restricted to one request or response header.
    #[serde(default)]
    pub header_search: Option<HeaderColumnSearch>,
    /// Header cells to include in bounded desktop row windows.
    #[serde(default)]
    pub header_columns: Vec<HeaderColumn>,
    /// Header columns whose repeated values are highlighted in this desktop view.
    #[serde(default)]
    pub header_highlights: Vec<HeaderColumn>,
    /// Original client fetch destinations, combined with OR within this group.
    #[serde(default)]
    pub fetch_destinations: Vec<String>,
    /// Sort all retained matching traffic before returning a bounded page.
    #[serde(default)]
    pub sort: Option<SessionSort>,
    /// Offset into the sorted matching read model.
    #[serde(default)]
    pub offset: Option<usize>,
    /// Reveal the bounded page containing this retained exchange after sorting.
    #[serde(default)]
    pub focus_id: Option<String>,
}

/// One bounded row in the live-session browser.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(
    clippy::struct_excessive_bools,
    reason = "row states describe independent observations"
)]
pub struct SessionSummary {
    /// Requested bounded header values. Empty for consumers that did not ask for columns.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub header_cells: Vec<TrafficHeaderCell>,
    /// Script annotation metadata used for whole-catalog filtering, omitted from row payloads.
    #[serde(skip)]
    pub script_search: Vec<String>,
    /// Exact workspace admission number, transported as decimal text.
    pub request_number: String,
    /// Last catalog observation sequence, transported exactly as decimal text.
    pub sequence: String,
    /// Opaque display identifier for subsequent detail queries.
    pub id: String,
    /// Best-effort caller identity captured when the connection opened.
    pub caller: ClientIdentityView,
    /// Last observed request method.
    pub method: String,
    /// Original method received by the proxy, when retained.
    pub client_method: Option<String>,
    /// Recorded CONNECT tunnel that bypassed the HTTP interception chain.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub opaque_connect: bool,
    /// Original target host.
    pub host: String,
    /// Original path and query.
    pub path: String,
    /// Client-facing HTTP protocol, unavailable when upstream setup failed before HTTP.
    pub protocol: String,
    /// Observed application stream protocol, independent of the HTTP handshake.
    pub stream_protocol: Option<transmog_core::stream::StreamProtocol>,
    /// Last response status, if observed.
    pub status: Option<u16>,
    /// Browser cache supplied a response with no recorded status.
    pub browser_cached: bool,
    /// Display duration: stream lifetime for WS/SSE; HTTP duration otherwise.
    pub duration_ms: Option<u64>,
    /// Original HTTP exchange duration, independent of stream lifetime.
    pub http_duration_ms: Option<u64>,
    /// Request headers to upstream response headers, when measured (SSE latency).
    pub response_headers_ms: Option<u64>,
    /// Reliable stream timing and explicit evidence boundaries.
    pub stream_lifetime: Option<crate::streams::StreamLifetime>,
    /// Original saved trace namespace, when this row was imported.
    pub trace_id: Option<String>,
    /// Request body bytes observed at all explicit boundaries.
    pub request_bytes: u64,
    /// Response body bytes observed at all explicit boundaries.
    pub response_bytes: u64,
    /// Decoded client stream-message bytes; None for ordinary HTTP.
    pub stream_sent: Option<u64>,
    /// Decoded server stream-message bytes; None for ordinary HTTP.
    pub stream_received: Option<u64>,
    /// Stable terminal category.
    pub terminal: &'static str,
    /// Whether this exchange has visible sequence loss.
    pub loss: bool,
    /// Whether native capture is active for this page.
    pub capturing: bool,
    /// Winning local autoresponse, when the origin was bypassed.
    pub auto_response: Option<AutoResponseMatchView>,
    /// Original request target, shortened only for oversized desktop rows.
    pub url: String,
    /// The desktop row shows a preview. Use the request for the complete URL.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub url_truncated: bool,
    /// Start timestamp in Unix milliseconds.
    pub started_at: u64,
    /// Client-facing response content type, without parameters.
    pub content_type: Option<String>,
    /// Original client fetch metadata identifies a top-level document navigation.
    pub top_level_navigation: bool,
    /// Original client Sec-Fetch-Dest value, when unambiguous and recorded.
    pub fetch_destination: Option<String>,
}

impl SessionSummary {
    /// Bounds the imported fields repeated across a desktop Traffic page after
    /// filtering and sorting. Keep the full request in the catalog for inspection.
    pub fn prepare_desktop_rows(rows: &mut [Self]) {
        const PREVIEW_BYTES: usize = 64 * 1024;
        fn shorten(text: &mut String) -> bool {
            if text.len() <= PREVIEW_BYTES {
                return false;
            }
            text.truncate(text.floor_char_boundary(PREVIEW_BYTES));
            text.push('…');
            true
        }
        for row in rows.iter_mut().filter(|row| row.trace_id.is_some()) {
            row.url_truncated |= shorten(&mut row.url);
            shorten(&mut row.path);
            shorten(&mut row.method);
            if row
                .client_method
                .as_ref()
                .is_some_and(|method| method.len() > PREVIEW_BYTES)
            {
                row.client_method = None;
            }
            if let Some(content_type) = &mut row.content_type {
                shorten(content_type);
            }
        }
    }
}

/// Presentation-safe caller identity for one downstream connection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientIdentityView {
    /// `local-process`, `local-unknown`, or `remote`.
    pub kind: &'static str,
    /// Executable file name when available.
    pub process_name: Option<String>,
    /// Process identifier when the socket owner was resolved.
    pub process_id: Option<u32>,
}

pub(crate) fn client_identity_view(identity: &ClientIdentity) -> ClientIdentityView {
    match identity {
        ClientIdentity::LocalProcess { pid, name } => ClientIdentityView {
            kind: "local-process",
            process_name: name.clone(),
            process_id: Some(*pid),
        },
        ClientIdentity::LocalUnknown => ClientIdentityView {
            kind: "local-unknown",
            process_name: None,
            process_id: None,
        },
        ClientIdentity::Remote => ClientIdentityView {
            kind: "remote",
            process_name: None,
            process_id: None,
        },
    }
}

/// Authoritative page plus visible global pressure counters.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPage {
    /// Bounded rows.
    pub sessions: Vec<SessionSummary>,
    /// Opaque token for the next page.
    pub next_cursor: Option<String>,
    /// Total catalog evictions observed.
    pub evicted: u64,
    /// Total observer sequence gaps observed.
    pub sequence_gaps: u64,
    /// Total refresh-hint lag observed.
    pub subscriber_lag: u64,
    /// Matching retained rows before pagination.
    pub total_matched: usize,
    /// Total retained metadata rows.
    pub retained_count: usize,
    /// Effective offset when revealing a particular exchange.
    pub focus_offset: Option<usize>,
}

/// Ordered metadata snapshot for a continuous virtual traffic list.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficView {
    /// Window-local handle used to read bounded row windows.
    pub id: String,
    /// Every matching entry in display order, independent of rendered rows.
    pub ids: Vec<String>,
    /// Initial bounded metadata window and catalog counters.
    pub page: SessionPage,
}

// Keep each desktop IPC response independent of the capture size. The
// immutable snapshot still holds the entire ordering for subsequent pages.
const DESKTOP_ID_PAGE: usize = 65_536;

impl TrafficView {
    /// Prepare the initial ID page and visible summaries for desktop transport.
    /// The total number of IDs is available in `page.total_matched`.
    pub fn prepare_desktop_page(&mut self) {
        self.ids.truncate(DESKTOP_ID_PAGE);
        SessionSummary::prepare_desktop_rows(&mut self.page.sessions);
    }
}

/// Compact request interval for a shared traffic timeline; contains no body data.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficTimelineRow {
    /// Stable workspace exchange identity.
    pub id: String,
    /// Exact workspace admission number.
    pub request_number: String,
    /// Recorded request method.
    pub method: String,
    /// Display target, shortened to at most 2048 characters plus an ellipsis.
    pub url: String,
    /// Original source namespace, or absent for live traffic.
    pub trace_id: Option<String>,
    /// Recorded request-header anchor, or original source start, in Unix milliseconds.
    pub start_millis: Option<u64>,
    /// Measured or source-recorded duration; active native traffic uses elapsed time so far.
    pub duration_micros: Option<u64>,
    /// Upstream response-header offset from the same request anchor, when measured.
    pub response_micros: Option<u64>,
    /// Human-readable measurement boundary or reason timing is unavailable.
    pub basis: &'static str,
    /// Completion state, independent of timing availability.
    pub terminal: &'static str,
}

#[derive(Default)]
pub(crate) struct TrafficViews {
    next: u64,
    views: std::collections::HashMap<String, Arc<TrafficViewSnapshot>>,
}

struct TrafficViewSnapshot {
    ids: Vec<String>,
    headers: HeaderColumnView,
}

impl TrafficViews {
    fn insert(&mut self, ids: Vec<String>, headers: HeaderColumnView) -> Result<String, AppError> {
        // The desktop owns a displayed view, a pending update and transient searches.
        // Explicit release keeps old snapshots alive only while they are in use.
        if self.views.len() >= 8 {
            return Err(AppError::new(
                ErrorCategory::Limit,
                "Too many traffic views are open",
                true,
            ));
        }
        self.next = self.next.wrapping_add(1);
        let id = format!("traffic-{:x}", self.next);
        self.views
            .insert(id.clone(), Arc::new(TrafficViewSnapshot { ids, headers }));
        Ok(id)
    }

    pub(crate) fn release(&mut self, id: &str) {
        self.views.remove(id);
    }

    fn get(&self, id: &str) -> Result<Arc<TrafficViewSnapshot>, AppError> {
        self.views.get(id).cloned().ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Traffic view is no longer available",
                true,
            )
        })
    }

    pub(crate) fn clear(&mut self) {
        self.views.clear();
    }
}

/// Small lossy signal that tells presentation layers to query again.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHint {
    /// Last exchange identity seen in a coalesced batch, if any.
    pub exchange_id: Option<String>,
    /// Last observer sequence seen in a coalesced batch.
    pub sequence: u64,
    /// Whether the receiver fell behind and must perform a complete refresh.
    pub lagged: bool,
}

/// Counted bounded session update subscription.
pub struct SessionUpdateSubscription {
    inner: CatalogSubscription,
}

impl SessionUpdateSubscription {
    /// Waits for one delta hint or visible lag marker.
    ///
    /// # Errors
    /// Returns a bounded unavailable error when the catalog closes.
    pub async fn recv(&mut self) -> Result<SessionHint, AppError> {
        match self
            .inner
            .recv()
            .await
            .map_err(|error| AppError::new(ErrorCategory::Unavailable, error.to_string(), true))?
        {
            SubscriptionEvent::Delta(delta) => Ok(SessionHint {
                exchange_id: Some(format!("{:032x}", delta.exchange_id.0)),
                sequence: delta.sequence,
                lagged: false,
            }),
            SubscriptionEvent::Lagged(count) => Ok(SessionHint {
                exchange_id: None,
                sequence: count,
                lagged: true,
            }),
        }
    }
}

#[cfg(test)]
pub(crate) fn query_sessions(
    service: &ApplicationSessionService,
    registry: &Arc<Mutex<CursorRegistry>>,
    input: SessionQueryInput,
) -> Result<SessionPage, AppError> {
    query_sessions_with_traces(
        service,
        registry,
        input,
        &crate::traces::TraceRegistry::default(),
        None,
    )
}

pub(crate) fn query_sessions_with_traces(
    service: &ApplicationSessionService,
    registry: &Arc<Mutex<CursorRegistry>>,
    input: SessionQueryInput,
    traces: &crate::traces::TraceRegistry,
    matching: Option<&std::collections::HashSet<String>>,
) -> Result<SessionPage, AppError> {
    validate_filter(input.method.as_deref())?;
    validate_filter(input.host.as_deref())?;
    validate_fetch_destinations(&input.fetch_destinations)?;
    if input.sort.is_some()
        || input.search.is_some()
        || input.header_search.is_some()
        || !input.filters.is_empty()
        || !input.filter_groups.is_empty()
        || !input.fetch_destinations.is_empty()
        || input.offset.is_some()
        || input.focus_id.is_some()
        || matching.is_some()
    {
        return query_sorted(service, &input, traces, matching);
    }
    if input.latest && input.cursor.is_some() {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "latest session queries do not accept a cursor",
            false,
        ));
    }
    let after = if let Some(token) = input.cursor.as_deref() {
        Some(
            registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .resolve(token)
                .ok_or_else(|| {
                    AppError::new(
                        ErrorCategory::InvalidInput,
                        "session cursor is invalid or expired",
                        false,
                    )
                })?,
        )
    } else {
        None
    };
    let limit = input.limit.unwrap_or(DEFAULT_PAGE_SIZE);
    let limit = NonZeroUsize::new(limit).ok_or_else(|| {
        AppError::new(
            ErrorCategory::InvalidInput,
            "page size must be nonzero",
            false,
        )
    })?;
    let query = CatalogQuery {
        after,
        limit: Some(limit),
        filter: SessionFilter {
            terminal: input.terminal,
            method: input.method,
            host: input.host,
        },
    };
    let page = if input.latest {
        service.catalog().query_latest(&query)
    } else {
        service.catalog().query(&query)
    };
    let capturing = matches!(
        service.capture().status(),
        transmog_session::CaptureStatus::Active { .. }
    );
    let now = SystemTime::now();
    let sessions: Vec<_> = page
        .sessions
        .iter()
        .map(|snapshot| summarize_with_trace(snapshot, now, capturing, traces))
        .collect();
    let next_cursor = page
        .next
        .map(|cursor| {
            registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(cursor)
        })
        .transpose()?;
    let counters = service.catalog().counters();
    Ok(SessionPage {
        total_matched: sessions.len(),
        retained_count: sessions.len(),
        focus_offset: None,
        sessions,
        next_cursor,
        evicted: counters.evicted,
        sequence_gaps: counters.sequence_gaps,
        subscriber_lag: counters.subscriber_lag,
    })
}

pub(crate) fn subscribe(
    service: &ApplicationSessionService,
) -> Result<SessionUpdateSubscription, AppError> {
    Ok(SessionUpdateSubscription {
        inner: service
            .catalog()
            .subscribe()
            .map_err(|error| AppError::new(ErrorCategory::Limit, error.to_string(), true))?,
    })
}

fn client_body_bytes(snapshot: &SessionSnapshot) -> (u64, u64) {
    use transmog_core::observe::ExchangeBoundary;
    snapshot.bodies.iter().fold(
        (0_u64, 0_u64),
        |(request_total, response_total), body| match body.boundary {
            ExchangeBoundary::ClientRequest => (
                request_total.saturating_add(body.observed_bytes),
                response_total,
            ),
            ExchangeBoundary::ClientResponse => (
                request_total,
                response_total.saturating_add(body.observed_bytes),
            ),
            ExchangeBoundary::UpstreamRequest | ExchangeBoundary::UpstreamResponse => {
                (request_total, response_total)
            }
        },
    )
}

fn summarize(snapshot: &SessionSnapshot, now: SystemTime, capturing: bool) -> SessionSummary {
    let (fetch_destination, top_level_navigation) = fetch_context(snapshot);
    let target = snapshot.metadata.original_target.as_target();
    let request = snapshot.request_heads.last().map(|head| &head.head);
    let client_request = snapshot
        .request_heads
        .iter()
        .find(|head| head.boundary == transmog_core::observe::ExchangeBoundary::ClientRequest)
        .map(|head| &head.head);
    let duration_ms = http_duration(snapshot, now);
    let (request_bytes, response_bytes) = client_body_bytes(snapshot);
    let terminal = snapshot.state();
    let http_duration_ms = duration_ms;
    let stream_lifetime = crate::streams::StreamLifetime::from_snapshot(snapshot);
    let duration_ms = stream_lifetime
        .as_ref()
        .map_or(http_duration_ms, |stream| stream.duration_ms);
    let response_headers_ms = response_header_duration(snapshot);
    SessionSummary {
        header_cells: Vec::new(),
        script_search: snapshot
            .hook_effects
            .iter()
            .filter_map(|e| match &e.action {
                transmog_core::intercept::HookEffectAction::ScriptReport(report) => Some(report),
                _ => None,
            })
            .flat_map(|r| r.annotations.iter())
            .flat_map(|a| std::iter::once(a.note.clone()).chain(a.tags.clone()))
            .collect(),
        request_number: snapshot.request_number.to_string(),
        sequence: snapshot.last_sequence.to_string(),
        top_level_navigation,
        fetch_destination,
        trace_id: None,
        url: crate::request_actions::target_url(target),
        url_truncated: false,
        started_at: u64::try_from(
            snapshot
                .metadata
                .started_at
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX),
        content_type: response_content_type(snapshot),
        stream_protocol: snapshot.stream.as_ref().map(|stream| stream.protocol),
        id: format!("{:032x}", snapshot.exchange_id.0),
        caller: client_identity_view(&snapshot.metadata.client_identity),
        method: request.map_or_else(|| "—".to_owned(), |head| head.method.clone()),
        client_method: client_request.map(|head| head.method.clone()),
        opaque_connect: is_opaque_connect(
            snapshot,
            client_request.is_some_and(|head| head.method == "CONNECT"),
            None,
        ),
        host: target.host.clone(),
        path: target.query.as_ref().map_or_else(
            || target.path.clone(),
            |query| format!("{}?{query}", target.path),
        ),
        protocol: traffic_protocol(snapshot),
        browser_cached: snapshot.browser_cached(),
        status: snapshot.response_heads.last().map(|head| head.head.status),
        duration_ms,
        http_duration_ms,
        response_headers_ms,
        stream_lifetime,
        request_bytes,
        response_bytes,
        stream_sent: snapshot
            .stream
            .as_ref()
            .filter(|_| snapshot.stream_history.client_bytes_known)
            .map(|_| snapshot.stream_history.client_bytes),
        stream_received: snapshot
            .stream
            .as_ref()
            .filter(|_| snapshot.stream_history.server_bytes_known)
            .map(|_| snapshot.stream_history.server_bytes),
        terminal,
        loss: snapshot.sequence_loss > 0,
        capturing: capturing && !snapshot.imported,
        auto_response: auto_response_match(snapshot),
    }
}

pub(crate) fn is_opaque_connect(
    snapshot: &SessionSnapshot,
    client_connect: bool,
    recorded_blind: Option<bool>,
) -> bool {
    if !client_connect {
        return false;
    }
    if snapshot
        .route_selection
        .as_ref()
        .is_some_and(|(policy, _)| {
            matches!(policy.as_ref(), "connect-tunnel" | "process-bypass-tunnel")
        })
    {
        return true;
    }
    // Imported traces can retain the tunnel's transport without a route policy.
    snapshot.imported
        && !snapshot.metadata.websocket_requested
        && recorded_blind.unwrap_or_else(|| {
            !snapshot.performance.transports.iter().any(|transport| {
                transport.leg == "client"
                    && (transport.tls_version.is_some() || transport.tls.is_some())
            })
        })
        && snapshot.performance.transports.iter().any(|transport| {
            transport.leg == "upstream"
                && matches!(
                    transport.outcome,
                    transmog_core::performance::TransportOutcome::Connected
                        | transmog_core::performance::TransportOutcome::Unavailable
                )
                && transport
                    .tunnel_destination
                    .as_ref()
                    .is_some_and(|destination| !destination.is_empty())
                && transport.tls_version.is_none()
                && transport.tls.is_none()
        })
}

pub(crate) fn http_duration(snapshot: &SessionSnapshot, now: SystemTime) -> Option<u64> {
    let end = snapshot
        .terminal_at
        .or_else(|| (!snapshot.imported && snapshot.terminal.is_none()).then_some(now));
    let duration_ms = end
        .filter(|_| snapshot.metadata.started_at != SystemTime::UNIX_EPOCH)
        .and_then(|end| end.duration_since(snapshot.metadata.started_at).ok())
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
    snapshot
        .performance
        .elapsed_micros()
        .map(|micros| micros / 1_000)
        .or(duration_ms)
}

pub(crate) fn response_header_duration(snapshot: &SessionSnapshot) -> Option<u64> {
    use transmog_core::performance::Milestone;
    let points = &snapshot.performance.points;
    let start = points
        .iter()
        .find(|point| point.milestone == Milestone::RequestHeaders)?;
    let end = points
        .iter()
        .find(|point| point.milestone == Milestone::ResponseHeaders)?;
    u64::try_from(end.offset_micros.checked_sub(start.offset_micros)?)
        .ok()
        .map(|micros| micros / 1000)
}

fn traffic_protocol(snapshot: &SessionSnapshot) -> String {
    use transmog_core::performance::TransportOutcome;

    if crate::composer_response::is_prepared_request(snapshot) {
        return "Unavailable".into();
    }
    let upstream_http_observed = snapshot.performance.protocols.iter().any(|item| {
        matches!(
            item.boundary.as_str(),
            "upstream-request" | "upstream-response"
        )
    }) || snapshot
        .response_heads
        .iter()
        .any(|head| head.boundary == transmog_core::observe::ExchangeBoundary::UpstreamResponse);
    let setup_failed = snapshot.performance.transports.iter().any(|transport| {
        transport.leg == "upstream"
            && matches!(
                transport.outcome,
                TransportOutcome::DnsFailed
                    | TransportOutcome::TcpFailed
                    | TransportOutcome::TlsFailed
                    | TransportOutcome::PolicyRejected
            )
    });
    // A client's HTTP version does not establish an upstream HTTP exchange.
    // Retain actual HTTP evidence if another connection attempt succeeded.
    if setup_failed && !upstream_http_observed {
        return "Unavailable".into();
    }
    crate::inspector::message_protocol(
        &snapshot.performance,
        "client-request",
        snapshot.metadata.ingress_version,
    )
}

fn response_content_type(snapshot: &SessionSnapshot) -> Option<String> {
    snapshot
        .response_heads
        .iter()
        .rev()
        .find(|head| head.boundary == transmog_core::observe::ExchangeBoundary::ClientResponse)
        .or_else(|| snapshot.response_heads.last())
        .and_then(|head| head.head.headers.values("content-type").next())
        .and_then(|value| std::str::from_utf8(value).ok())
        .map(|mime| {
            mime.split(';')
                .next()
                .unwrap_or(mime)
                .trim()
                .to_ascii_lowercase()
        })
}

fn fetch_context(snapshot: &SessionSnapshot) -> (Option<String>, bool) {
    let Some(request) = snapshot
        .request_heads
        .iter()
        .find(|head| head.boundary == transmog_core::observe::ExchangeBoundary::ClientRequest)
    else {
        return (None, false);
    };
    let headers = &request.head.headers;
    let destination = single_header(headers, "sec-fetch-dest")
        .and_then(|value| std::str::from_utf8(value).ok())
        .filter(|value| !value.is_empty() && value.len() <= 64)
        .map(str::to_owned);
    let navigation = destination.as_deref() == Some("document")
        && (!headers.iter().any(|field| field.name_eq("sec-fetch-mode"))
            || single_header(headers, "sec-fetch-mode") == Some(b"navigate"));
    (destination, navigation)
}

fn single_header<'a>(headers: &'a transmog_core::HeaderBlock, name: &str) -> Option<&'a [u8]> {
    let mut fields = headers.iter().filter(|field| field.name_eq(name));
    let field = fields.next()?;
    (!field.is_redacted() && fields.next().is_none()).then(|| field.value().trim_ascii())
}

fn validate_fetch_destinations(values: &[String]) -> Result<(), AppError> {
    if values.len() > 24
        || values
            .iter()
            .any(|value| !facets::known_fetch_destination(value))
    {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "Choose supported fetch destinations, with at most 24 selections",
            false,
        ));
    }
    Ok(())
}

fn numeric_value(row: &SessionSummary, column: TrafficColumn) -> Option<u64> {
    match column {
        TrafficColumn::RequestNumber => row.request_number.parse().ok(),
        TrafficColumn::Status => row.status.map(u64::from),
        TrafficColumn::Pid => row.caller.process_id.map(u64::from),
        TrafficColumn::Duration => row.duration_ms,
        TrafficColumn::HttpDuration => row.http_duration_ms,
        TrafficColumn::ResponseBytes => Some(row.response_bytes),
        TrafficColumn::RequestBytes => Some(row.request_bytes),
        TrafficColumn::StartedAt => (row.started_at > 0).then_some(row.started_at),
        TrafficColumn::StreamSent => row.stream_sent,
        TrafficColumn::StreamReceived => row.stream_received,
        _ => None,
    }
}

pub(crate) fn numeric_column(column: TrafficColumn) -> bool {
    matches!(
        column,
        TrafficColumn::RequestNumber
            | TrafficColumn::Status
            | TrafficColumn::Pid
            | TrafficColumn::Duration
            | TrafficColumn::HttpDuration
            | TrafficColumn::ResponseBytes
            | TrafficColumn::RequestBytes
            | TrafficColumn::StartedAt
            | TrafficColumn::StreamSent
            | TrafficColumn::StreamReceived
    )
}

fn text_value(row: &SessionSummary, column: TrafficColumn) -> String {
    match column {
        TrafficColumn::Method => row.method.clone(),
        TrafficColumn::Process => row
            .caller
            .process_name
            .clone()
            .unwrap_or_else(|| row.caller.kind.to_owned()),
        TrafficColumn::Host => row.host.clone(),
        TrafficColumn::Path => row.path.clone(),
        TrafficColumn::Url => row.url.clone(),
        TrafficColumn::Protocol => row.protocol.clone(),
        TrafficColumn::State => row.terminal.to_owned(),
        TrafficColumn::ContentType => row.content_type.clone().unwrap_or_default(),
        numeric => numeric_value(row, numeric).map_or_else(String::new, |value| value.to_string()),
    }
}

pub(crate) fn summarize_with_trace(
    snapshot: &SessionSnapshot,
    now: SystemTime,
    capturing: bool,
    traces: &crate::traces::TraceRegistry,
) -> SessionSummary {
    let mut row = summarize(snapshot, now, capturing);
    if let Some(entry) = traces.entry(&row.id) {
        if let Some(blind) = entry
            .saz_source
            .as_ref()
            .and_then(|source| source.blind_connect)
        {
            row.opaque_connect = is_opaque_connect(
                snapshot,
                row.client_method.as_deref() == Some("CONNECT"),
                Some(blind),
            );
        }
        traces.apply_exporter(&entry.trace_id, &mut row.caller);
        row.trace_id = Some(entry.trace_id);
        if !entry.protocol_known {
            row.protocol = "Unavailable".into();
        }
        if !entry.target_known {
            row.url = "Unavailable".into();
        }
        if entry.request_head_gaps.method {
            row.method = "—".into();
            row.client_method = None;
        }
    }
    row
}

fn query_sorted(
    service: &ApplicationSessionService,
    input: &SessionQueryInput,
    traces: &crate::traces::TraceRegistry,
    matching: Option<&std::collections::HashSet<String>>,
) -> Result<SessionPage, AppError> {
    let (rows, retained_count) = ordered_rows(service, input, traces, matching)?;
    let limit = input
        .limit
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .min(service.catalog().page_size_limit());
    page_from_rows(service, input, rows, retained_count, limit)
}

fn ordered_rows(
    service: &ApplicationSessionService,
    input: &SessionQueryInput,
    traces: &crate::traces::TraceRegistry,
    matching: Option<&std::collections::HashSet<String>>,
) -> Result<(Vec<SessionSummary>, usize), AppError> {
    validate_filter(input.method.as_deref())?;
    validate_filter(input.host.as_deref())?;
    validate_fetch_destinations(&input.fetch_destinations)?;
    if input.cursor.is_some() || input.filters.len() > 14 {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "sorted traffic queries require a bounded offset and at most 14 filters",
            false,
        ));
    }
    validate_search(input.search.as_deref())?;
    if let Some(search) = &input.header_search {
        search.validate()?;
    }
    let groups = facets::prepare_groups(&input.filter_groups)?;
    let filters = input
        .filters
        .iter()
        .map(PreparedFilter::new)
        .collect::<Result<Vec<_>, _>>()?;
    let search = input.search.as_ref().map(|value| value.to_lowercase());
    let capturing = matches!(
        service.capture().status(),
        transmog_session::CaptureStatus::Active { .. }
    );
    let now = SystemTime::now();
    let rows = service
        .catalog()
        .retained_metadata()
        .into_iter()
        .map(|snapshot| summarize_with_trace(&snapshot, now, capturing, traces))
        .collect::<Vec<_>>();
    let retained_count = rows.len();
    let mut rows: Vec<_> = rows
        .into_iter()
        .filter(|row| {
            matches_query_row(row, input, matching, search.as_deref(), &filters)
                && groups.iter().all(|group| group.matches(row))
        })
        .collect();
    if let Some(search) = &input.header_search {
        rows = crate::traffic_header_columns::search_rows(service, search, rows)?;
    }
    if let Some(sort) = &input.sort {
        sort_rows(&mut rows, sort);
    }
    Ok((rows, retained_count))
}

fn page_from_rows(
    service: &ApplicationSessionService,
    input: &SessionQueryInput,
    rows: Vec<SessionSummary>,
    retained_count: usize,
    limit: usize,
) -> Result<SessionPage, AppError> {
    if limit == 0 {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "page size must be nonzero",
            false,
        ));
    }
    let total_matched = rows.len();
    let (offset, focus_offset) = page_offset(input, total_matched, limit, |id| {
        rows.iter().position(|row| row.id == id)
    })?;
    let counters = service.catalog().counters();
    Ok(SessionPage {
        sessions: rows.into_iter().skip(offset).take(limit).collect(),
        next_cursor: None,
        evicted: counters.evicted,
        sequence_gaps: counters.sequence_gaps,
        subscriber_lag: counters.subscriber_lag,
        total_matched,
        retained_count,
        focus_offset,
    })
}

fn page_offset(
    input: &SessionQueryInput,
    total: usize,
    limit: usize,
    find: impl FnOnce(&str) -> Option<usize>,
) -> Result<(usize, Option<usize>), AppError> {
    let focus_offset = input
        .focus_id
        .as_ref()
        .map(|id| {
            find(id).map(|index| index / limit * limit).ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "This request is no longer in the matching retained traffic.",
                    false,
                )
            })
        })
        .transpose()?;
    let offset = focus_offset.unwrap_or_else(|| {
        if input.latest {
            total.saturating_sub(limit)
        } else {
            input.offset.unwrap_or(0)
        }
    });
    Ok((offset, focus_offset))
}

fn request_order_only(input: &SessionQueryInput) -> bool {
    input.cursor.is_none()
        && input.incident_window.is_none()
        && input.search_result_id.is_none()
        && input.terminal.is_none()
        && input.method.is_none()
        && input.host.is_none()
        && input.search.as_deref().is_none_or(str::is_empty)
        && input.header_search.is_none()
        && input.filters.is_empty()
        && input.filter_groups.is_empty()
        && input.extension_filters.is_empty()
        && input.fetch_destinations.is_empty()
        && input
            .sort
            .as_ref()
            .is_none_or(|sort| sort.column == TrafficColumn::RequestNumber)
}

fn request_order_page(
    service: &ApplicationSessionService,
    input: &SessionQueryInput,
    traces: &crate::traces::TraceRegistry,
) -> Result<(Vec<String>, SessionPage), AppError> {
    let mut ids = service
        .catalog()
        .ordered_visible_ids()
        .into_iter()
        .map(|id| format!("{:032x}", id.0))
        .collect::<Vec<_>>();
    if input
        .sort
        .as_ref()
        .is_some_and(|sort| sort.direction == SortDirection::Descending)
    {
        ids.reverse();
    }
    let (offset, focus_offset) = page_offset(input, ids.len(), 100, |id| {
        ids.iter().position(|candidate| candidate == id)
    })?;
    let now = SystemTime::now();
    let capturing = matches!(
        service.capture().status(),
        transmog_session::CaptureStatus::Active { .. }
    );
    let counters = service.catalog().counters();
    let page = SessionPage {
        sessions: ids
            .iter()
            .skip(offset)
            .take(100)
            .filter_map(|id| {
                service
                    .catalog()
                    .get_metadata(crate::response_assets::parse_exchange_id(id).ok()?)
                    .map(|snapshot| summarize_with_trace(&snapshot, now, capturing, traces))
            })
            .collect(),
        next_cursor: None,
        evicted: counters.evicted,
        sequence_gaps: counters.sequence_gaps,
        subscriber_lag: counters.subscriber_lag,
        total_matched: ids.len(),
        retained_count: ids.len(),
        focus_offset,
    };
    Ok((ids, page))
}

pub(crate) fn traffic_view(
    service: &ApplicationSessionService,
    views: &Mutex<TrafficViews>,
    input: &SessionQueryInput,
    traces: &crate::traces::TraceRegistry,
    matching: Option<&std::collections::HashSet<String>>,
) -> Result<TrafficView, AppError> {
    let (ids, mut page) = if matching.is_none() && request_order_only(input) {
        request_order_page(service, input, traces)?
    } else {
        let (rows, retained) = ordered_rows(service, input, traces, matching)?;
        let ids = rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
        let page = page_from_rows(service, input, rows, retained, 100)?;
        (ids, page)
    };
    let headers = HeaderColumnView::new(service, input, &ids)?;
    if !input.header_columns.is_empty() {
        for row in &mut page.sessions {
            let exchange = crate::response_assets::parse_exchange_id(&row.id)?;
            service
                .catalog()
                .with_heads(exchange, |heads| headers.project(row, &heads));
        }
    }
    let id = views
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(ids.clone(), headers)?;
    Ok(TrafficView { id, ids, page })
}

pub(crate) fn traffic_ids(
    views: &Mutex<TrafficViews>,
    id: &str,
    offset: usize,
) -> Result<Vec<String>, AppError> {
    let view = views
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(id)?;
    Ok(view
        .ids
        .iter()
        .skip(offset)
        .take(DESKTOP_ID_PAGE)
        .cloned()
        .collect())
}

pub(crate) fn traffic_rows(
    service: &ApplicationSessionService,
    views: &Mutex<TrafficViews>,
    id: &str,
    offset: usize,
    limit: usize,
    traces: &crate::traces::TraceRegistry,
) -> Result<Vec<SessionSummary>, AppError> {
    if limit == 0 || limit > 512 {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "Request between 1 and 512 traffic rows",
            false,
        ));
    }
    let view = views
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(id)?;
    let now = SystemTime::now();
    let capturing = matches!(
        service.capture().status(),
        transmog_session::CaptureStatus::Active { .. }
    );
    Ok(view
        .ids
        .iter()
        .skip(offset)
        .take(limit)
        .filter_map(|id| {
            let exchange = crate::response_assets::parse_exchange_id(id).ok()?;
            service.catalog().get_metadata(exchange).map(|snapshot| {
                let mut row = summarize_with_trace(&snapshot, now, capturing, traces);
                view.headers
                    .project(&mut row, &transmog_session::SessionHeads::from(&snapshot));
                row
            })
        })
        .collect())
}

pub(crate) fn traffic_timeline_rows(
    service: &ApplicationSessionService,
    views: &Mutex<TrafficViews>,
    id: &str,
    offset: usize,
    limit: usize,
    traces: &crate::traces::TraceRegistry,
) -> Result<Vec<TrafficTimelineRow>, AppError> {
    if limit == 0 || limit > 2048 {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "Request between 1 and 2048 timeline rows",
            false,
        ));
    }
    let view = views
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(id)?;
    let now = SystemTime::now();
    Ok(view
        .ids
        .iter()
        .skip(offset)
        .take(limit)
        .filter_map(|id| {
            let exchange = crate::response_assets::parse_exchange_id(id).ok()?;
            service
                .catalog()
                .get_metadata(exchange)
                .map(|snapshot| timeline_row(&snapshot, now, traces))
        })
        .collect())
}

pub(crate) fn timeline_row(
    snapshot: &SessionSnapshot,
    now: SystemTime,
    traces: &crate::traces::TraceRegistry,
) -> TrafficTimelineRow {
    use transmog_core::performance::Milestone;
    let summary = summarize_with_trace(snapshot, now, false, traces);
    let headers = snapshot
        .performance
        .points
        .iter()
        .find(|point| point.milestone == Milestone::RequestHeaders);
    let start_millis = headers.map_or_else(
        || (summary.started_at > 0).then_some(summary.started_at),
        |point| (point.unix_millis > 0).then_some(point.unix_millis),
    );
    let measured = snapshot.performance.elapsed_micros();
    let end = snapshot.terminal_at.or_else(|| {
        (!snapshot.imported && snapshot.terminal.is_none() && summary.terminal == "active")
            .then_some(now)
    });
    let source_duration = end
        .filter(|_| snapshot.metadata.started_at != SystemTime::UNIX_EPOCH)
        .and_then(|end| end.duration_since(snapshot.metadata.started_at).ok())
        .and_then(|duration| u64::try_from(duration.as_micros()).ok());
    // An active request with a header anchor uses that anchor, not admission time.
    let elapsed = (!snapshot.imported && measured.is_none())
        .then(|| {
            let start = SystemTime::UNIX_EPOCH
                .checked_add(std::time::Duration::from_millis(start_millis?))?;
            u64::try_from(end?.duration_since(start).ok()?.as_micros()).ok()
        })
        .flatten();
    let duration_micros = if headers.is_some() {
        measured.or(elapsed)
    } else {
        source_duration
    };
    let response_micros = headers
        .and_then(|start| {
            snapshot
                .performance
                .points
                .iter()
                .find(|point| point.milestone == Milestone::ResponseHeaders)
                .and_then(|end| end.offset_micros.checked_sub(start.offset_micros))
                .and_then(|offset| u64::try_from(offset).ok())
        })
        .filter(|offset| duration_micros.is_some_and(|duration| *offset <= duration));
    let basis = if crate::composer_response::is_prepared_request(snapshot) {
        "Recorded Composer send interval"
    } else if measured.is_some() {
        "Request headers to proxy completion"
    } else if snapshot.imported {
        "Recorded source interval; source clock"
    } else if summary.terminal == "active" {
        "Elapsed so far at the proxy"
    } else {
        "Recorded start to local completion"
    };
    let mut url: String = summary.url.chars().take(2048).collect();
    if url.len() < summary.url.len() {
        url.push('…');
    }
    TrafficTimelineRow {
        id: summary.id,
        request_number: summary.request_number,
        method: summary.method,
        url,
        trace_id: summary.trace_id,
        start_millis,
        duration_micros,
        response_micros,
        basis,
        terminal: summary.terminal,
    }
}

fn matches_query_row(
    row: &SessionSummary,
    input: &SessionQueryInput,
    matching: Option<&std::collections::HashSet<String>>,
    search: Option<&str>,
    filters: &[PreparedFilter],
) -> bool {
    matching.is_none_or(|matching| matching.contains(&row.id))
        && input
            .method
            .as_ref()
            .is_none_or(|method| row.method.eq_ignore_ascii_case(method))
        && input.host.as_ref().is_none_or(|host| {
            facets::canonical_host(&row.host)
                .ok()
                .zip(facets::canonical_host(host).ok())
                .map_or_else(
                    || row.host.eq_ignore_ascii_case(host),
                    |(candidate, host)| candidate == host,
                )
        })
        && input
            .terminal
            .is_none_or(|terminal| (row.terminal != "active") == terminal)
        && search
            .is_none_or(|search| matches_search(row, search, !input.exclude_script_annotations))
        && (input.fetch_destinations.is_empty()
            || row
                .fetch_destination
                .as_ref()
                .is_some_and(|destination| input.fetch_destinations.contains(destination)))
        && filters.iter().all(|filter| filter.matches(row))
}

pub(crate) fn matching_ids(
    service: &ApplicationSessionService,
    input: &SessionQueryInput,
    traces: &crate::traces::TraceRegistry,
    matching: Option<&std::collections::HashSet<String>>,
) -> Result<Vec<String>, AppError> {
    let (rows, _) = ordered_rows(service, input, traces, matching)?;
    Ok(rows.into_iter().map(|row| row.id).collect())
}

pub(crate) struct PreparedFilter {
    column: TrafficColumn,
    operator: FilterOperator,
    text: String,
    numeric: Option<u64>,
}

impl PreparedFilter {
    pub(crate) fn new(filter: &SessionColumnFilter) -> Result<Self, AppError> {
        validate_search(Some(&filter.value))?;
        let numeric = filter.value.parse::<u64>().ok();
        if filter.column == TrafficColumn::RequestNumber
            && (filter.operator == FilterOperator::Contains
                || filter.value.is_empty()
                || !filter.value.bytes().all(|byte| byte.is_ascii_digit())
                || numeric.is_none_or(|value| value == 0))
        {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "Request order requires a positive decimal integer from 1 to 18446744073709551615 and Equals, At least, or At most.",
                false,
            ));
        }
        if matches!(
            filter.operator,
            FilterOperator::Minimum | FilterOperator::Maximum
        ) && !numeric_column(filter.column)
            || numeric_column(filter.column)
                && filter.operator != FilterOperator::Contains
                && numeric.is_none()
        {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "numeric filters require a base-ten integer and a numeric column",
                false,
            ));
        }
        Ok(Self {
            column: filter.column,
            operator: filter.operator,
            text: if filter.column == TrafficColumn::Protocol
                && filter.operator == FilterOperator::Equals
            {
                facets::canonical_protocol(&filter.value)
            } else if filter.column == TrafficColumn::Host
                && filter.operator == FilterOperator::Equals
            {
                facets::canonical_host(&filter.value)?
            } else {
                filter.value.to_lowercase()
            },
            numeric,
        })
    }

    fn matches(&self, row: &SessionSummary) -> bool {
        match self.operator {
            FilterOperator::Contains => text_value(row, self.column)
                .to_lowercase()
                .contains(&self.text),
            FilterOperator::Equals if numeric_column(self.column) => {
                numeric_value(row, self.column).is_some_and(|value| Some(value) == self.numeric)
            }
            FilterOperator::Equals if self.column == TrafficColumn::Protocol => {
                facets::canonical_protocol(&row.protocol) == self.text
            }
            FilterOperator::Equals if self.column == TrafficColumn::Host => {
                facets::canonical_host(&row.host).is_ok_and(|host| host == self.text)
            }
            FilterOperator::Equals => text_value(row, self.column).to_lowercase() == self.text,
            FilterOperator::Minimum => numeric_value(row, self.column)
                .is_some_and(|value| self.numeric.is_some_and(|minimum| value >= minimum)),
            FilterOperator::Maximum => numeric_value(row, self.column)
                .is_some_and(|value| self.numeric.is_some_and(|maximum| value <= maximum)),
        }
    }
}

fn matches_search(row: &SessionSummary, search: &str, include_script_annotations: bool) -> bool {
    [
        row.url.as_str(),
        row.method.as_str(),
        row.host.as_str(),
        row.caller.process_name.as_deref().unwrap_or_default(),
        row.terminal,
        row.content_type.as_deref().unwrap_or_default(),
    ]
    .iter()
    .any(|value| value.to_lowercase().contains(search))
        || (row.path == "*" && "options *".contains(search))
        || include_script_annotations
            && row
                .script_search
                .iter()
                .any(|v| v.to_lowercase().contains(search))
        || url_without_default_port(&row.url).is_some_and(|url| url.to_lowercase().contains(search))
        || row
            .caller
            .process_id
            .is_some_and(|pid| pid.to_string().contains(search))
}

/// Search alias for targets retaining an explicit HTTP(S) default port.
/// Keep the captured URL intact and preserve non-default ports and IPv6 brackets.
pub(crate) fn url_without_default_port(url: &str) -> Option<String> {
    let (scheme, target) = url.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        ":443"
    } else if scheme.eq_ignore_ascii_case("http") {
        ":80"
    } else {
        return None;
    };
    let boundary = target.find(['/', '?', '#']).unwrap_or(target.len());
    let authority = target[..boundary].strip_suffix(default_port)?;
    Some(format!("{scheme}://{authority}{}", &target[boundary..]))
}

fn sort_rows(rows: &mut [SessionSummary], sort: &SessionSort) {
    if numeric_column(sort.column) {
        rows.sort_by(|left, right| {
            let comparison = match (
                numeric_value(left, sort.column),
                numeric_value(right, sort.column),
            ) {
                (None, Some(_)) => return std::cmp::Ordering::Greater,
                (Some(_), None) => return std::cmp::Ordering::Less,
                (left, right) => left.cmp(&right),
            };
            let comparison = if sort.direction == SortDirection::Descending {
                comparison.reverse()
            } else {
                comparison
            };
            comparison.then_with(|| left.id.cmp(&right.id))
        });
    } else if sort.direction == SortDirection::Descending {
        rows.sort_by_cached_key(|row| {
            (
                std::cmp::Reverse(text_value(row, sort.column).to_lowercase()),
                row.id.clone(),
            )
        });
    } else {
        rows.sort_by_cached_key(|row| {
            (text_value(row, sort.column).to_lowercase(), row.id.clone())
        });
    }
}

fn validate_search(value: Option<&str>) -> Result<(), AppError> {
    if value.is_some_and(|text| text.chars().any(char::is_control)) {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "Search text contains control characters",
            false,
        ));
    }
    Ok(())
}

fn validate_filter(value: Option<&str>) -> Result<(), AppError> {
    if value.is_some_and(|value| {
        value.chars().count() > MAX_FILTER_CHARS || value.chars().any(char::is_control)
    }) {
        Err(AppError::new(
            ErrorCategory::InvalidInput,
            "session filter is too long or contains control characters",
            false,
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transmog_core::{
        ConnectionId, HttpLegVersion, SessionId, SessionMetadata, StreamId, Target,
        intercept::{ExchangeId, ExchangeMetadata},
        observe::{ObserverEvent, ObserverEventKind},
    };

    fn started(id: u128) -> ObserverEvent {
        let target = Target {
            scheme: "https".to_owned(),
            authority: "example.test".to_owned(),
            host: "example.test".to_owned(),
            port: 443,
            path: format!("/{id}"),
            query: None,
        };
        let session = SessionMetadata {
            session_id: SessionId(id),
            downstream_connection_id: ConnectionId(1),
            stream_id: StreamId(id),
            client_addr: "127.0.0.1:1".parse().unwrap(),
            client_identity: ClientIdentity::default(),
            proxy_addr: "127.0.0.1:2".parse().unwrap(),
            ingress_version: HttpLegVersion::Http1,
            egress_version: None,
        };
        ObserverEvent {
            exchange_id: ExchangeId(id),
            sequence: 1,
            kind: ObserverEventKind::ExchangeStarted {
                metadata: Arc::new(ExchangeMetadata::from_session(&session, target)),
            },
        }
    }

    #[test]
    fn traffic_pages_preserve_stream_summaries_without_content_snapshots() {
        use transmog_core::{
            observe::{ExchangeBoundary, ObservedBodyChunk},
            stream::{StreamMessage, StreamProtocol, StreamState, StreamStatus},
        };

        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let catalog = service.catalog();
        catalog.set_stream_content_retention(true, true);
        let mut opening = started(1);
        if let ObserverEventKind::ExchangeStarted { metadata } = &mut opening.kind {
            Arc::make_mut(metadata).started_at = SystemTime::UNIX_EPOCH;
        }
        catalog.apply(opening);
        let event = |sequence, kind| ObserverEvent {
            exchange_id: ExchangeId(1),
            sequence,
            kind,
        };
        catalog.apply(event(
            2,
            ObserverEventKind::StreamState(StreamState::now(
                StreamProtocol::WebSocket,
                StreamStatus::Open,
                None,
            )),
        ));
        for sequence in 3..=258 {
            catalog.apply(event(
                sequence,
                ObserverEventKind::StreamMessage(StreamMessage::new(
                    "server",
                    "text",
                    bytes::Bytes::from_static(b"retained message"),
                )),
            ));
        }
        catalog.apply(event(
            259,
            ObserverEventKind::BodyChunk(ObservedBodyChunk {
                boundary: ExchangeBoundary::ClientResponse,
                byte_count: 1234,
                sample: None,
                truncated: true,
            }),
        ));
        catalog.apply(event(
            260,
            ObserverEventKind::StreamState(StreamState::now(
                StreamProtocol::WebSocket,
                StreamStatus::Closed,
                None,
            )),
        ));
        let traces = crate::traces::TraceRegistry::default();
        let views = Mutex::new(TrafficViews::default());
        let expected = summarize_with_trace(
            &catalog.get(ExchangeId(1)).unwrap(),
            SystemTime::now(),
            false,
            &traces,
        );
        assert_eq!(expected.stream_received, Some(256 * 16));
        assert_eq!(expected.response_bytes, 1234);
        let view = traffic_view(
            &service,
            &views,
            &SessionQueryInput::default(),
            &traces,
            None,
        )
        .unwrap();
        assert_eq!(
            view.page.sessions.as_slice(),
            std::slice::from_ref(&expected)
        );
        assert_eq!(
            traffic_rows(&service, &views, &view.id, 0, 100, &traces).unwrap(),
            [expected]
        );
    }

    #[test]
    fn request_order_view_matches_metadata_queries_for_tail_focus_and_shared_entries() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in (1..=240).rev() {
            service.catalog().apply(started(id));
        }
        let source =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        source.catalog().apply(started(1000));
        source.catalog().apply(started(1001));
        service
            .catalog()
            .reference_exchanges(
                source.catalog(),
                &[ExchangeId(1001), ExchangeId(1000)],
                Arc::new(|_| {}),
            )
            .unwrap();
        service.catalog().dismiss(&[ExchangeId(200)], &[]);
        let traces = crate::traces::TraceRegistry::default();
        let views = Mutex::new(TrafficViews::default());
        for direction in [SortDirection::Ascending, SortDirection::Descending] {
            for (latest, offset, focus_id) in [
                (false, None, None),
                (true, None, None),
                (false, Some(125), None),
                (true, None, Some(format!("{:032x}", 1001))),
            ] {
                let query = SessionQueryInput {
                    latest,
                    offset,
                    focus_id,
                    sort: Some(SessionSort {
                        column: TrafficColumn::RequestNumber,
                        direction,
                    }),
                    ..Default::default()
                };
                let expected = query_sorted(&service, &query, &traces, None).unwrap();
                let view = traffic_view(&service, &views, &query, &traces, None).unwrap();
                assert_eq!(view.ids.len(), 241);
                assert_eq!(
                    view.ids,
                    matching_ids(&service, &query, &traces, None).unwrap()
                );
                assert_eq!(view.page.focus_offset, expected.focus_offset);
                assert_eq!(view.page.retained_count, expected.retained_count);
                let project = |rows: &[SessionSummary]| {
                    rows.iter()
                        .map(|row| (row.id.clone(), row.request_number.clone()))
                        .collect::<Vec<_>>()
                };
                assert_eq!(project(&view.page.sessions), project(&expected.sessions));
                views.lock().unwrap().release(&view.id);
            }
        }
        let query = SessionQueryInput::default();
        let matching = std::collections::HashSet::from([format!("{:032x}", 1001)]);
        let view = traffic_view(&service, &views, &query, &traces, Some(&matching)).unwrap();
        assert_eq!(view.ids, matching.into_iter().collect::<Vec<_>>());
        views.lock().unwrap().release(&view.id);
        let filtered = SessionQueryInput {
            host: Some("absent.invalid".into()),
            ..Default::default()
        };
        assert_eq!(
            traffic_view(&service, &views, &filtered, &traces, None)
                .unwrap()
                .ids,
            [] as [String; 0]
        );
        let invalid = SessionQueryInput {
            cursor: Some("invalid".into()),
            ..Default::default()
        };
        assert!(traffic_view(&service, &views, &invalid, &traces, None).is_err());
        let missing = SessionQueryInput {
            focus_id: Some("missing".into()),
            ..Default::default()
        };
        assert!(traffic_view(&service, &views, &missing, &traces, None).is_err());
    }

    #[test]
    fn virtual_view_keeps_full_order_and_reads_current_offscreen_metadata() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=50_000 {
            service.catalog().apply(started(id));
        }
        let traces = crate::traces::TraceRegistry::default();
        let views = Mutex::new(TrafficViews::default());
        let query = SessionQueryInput {
            sort: Some(SessionSort {
                column: TrafficColumn::Host,
                direction: SortDirection::Ascending,
            }),
            ..Default::default()
        };
        let view = traffic_view(&service, &views, &query, &traces, None).unwrap();
        assert_eq!(view.ids.len(), 50_000);
        assert_eq!(view.page.sessions.len(), 100);
        assert_eq!(
            matching_ids(&service, &query, &traces, None).unwrap(),
            view.ids
        );
        service.catalog().apply(started(50_001));
        service.catalog().dismiss(&[ExchangeId(5_002)], &[]);
        let rows = traffic_rows(&service, &views, &view.id, 5_000, 3, &traces).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec![view.ids[5_000].as_str(), view.ids[5_002].as_str()]
        );
        assert_eq!(
            views.lock().unwrap().get(&view.id).unwrap().ids.len(),
            50_000
        );
        assert!(traffic_rows(&service, &views, &view.id, 0, 513, &traces).is_err());
        views.lock().unwrap().release(&view.id);
        assert!(traffic_rows(&service, &views, &view.id, 0, 100, &traces).is_err());
    }

    #[test]
    fn timeline_uses_the_header_anchor_and_monotonic_duration_without_losing_zero() {
        use transmog_core::performance::{Milestone, TimingPoint};
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        service.catalog().apply(started(1));
        let mut snapshot = service.catalog().get(ExchangeId(1)).unwrap();
        let traces = crate::traces::TraceRegistry::default();
        snapshot.performance.points = vec![
            TimingPoint {
                milestone: Milestone::RequestHeaders,
                unix_millis: 1_800_000_000_000,
                offset_micros: 0,
            },
            TimingPoint {
                milestone: Milestone::ResponseHeaders,
                unix_millis: 1_800_000_000_003,
                offset_micros: 3_250,
            },
            TimingPoint {
                milestone: Milestone::ExchangeDone,
                unix_millis: 1_800_000_000_005,
                offset_micros: 5_750,
            },
        ];
        let row = timeline_row(&snapshot, SystemTime::now(), &traces);
        assert_eq!(row.start_millis, Some(1_800_000_000_000));
        assert_eq!(row.duration_micros, Some(5_750));
        assert_eq!(row.response_micros, Some(3_250));
        snapshot.performance.points[2].offset_micros = 0;
        let row = timeline_row(&snapshot, SystemTime::now(), &traces);
        assert_eq!(row.duration_micros, Some(0));
        assert_eq!(row.response_micros, None);
        snapshot.performance.points.clear();
        snapshot.imported = true;
        snapshot.metadata = Arc::new(transmog_core::intercept::ExchangeMetadata {
            started_at: SystemTime::UNIX_EPOCH,
            ..(*snapshot.metadata).clone()
        });
        let row = timeline_row(&snapshot, SystemTime::now(), &traces);
        assert_eq!(row.start_millis, None);
        assert_eq!(row.duration_micros, None);
        assert_eq!(row.response_micros, None);
    }

    #[tokio::test]
    async fn stopped_proxy_freezes_traffic_and_timeline_durations() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let mut start = started(1);
        if let ObserverEventKind::ExchangeStarted { metadata } = &mut start.kind {
            Arc::make_mut(metadata).started_at =
                SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        }
        service.catalog().apply(start);
        service.catalog().apply(ObserverEvent {
            exchange_id: ExchangeId(1),
            sequence: 2,
            kind: ObserverEventKind::Performance(transmog_core::performance::PerformanceEvidence {
                points: vec![transmog_core::performance::TimingPoint {
                    milestone: transmog_core::performance::Milestone::RequestHeaders,
                    unix_millis: 1_700_000_000_000,
                    offset_micros: 0,
                }],
                ..Default::default()
            }),
        });
        service.stop().await.unwrap();
        let snapshot = service.catalog().get(ExchangeId(1)).unwrap();
        let now = SystemTime::now();
        let later = now + std::time::Duration::from_hours(1);
        let traces = crate::traces::TraceRegistry::default();
        assert_eq!(summarize(&snapshot, now, false).terminal, "failed");
        assert!(summarize(&snapshot, now, false).duration_ms.is_some());
        assert!(
            timeline_row(&snapshot, now, &traces)
                .duration_micros
                .is_some()
        );
        assert_eq!(
            summarize(&snapshot, now, false).duration_ms,
            summarize(&snapshot, later, false).duration_ms
        );
        assert_eq!(
            timeline_row(&snapshot, now, &traces).duration_micros,
            timeline_row(&snapshot, later, &traces).duration_micros
        );
        assert_eq!(timeline_row(&snapshot, later, &traces).terminal, "failed");
        // A terminal entry with a missing timestamp must remain unknown.
        let mut untimed = snapshot;
        untimed.terminal_at = None;
        assert_eq!(summarize(&untimed, later, false).duration_ms, None);
        assert_eq!(timeline_row(&untimed, later, &traces).duration_micros, None);
    }

    #[test]
    fn timeline_pages_cover_offscreen_matches_and_reject_expired_views() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=3000 {
            service.catalog().apply(started(id));
        }
        let traces = crate::traces::TraceRegistry::default();
        let views = Mutex::new(TrafficViews::default());
        let view = traffic_view(
            &service,
            &views,
            &SessionQueryInput::default(),
            &traces,
            None,
        )
        .unwrap();
        let rows = traffic_timeline_rows(&service, &views, &view.id, 2000, 1000, &traces).unwrap();
        assert_eq!(rows.len(), 1000);
        assert_eq!(rows[0].id, view.ids[2000]);
        assert!(traffic_timeline_rows(&service, &views, &view.id, 0, 2049, &traces).is_err());
        assert!(traffic_timeline_rows(&service, &views, &view.id, 0, 0, &traces).is_err());
        views.lock().unwrap().release(&view.id);
        assert!(traffic_timeline_rows(&service, &views, &view.id, 0, 100, &traces).is_err());
    }

    #[test]
    fn desktop_id_pages_share_the_original_order_and_expire_with_the_view() {
        let mut views = TrafficViews::default();
        let ids = (0..=DESKTOP_ID_PAGE)
            .rev()
            .map(|id| format!("{id:032x}"))
            .collect::<Vec<_>>();
        let id = views
            .insert(ids.clone(), HeaderColumnView::default())
            .unwrap();
        let views = Mutex::new(views);
        assert_eq!(traffic_ids(&views, &id, 0).unwrap(), ids[..DESKTOP_ID_PAGE]);
        assert_eq!(
            traffic_ids(&views, &id, DESKTOP_ID_PAGE).unwrap(),
            ids[DESKTOP_ID_PAGE..]
        );
        assert_eq!(
            traffic_ids(&views, &id, ids.len()).unwrap(),
            [] as [String; 0]
        );
        views.lock().unwrap().release(&id);
        assert!(traffic_ids(&views, &id, 0).is_err());
    }

    #[test]
    fn traffic_views_are_bounded_and_release_does_not_expire_other_views() {
        let mut views = TrafficViews::default();
        let first = views
            .insert(vec!["first".into()], HeaderColumnView::default())
            .unwrap();
        let second = views
            .insert(vec!["second".into()], HeaderColumnView::default())
            .unwrap();
        for _ in 0..6 {
            views
                .insert(Vec::new(), HeaderColumnView::default())
                .unwrap();
        }
        assert!(
            views
                .insert(Vec::new(), HeaderColumnView::default())
                .is_err()
        );
        views.release(&second);
        assert!(
            views
                .insert(Vec::new(), HeaderColumnView::default())
                .is_ok()
        );
        assert_eq!(views.get(&first).unwrap().ids, ["first"]);
    }

    #[test]
    fn ten_thousand_rows_remain_paged_and_cursors_are_opaque() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=10_000 {
            assert_eq!(
                service.catalog().apply(started(id)),
                transmog_session::CatalogApply::Applied
            );
        }
        let registry = Arc::new(Mutex::new(CursorRegistry::default()));
        let first = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                limit: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(first.sessions.len(), 200);
        let cursor = first.next_cursor.unwrap();
        assert_eq!(cursor.len(), 24);
        let second = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                cursor: Some(cursor),
                limit: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(second.sessions.first().unwrap().path, "/201");
    }

    #[test]
    fn invalid_or_expired_cursor_fails_closed() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let registry = Arc::new(Mutex::new(CursorRegistry::default()));
        let error = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                cursor: Some("invented".to_owned()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidInput);
    }

    #[test]
    fn latest_window_is_bounded_and_remains_in_admission_order() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=12 {
            assert_eq!(
                service.catalog().apply(started(id)),
                transmog_session::CatalogApply::Applied
            );
        }
        let page = query_sessions(
            &service,
            &Arc::new(Mutex::new(CursorRegistry::default())),
            SessionQueryInput {
                latest: true,
                limit: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            page.sessions
                .iter()
                .map(|session| session.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/9", "/10", "/11", "/12"]
        );
        assert!(page.next_cursor.is_none());
    }

    #[test]
    fn timestamp_conversion_is_bounded() {
        assert_eq!(
            std::time::UNIX_EPOCH
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
            0
        );
    }

    #[test]
    fn traffic_protocol_does_not_label_setup_failures_with_the_client_version() {
        use transmog_core::{
            HeaderBlock, RequestHead,
            intercept::{ExchangeFailure, ExchangeFailureKind, ExchangeStage},
            performance::{ProtocolObservation, TransportObservation, TransportOutcome},
        };
        use transmog_session::{ObservedRequestHead, ObservedResponseHead, SessionTerminal};

        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        service.catalog().apply(started(1));
        let mut snapshot = service.catalog().get(ExchangeId(1)).unwrap();
        Arc::make_mut(&mut snapshot.metadata).ingress_version = HttpLegVersion::Http2;
        snapshot.performance.protocols.push(ProtocolObservation {
            boundary: "client-request".into(),
            version: "HTTP/2".into(),
            reason: None,
        });
        // A finalized upstream head is intent, before the transport connects.
        for boundary in [
            transmog_core::observe::ExchangeBoundary::ClientRequest,
            transmog_core::observe::ExchangeBoundary::UpstreamRequest,
        ] {
            snapshot.request_heads.push(ObservedRequestHead {
                boundary,
                head: RequestHead {
                    method: "GET".into(),
                    target: snapshot.metadata.original_target.as_target().clone(),
                    headers: HeaderBlock::default(),
                    source_version: HttpLegVersion::Http2,
                },
            });
        }
        snapshot.terminal = Some(SessionTerminal::Failed(ExchangeFailure {
            metadata: snapshot.metadata.clone(),
            stage: ExchangeStage::Upstream,
            kind: ExchangeFailureKind::Upstream,
            request_committed: false,
            response_committed: false,
            message: "Connection setup failed".into(),
        }));
        for outcome in [
            TransportOutcome::DnsFailed,
            TransportOutcome::TcpFailed,
            TransportOutcome::TlsFailed,
            TransportOutcome::PolicyRejected,
        ] {
            snapshot.performance.transports = vec![TransportObservation {
                leg: "upstream".into(),
                outcome,
                ..Default::default()
            }];
            let row = summarize(&snapshot, SystemTime::now(), false);
            assert_eq!(row.terminal, "failed");
            assert_eq!(text_value(&row, TrafficColumn::Protocol), "Unavailable");
            assert_eq!(
                crate::inspector::detail_from_snapshot(&snapshot, None)
                    .unwrap()
                    .requests[0]
                    .protocol,
                "HTTP/2"
            );
        }
        // A failed alternative must not hide HTTP evidence from another attempt,
        // including older captures which only retained the upstream response.
        snapshot.response_heads.push(ObservedResponseHead {
            boundary: transmog_core::observe::ExchangeBoundary::UpstreamResponse,
            ended_at_headers: false,
            head: transmog_core::ResponseHead {
                status: 200,
                headers: HeaderBlock::default(),
                source_version: HttpLegVersion::Http2,
            },
        });
        assert_eq!(
            summarize(&snapshot, SystemTime::now(), false).protocol,
            "HTTP/2"
        );
        snapshot.response_heads.clear();
        snapshot.performance.protocols.push(ProtocolObservation {
            boundary: "upstream-request".into(),
            version: "HTTP/2".into(),
            reason: None,
        });
        assert_eq!(
            summarize(&snapshot, SystemTime::now(), false).protocol,
            "HTTP/2"
        );
        snapshot.performance.transports.clear();
        snapshot.performance.protocols.pop();
        assert_eq!(
            summarize(&snapshot, SystemTime::now(), false).protocol,
            "HTTP/2"
        );
    }

    #[test]
    fn traffic_rows_preserve_stream_protocol_and_effective_lifetime() {
        use transmog_core::stream::{StreamProtocol, StreamState, StreamStatus};
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        service.catalog().apply(started(1));
        let mut snapshot = service.catalog().get(ExchangeId(1)).unwrap();
        let now = SystemTime::now();
        assert_eq!(summarize(&snapshot, now, false).stream_protocol, None);
        for protocol in [StreamProtocol::WebSocket, StreamProtocol::Sse] {
            for (status, terminal) in [
                (StreamStatus::Connecting, "active"),
                (StreamStatus::Open, "active"),
                (StreamStatus::Closing, "active"),
                (StreamStatus::Closed, "completed"),
                (StreamStatus::Failed, "failed"),
                (StreamStatus::Interrupted, "interrupted"),
            ] {
                snapshot.stream = Some(StreamState::now(protocol, status, None));
                snapshot.imported = false;
                let row = summarize(&snapshot, now, false);
                assert_eq!(row.stream_protocol, Some(protocol));
                assert_eq!(row.terminal, terminal);
                let json = serde_json::to_value(&row).unwrap();
                assert_eq!(
                    json["streamProtocol"],
                    serde_json::to_value(protocol).unwrap()
                );
                snapshot.imported = true;
                let saved = summarize(&snapshot, now, false);
                assert_eq!(saved.stream_protocol, Some(protocol));
                assert_eq!(
                    saved.terminal,
                    if status.is_active() {
                        "open-at-capture"
                    } else {
                        terminal
                    }
                );
            }
        }
    }

    type NavigationCase = (&'static str, Vec<(&'static str, &'static str)>, bool);

    fn navigation_cases() -> Vec<NavigationCase> {
        let mut cases = vec![
            (
                "GET",
                vec![
                    ("Sec-Fetch-Dest", "document"),
                    ("Sec-Fetch-Mode", "navigate"),
                ],
                true,
            ),
            ("POST", vec![("Sec-Fetch-Dest", "document")], true),
            ("GET", vec![("sEc-FeTcH-dEsT", " document \t")], true),
            (
                "GET",
                vec![("Sec-Fetch-Dest", "iframe"), ("Sec-Fetch-Mode", "navigate")],
                false,
            ),
            ("GET", vec![("Sec-Fetch-Dest", "frame")], false),
            ("GET", vec![("Sec-Fetch-Dest", "image")], false),
            (
                "GET",
                vec![("Sec-Fetch-Mode", "navigate"), ("Accept", "text/html")],
                false,
            ),
            (
                "GET",
                vec![("Sec-Fetch-Dest", "document"), ("Sec-Fetch-Mode", "cors")],
                false,
            ),
            (
                "GET",
                vec![("Sec-Fetch-Dest", "document"), ("Sec-Fetch-Dest", "iframe")],
                false,
            ),
            (
                "GET",
                vec![
                    ("Sec-Fetch-Dest", "document"),
                    ("Sec-Fetch-Mode", "navigate"),
                    ("Sec-Fetch-Mode", "cors"),
                ],
                false,
            ),
            ("GET", vec![], false),
        ];
        // Upstream automation must not make a subresource appear to be a navigation.
        cases.push(("GET", vec![("Sec-Fetch-Dest", "script")], false));
        cases
    }

    fn observe_request(
        service: &ApplicationSessionService,
        id: u128,
        sequence: u64,
        boundary: transmog_core::observe::ExchangeBoundary,
        method: &str,
        headers: transmog_core::HeaderBlock,
    ) {
        let target = service
            .catalog()
            .get(ExchangeId(id))
            .unwrap()
            .metadata
            .original_target
            .as_target()
            .clone();
        service.catalog().apply(ObserverEvent {
            exchange_id: ExchangeId(id),
            sequence,
            kind: ObserverEventKind::RequestHeadObserved {
                boundary,
                head: transmog_core::RequestHead {
                    method: method.into(),
                    target,
                    source_version: HttpLegVersion::Http1,
                    headers,
                },
            },
        });
    }

    #[test]
    fn navigation_markers_require_original_unambiguous_client_fetch_metadata() {
        use transmog_core::{HeaderBlock, HeaderField, observe::ExchangeBoundary};
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let cases = navigation_cases();
        for (index, (method, headers, expected)) in cases.into_iter().enumerate() {
            let id = index as u128 + 1;
            service.catalog().apply(started(id));
            for (sequence, boundary, fields) in [
                (2, ExchangeBoundary::ClientRequest, headers),
                (
                    3,
                    ExchangeBoundary::UpstreamRequest,
                    vec![("Sec-Fetch-Dest", "document")],
                ),
            ] {
                observe_request(
                    &service,
                    id,
                    sequence,
                    boundary,
                    method,
                    HeaderBlock::from_fields(
                        fields
                            .into_iter()
                            .map(|(name, value)| HeaderField::try_new(name, value).unwrap())
                            .collect(),
                    ),
                );
            }
            let snapshot = service.catalog().get(ExchangeId(id)).unwrap();
            let row = summarize(&snapshot, SystemTime::now(), false);
            assert_eq!(row.top_level_navigation, expected, "case {index}");
            assert_eq!(
                serde_json::to_value(row).unwrap()["topLevelNavigation"],
                expected
            );
        }
    }

    #[test]
    fn destination_multiselect_filters_before_paging_and_matches_search_selection() {
        use transmog_core::{HeaderBlock, HeaderField, observe::ExchangeBoundary};
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=50 {
            service.catalog().apply(started(id));
            let destination = match id {
                49 => Some("empty"),
                50 => None,
                id if id % 2 == 0 => Some("script"),
                _ => Some("image"),
            };
            let fields = destination
                .into_iter()
                .map(|value| HeaderField::try_new("Sec-Fetch-Dest", value).unwrap())
                .collect();
            observe_request(
                &service,
                id,
                2,
                ExchangeBoundary::ClientRequest,
                if id % 2 == 0 { "GET" } else { "POST" },
                HeaderBlock::from_fields(fields),
            );
        }
        let registry = Arc::new(Mutex::new(CursorRegistry::default()));
        let query = SessionQueryInput {
            fetch_destinations: vec!["image".into(), "script".into()],
            limit: Some(2),
            offset: Some(46),
            ..Default::default()
        };
        let page = query_sessions(&service, &registry, query.clone()).unwrap();
        assert_eq!(
            (page.total_matched, page.retained_count, page.sessions.len()),
            (48, 50, 2)
        );
        assert!(page.sessions.iter().all(|row| {
            query
                .fetch_destinations
                .contains(row.fetch_destination.as_ref().unwrap())
        }));
        let traces = crate::traces::TraceRegistry::default();
        let matching = [
            format!("{:032x}", 1),
            format!("{:032x}", 2),
            format!("{:032x}", 49),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            matching_ids(&service, &query, &traces, Some(&matching))
                .unwrap()
                .len(),
            2
        );
        let query = SessionQueryInput {
            fetch_destinations: vec!["image".into()],
            method: Some("POST".into()),
            ..Default::default()
        };
        assert_eq!(
            query_sessions(&service, &registry, query.clone())
                .unwrap()
                .total_matched,
            24
        );
        assert_eq!(
            matching_ids(&service, &query, &traces, None).unwrap().len(),
            24
        );
        let empty = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                fetch_destinations: vec!["empty".into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(empty.total_matched, 1);
        assert_eq!(empty.sessions[0].id, format!("{:032x}", 49));
        for destinations in [vec!["unknown".into()], vec!["image".into(); 25]] {
            let query = SessionQueryInput {
                fetch_destinations: destinations,
                ..Default::default()
            };
            assert!(query_sessions(&service, &registry, query.clone()).is_err());
            assert!(matching_ids(&service, &query, &traces, None).is_err());
        }
    }

    #[test]
    fn sorting_and_filters_apply_before_bounded_pagination() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for (id, status) in [(1, 500), (2, 304), (3, 200), (4, 200)] {
            service.catalog().apply(started(id));
            service.catalog().apply(ObserverEvent {
                exchange_id: ExchangeId(id),
                sequence: 2,
                kind: ObserverEventKind::ResponseHeadObserved {
                    boundary: transmog_core::observe::ExchangeBoundary::ClientResponse,
                    ended_at_headers: false,
                    head: transmog_core::ResponseHead {
                        status,
                        headers: transmog_core::HeaderBlock::default(),
                        source_version: HttpLegVersion::Http1,
                    },
                },
            });
        }
        service.catalog().apply(started(5)); // Pending values sort last in both directions.
        let registry = Arc::new(Mutex::new(CursorRegistry::default()));
        let query = SessionQueryInput {
            limit: Some(2),
            sort: Some(SessionSort {
                column: TrafficColumn::Status,
                direction: SortDirection::Ascending,
            }),
            ..Default::default()
        };
        let first = query_sessions(&service, &registry, query.clone()).unwrap();
        assert_eq!(
            first
                .sessions
                .iter()
                .map(|row| row.path.as_str())
                .collect::<Vec<_>>(),
            ["/3", "/4"]
        );
        assert_eq!((first.total_matched, first.retained_count), (5, 5));
        let second = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                offset: Some(2),
                ..query.clone()
            },
        )
        .unwrap();
        assert_eq!(
            second
                .sessions
                .iter()
                .map(|row| row.status)
                .collect::<Vec<_>>(),
            [Some(304), Some(500)]
        );
        let descending = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                limit: Some(200),
                sort: Some(SessionSort {
                    column: TrafficColumn::Status,
                    direction: SortDirection::Descending,
                }),
                ..query.clone()
            },
        )
        .unwrap();
        assert_eq!(descending.sessions.last().unwrap().status, None);
        let filtered = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                filters: vec![SessionColumnFilter {
                    column: TrafficColumn::Status,
                    operator: FilterOperator::Minimum,
                    value: "300".into(),
                }],
                ..query
            },
        )
        .unwrap();
        assert_eq!(filtered.total_matched, 2);
        assert_eq!(filtered.sessions[0].status, Some(304));
    }

    #[test]
    fn sorted_queries_enforce_page_and_numeric_filter_bounds() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=300 {
            service.catalog().apply(started(id));
        }
        let registry = Arc::new(Mutex::new(CursorRegistry::default()));
        let capped = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                limit: Some(usize::MAX),
                offset: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(capped.sessions.len(), service.catalog().page_size_limit());
        let invalid = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                filters: vec![SessionColumnFilter {
                    column: TrafficColumn::Status,
                    operator: FilterOperator::Minimum,
                    value: "three hundred".into(),
                }],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(invalid.category, ErrorCategory::InvalidInput);
    }

    #[test]
    fn request_order_sorts_and_filters_before_windowing_and_transports_exactly() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=100 {
            service.catalog().apply(started(id));
        }
        let registry = Arc::new(Mutex::new(CursorRegistry::default()));
        let query = SessionQueryInput {
            limit: Some(2),
            sort: Some(SessionSort {
                column: TrafficColumn::RequestNumber,
                direction: SortDirection::Ascending,
            }),
            filters: vec![SessionColumnFilter {
                column: TrafficColumn::RequestNumber,
                operator: FilterOperator::Minimum,
                value: "9".into(),
            }],
            ..Default::default()
        };
        let page = query_sessions(&service, &registry, query.clone()).unwrap();
        assert_eq!(page.total_matched, 92);
        assert_eq!(
            page.sessions
                .iter()
                .map(|row| row.request_number.as_str())
                .collect::<Vec<_>>(),
            ["9", "10"]
        );
        let descending = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                sort: Some(SessionSort {
                    column: TrafficColumn::RequestNumber,
                    direction: SortDirection::Descending,
                }),
                ..query
            },
        )
        .unwrap();
        assert_eq!(descending.sessions[0].request_number, "100");
        let mut snapshot = service
            .catalog()
            .get(transmog_core::intercept::ExchangeId(1))
            .unwrap();
        snapshot.request_number = u64::MAX;
        let row = summarize(&snapshot, SystemTime::now(), false);
        assert_eq!(
            serde_json::to_value(&row).unwrap()["requestNumber"],
            "18446744073709551615"
        );
        let exact = SessionColumnFilter {
            column: TrafficColumn::RequestNumber,
            operator: FilterOperator::Equals,
            value: u64::MAX.to_string(),
        };
        assert!(PreparedFilter::new(&exact).unwrap().matches(&row));
        for value in ["0", "-1", "1.5", "+1", "18446744073709551616", "abc"] {
            assert!(
                PreparedFilter::new(&SessionColumnFilter {
                    value: value.into(),
                    ..exact.clone()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn searches_all_retained_rows_instead_of_only_the_current_page() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=300 {
            service.catalog().apply(started(id));
        }
        let page = query_sessions(
            &service,
            &Arc::new(Mutex::new(CursorRegistry::default())),
            SessionQueryInput {
                limit: Some(2),
                search: Some("EXAMPLE.TEST/299".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page.total_matched, 1);
        assert_eq!(page.retained_count, 300);
        assert_eq!(page.sessions[0].path, "/299");
    }

    #[test]
    fn focuses_a_retained_exchange_in_the_correct_sorted_page() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=30 {
            service.catalog().apply(started(id));
        }
        let registry = Arc::new(Mutex::new(CursorRegistry::default()));
        let query = SessionQueryInput {
            limit: Some(10),
            focus_id: Some(format!("{:032x}", 3)),
            sort: Some(SessionSort {
                column: TrafficColumn::Url,
                direction: SortDirection::Ascending,
            }),
            ..Default::default()
        };
        let page = query_sessions(&service, &registry, query.clone()).unwrap();
        assert!(page.sessions.iter().any(|row| row.path == "/3"));
        assert_eq!(page.focus_offset, Some(20));
        assert_eq!(page.sessions.len(), 10);
        let missing = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                focus_id: Some(format!("{:032x}", 99)),
                ..query.clone()
            },
        )
        .unwrap_err();
        assert_eq!(missing.category, ErrorCategory::Unavailable);
        let filtered = query_sessions(
            &service,
            &registry,
            SessionQueryInput {
                search: Some("/29".into()),
                ..query
            },
        )
        .unwrap_err();
        assert_eq!(filtered.category, ErrorCategory::Unavailable);
    }

    #[test]
    fn caller_identity_is_structured_for_process_and_remote_rows() {
        assert_eq!(
            client_identity_view(&ClientIdentity::LocalProcess {
                pid: 42,
                name: Some("browser.exe".to_owned()),
            }),
            ClientIdentityView {
                kind: "local-process",
                process_name: Some("browser.exe".to_owned()),
                process_id: Some(42),
            }
        );
        assert_eq!(
            client_identity_view(&ClientIdentity::Remote),
            ClientIdentityView {
                kind: "remote",
                process_name: None,
                process_id: None,
            }
        );
    }
    fn exact_group(column: TrafficColumn, values: Vec<TrafficFilterValue>) -> TrafficFilterGroup {
        TrafficFilterGroup {
            saved_values: Vec::new(),
            selection_mode: TrafficSelectionMode::default(),
            dimension: TrafficDimension::Column(column),
            values,
        }
    }

    fn facet_fixture() -> ApplicationSessionService {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=350 {
            service.catalog().apply(started(id));
            service.catalog().apply(ObserverEvent {
                exchange_id: ExchangeId(id),
                sequence: 2,
                kind: ObserverEventKind::RequestHeadObserved {
                    boundary: transmog_core::observe::ExchangeBoundary::ClientRequest,
                    head: transmog_core::RequestHead {
                        method: if id % 2 == 0 { "GET" } else { "POST" }.into(),
                        target: service
                            .catalog()
                            .get(ExchangeId(id))
                            .unwrap()
                            .metadata
                            .original_target
                            .as_target()
                            .clone(),
                        headers: transmog_core::HeaderBlock::default(),
                        source_version: HttpLegVersion::Http1,
                    },
                },
            });
            service.catalog().apply(ObserverEvent {
                exchange_id: ExchangeId(id),
                sequence: 3,
                kind: ObserverEventKind::ResponseHeadObserved {
                    boundary: transmog_core::observe::ExchangeBoundary::ClientResponse,
                    ended_at_headers: false,
                    head: transmog_core::ResponseHead {
                        status: if id % 2 == 0 { 200 } else { 404 },
                        headers: transmog_core::HeaderBlock::default(),
                        source_version: HttpLegVersion::Http1,
                    },
                },
            });
        }
        service
    }

    fn protocol_facet_fixture() -> ApplicationSessionService {
        use transmog_core::performance::{PerformanceEvidence, ProtocolObservation};
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for (index, version) in ["HTTP/2", "HTTP/2.0", "HTTP/2.0", "HTTP/3", "HTTP/3.0"]
            .iter()
            .enumerate()
        {
            let id = index as u128 + 1;
            service.catalog().apply(started(id));
            observe_request(
                &service,
                id,
                2,
                transmog_core::observe::ExchangeBoundary::ClientRequest,
                "GET",
                transmog_core::HeaderBlock::default(),
            );
            service.catalog().apply(ObserverEvent {
                exchange_id: ExchangeId(id),
                sequence: 3,
                kind: ObserverEventKind::Performance(PerformanceEvidence {
                    protocols: vec![ProtocolObservation {
                        boundary: "client-request".into(),
                        version: (*version).into(),
                        reason: None,
                    }],
                    ..Default::default()
                }),
            });
        }
        service
    }

    #[test]
    fn protocol_facets_and_filters_cover_recorded_versions() {
        let service = protocol_facet_fixture();
        let traces = crate::traces::TraceRegistry::default();
        let dimension = TrafficDimension::Column(TrafficColumn::Protocol);
        let request = TrafficFacetInput {
            query: SessionQueryInput::default(),
            dimension,
            search: None,
            include_values: vec![TrafficFilterValue::Other],
            offset: 0,
            limit: Some(1),
        };
        let full = facet_counts(
            &service,
            &TrafficFacetInput {
                limit: Some(512),
                ..request.clone()
            },
            &traces,
            None,
        )
        .unwrap();
        assert_eq!(full.matching_entries, 5);
        for (value, count) in [
            (TrafficFilterValue::Text("http/2".into()), 3),
            (TrafficFilterValue::Text("http/3".into()), 2),
        ] {
            assert_eq!(
                full.options
                    .iter()
                    .find(|option| option.value == value)
                    .unwrap()
                    .count,
                count
            );
            let query = SessionQueryInput {
                filter_groups: vec![TrafficFilterGroup {
                    saved_values: Vec::new(),
                    selection_mode: TrafficSelectionMode::default(),
                    dimension,
                    values: vec![value],
                }],
                ..Default::default()
            };
            assert_eq!(
                matching_ids(&service, &query, &traces, None).unwrap().len(),
                count
            );
        }
        // The residual count is independent of option paging/search and the edited field's filter.
        let mut searched = request.clone();
        searched.search = Some("http/2".into());
        searched.query.filter_groups = vec![exact_group(
            TrafficColumn::Protocol,
            vec![TrafficFilterValue::Other],
        )];
        let page = facet_counts(&service, &searched, &traces, None).unwrap();
        assert_eq!(page.included_options[0].count, 0);
        for value in ["HTTP/2", "HTTP/2.0", "http/2.0"] {
            let query = SessionQueryInput {
                filter_groups: vec![exact_group(
                    TrafficColumn::Protocol,
                    vec![TrafficFilterValue::Text(value.into())],
                )],
                ..Default::default()
            };
            assert_eq!(
                matching_ids(&service, &query, &traces, None).unwrap().len(),
                3
            );
            let query = SessionQueryInput {
                filters: vec![SessionColumnFilter {
                    column: TrafficColumn::Protocol,
                    operator: FilterOperator::Equals,
                    value: value.into(),
                }],
                ..Default::default()
            };
            assert_eq!(
                matching_ids(&service, &query, &traces, None).unwrap().len(),
                3
            );
        }
        assert_eq!(
            service
                .catalog()
                .get(ExchangeId(2))
                .unwrap()
                .performance
                .protocols[0]
                .version,
            "HTTP/2.0",
            "Filtering must preserve original evidence"
        );
    }

    #[test]
    fn other_counts_include_new_and_oversized_values_despite_option_search_and_paging() {
        let service = protocol_facet_fixture();
        let traces = crate::traces::TraceRegistry::default();
        // Other is a predicate, not a snapshot of the currently observed methods.
        let searched = TrafficFacetInput {
            dimension: TrafficDimension::Column(TrafficColumn::Method),
            search: Some("GET".into()),
            query: SessionQueryInput {
                filter_groups: vec![exact_group(
                    TrafficColumn::Method,
                    vec![TrafficFilterValue::Other],
                )],
                ..Default::default()
            },
            include_values: vec![TrafficFilterValue::Other],
            offset: 0,
            limit: Some(1),
        };
        for (id, method) in [(8, "PROPFIND".to_owned()), (9, "X".repeat(300))] {
            service.catalog().apply(started(id));
            observe_request(
                &service,
                id,
                2,
                transmog_core::observe::ExchangeBoundary::ClientRequest,
                &method,
                transmog_core::HeaderBlock::default(),
            );
        }
        assert_eq!(
            matching_ids(&service, &searched.query, &traces, None)
                .unwrap()
                .len(),
            2
        );
        let page = facet_counts(&service, &searched, &traces, None).unwrap();
        assert_eq!(page.included_options[0].count, 2);
        assert_eq!(page.omitted_entries, 0);
        let mut exact = searched;
        exact.search = Some("x".repeat(300));
        let options = facet_counts(&service, &exact, &traces, None)
            .unwrap()
            .options;
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].count, 1);
    }

    #[test]
    fn other_covers_extensions_without_conflating_missing_or_measured_values() {
        let service = facet_fixture();
        let traces = crate::traces::TraceRegistry::default();
        let rows = ordered_rows(&service, &SessionQueryInput::default(), &traces, None)
            .unwrap()
            .0;
        let mut row = rows[0].clone();
        for (dimension, expected) in [
            (TrafficDimension::Column(TrafficColumn::Method), false),
            (TrafficDimension::Column(TrafficColumn::Status), false),
            (TrafficDimension::Column(TrafficColumn::State), false),
            (TrafficDimension::Facet(TrafficFacet::TrafficType), false),
            (
                TrafficDimension::Facet(TrafficFacet::FetchDestination),
                false,
            ),
        ] {
            assert_eq!(
                TrafficFilterGroup {
                    saved_values: Vec::new(),
                    selection_mode: TrafficSelectionMode::default(),
                    dimension,
                    values: vec![TrafficFilterValue::Other]
                }
                .matches(&row),
                expected
            );
        }
        row.protocol = "Future/1".into();
        assert!(
            exact_group(TrafficColumn::Protocol, vec![TrafficFilterValue::Other]).matches(&row)
        );
        row.protocol = "Unavailable".into();
        assert!(
            !exact_group(TrafficColumn::Protocol, vec![TrafficFilterValue::Other]).matches(&row)
        );
        assert!(
            exact_group(
                TrafficColumn::Protocol,
                vec![TrafficFilterValue::Unavailable]
            )
            .matches(&row)
        );
        row.method = "—".into();
        assert!(!exact_group(TrafficColumn::Method, vec![TrafficFilterValue::Other]).matches(&row));
        assert!(
            exact_group(TrafficColumn::Method, vec![TrafficFilterValue::Unavailable]).matches(&row)
        );
        row.method = "PROPFIND".into();
        row.status = Some(700);
        row.fetch_destination = Some("future-destination".into());
        row.terminal = "future-state";
        for dimension in [
            TrafficDimension::Column(TrafficColumn::Method),
            TrafficDimension::Column(TrafficColumn::Status),
            TrafficDimension::Column(TrafficColumn::State),
            TrafficDimension::Facet(TrafficFacet::FetchDestination),
        ] {
            assert!(
                TrafficFilterGroup {
                    saved_values: Vec::new(),
                    selection_mode: TrafficSelectionMode::default(),
                    dimension,
                    values: vec![TrafficFilterValue::Other]
                }
                .matches(&row)
            );
        }
        row.status = None;
        assert!(!exact_group(TrafficColumn::Status, vec![TrafficFilterValue::Other]).matches(&row));
        assert!(
            facets::prepare_groups(&[exact_group(
                TrafficColumn::Duration,
                vec![TrafficFilterValue::Other]
            )])
            .is_err()
        );
        // App-owned protocol fallbacks are canonical, with no enum-name alias table.
        for (version, label) in [
            (HttpLegVersion::Http1, "HTTP/1.1"),
            (HttpLegVersion::Http2, "HTTP/2"),
            (HttpLegVersion::Http3, "HTTP/3"),
        ] {
            assert_eq!(
                crate::inspector::message_protocol(
                    &transmog_core::performance::PerformanceEvidence::default(),
                    "client-request",
                    version
                ),
                label
            );
        }
    }

    #[test]
    fn typed_alternatives_share_scope_across_pages_ids_views_and_timeline() {
        let service = facet_fixture();
        let traces = crate::traces::TraceRegistry::default();
        let registry = Arc::new(Mutex::new(CursorRegistry::default()));
        let query = SessionQueryInput {
            limit: Some(2),
            filter_groups: vec![
                exact_group(
                    TrafficColumn::Status,
                    vec![
                        TrafficFilterValue::StatusFamily(2),
                        TrafficFilterValue::Number("404".into()),
                    ],
                ),
                exact_group(
                    TrafficColumn::Method,
                    vec![TrafficFilterValue::Text("get".into())],
                ),
            ],
            ..Default::default()
        };
        let page = query_sessions(&service, &registry, query.clone()).unwrap();
        assert_eq!(
            (page.total_matched, page.retained_count, page.sessions.len()),
            (175, 350, 2)
        );
        let ids = matching_ids(&service, &query, &traces, None).unwrap();
        assert_eq!(ids.len(), 175);
        let views = Mutex::new(TrafficViews::default());
        let view = traffic_view(&service, &views, &query, &traces, None).unwrap();
        assert_eq!(ids, view.ids);
        assert_eq!(
            traffic_timeline_rows(&service, &views, &view.id, 0, 2048, &traces)
                .unwrap()
                .len(),
            175
        );
        let restricted = ids.iter().take(5).cloned().collect();
        assert_eq!(
            matching_ids(&service, &query, &traces, Some(&restricted))
                .unwrap()
                .len(),
            5
        );
        let mut query = query;
        query.filters.push(SessionColumnFilter {
            column: TrafficColumn::Status,
            operator: FilterOperator::Minimum,
            value: "400".into(),
        });
        assert!(
            matching_ids(&service, &query, &traces, None)
                .unwrap()
                .is_empty(),
            "legacy constraints retain AND semantics"
        );
    }

    #[test]
    fn facet_counts_exclude_own_dimension_and_use_all_retained_search_matches() {
        let service = facet_fixture();
        let traces = crate::traces::TraceRegistry::default();
        let request = TrafficFacetInput {
            include_values: vec![],
            dimension: TrafficDimension::Column(TrafficColumn::Status),
            search: None,
            offset: 0,
            limit: Some(512),
            query: SessionQueryInput {
                limit: Some(1),
                offset: Some(300),
                search: Some("example.test".into()),
                filters: vec![SessionColumnFilter {
                    column: TrafficColumn::Status,
                    operator: FilterOperator::Maximum,
                    value: "100".into(),
                }],
                filter_groups: vec![
                    exact_group(
                        TrafficColumn::Status,
                        vec![TrafficFilterValue::Number("500".into())],
                    ),
                    exact_group(
                        TrafficColumn::Method,
                        vec![TrafficFilterValue::Text("GET".into())],
                    ),
                ],
                ..Default::default()
            },
        };
        let page = facet_counts(&service, &request, &traces, None).unwrap();
        assert_eq!(page.matching_entries, 175);
        assert!(page.options.iter().any(|option| option.value
            == TrafficFilterValue::Number("200".into())
            && option.count == 175));
        assert!(page.options.iter().any(|option| option.value
            == TrafficFilterValue::StatusFamily(2)
            && option.count == 175));
        assert!(
            !page
                .options
                .iter()
                .any(|option| option.value == TrafficFilterValue::Number("404".into()))
        );
        let subset = [
            format!("{:032x}", 2),
            format!("{:032x}", 4),
            format!("{:032x}", 5),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            facet_counts(&service, &request, &traces, Some(&subset))
                .unwrap()
                .matching_entries,
            2
        );
        let mut empty = request.clone();
        empty.query.search = Some("no such host".into());
        let zero = facet_counts(&service, &empty, &traces, None).unwrap();
        assert_eq!(zero.matching_entries, 0);
        assert_eq!(zero.options, [] as [crate::TrafficFacetOption; 0]);
        let mut paged = request;
        paged.dimension = TrafficDimension::Column(TrafficColumn::Path);
        paged.query.filters.clear();
        paged.query.filter_groups.clear();
        paged.limit = Some(2);
        let first = facet_counts(&service, &paged, &traces, None).unwrap();
        assert_eq!(
            (first.total_options, first.options.len(), first.next_offset),
            (350, 2, Some(2))
        );
        paged.offset = 2;
        let second = facet_counts(&service, &paged, &traces, None).unwrap();
        assert_ne!(first.options, second.options);
        paged.search = Some("/350".into());
        paged.offset = 0;
        assert_eq!(
            facet_counts(&service, &paged, &traces, None)
                .unwrap()
                .total_options,
            1
        );
    }

    #[test]
    fn typed_status_families_zero_missing_and_bounds_are_distinct() {
        let service = facet_fixture();
        let traces = crate::traces::TraceRegistry::default();
        let query = SessionQueryInput {
            filter_groups: vec![exact_group(
                TrafficColumn::Status,
                vec![
                    TrafficFilterValue::StatusFamily(4),
                    TrafficFilterValue::Number("200".into()),
                ],
            )],
            ..Default::default()
        };
        assert_eq!(
            matching_ids(&service, &query, &traces, None).unwrap().len(),
            350
        );
        let mut zero = SessionQueryInput {
            filter_groups: vec![exact_group(
                TrafficColumn::ResponseBytes,
                vec![TrafficFilterValue::Number("0".into())],
            )],
            ..Default::default()
        };
        assert_eq!(
            matching_ids(&service, &zero, &traces, None).unwrap().len(),
            350
        );
        zero.filter_groups[0].values = vec![TrafficFilterValue::Unavailable];
        assert_eq!(
            matching_ids(&service, &zero, &traces, None).unwrap(),
            [] as [std::string::String; 0]
        );
        zero.filter_groups[0] = exact_group(
            TrafficColumn::ContentType,
            vec![TrafficFilterValue::Unavailable],
        );
        assert_eq!(
            matching_ids(&service, &zero, &traces, None).unwrap().len(),
            350
        );
        zero.filter_groups.push(zero.filter_groups[0].clone());
        assert!(matching_ids(&service, &zero, &traces, None).is_err());
        zero.filter_groups.truncate(1);
        zero.filter_groups[0].values = vec![TrafficFilterValue::StatusFamily(6)];
        assert!(matching_ids(&service, &zero, &traces, None).is_err());
        zero.filter_groups[0] = exact_group(
            TrafficColumn::Status,
            (100..229)
                .map(|status| TrafficFilterValue::Number(status.to_string()))
                .collect(),
        );
        assert!(matching_ids(&service, &zero, &traces, None).is_err());
        zero.filter_groups[0] = exact_group(
            TrafficColumn::Status,
            (100..200)
                .map(|status| TrafficFilterValue::Number(status.to_string()))
                .collect(),
        );
        assert!(
            matching_ids(&service, &zero, &traces, None)
                .unwrap()
                .is_empty(),
            "one hundred checkboxes are one bounded dimension"
        );
        let legacy: SessionQueryInput = serde_json::from_value(
            serde_json::json!({"filters":[{"column":"status","operator":"minimum","value":"200"}]}),
        )
        .unwrap();
        assert!(legacy.filter_groups.is_empty());
        assert_eq!(
            matching_ids(&service, &legacy, &traces, None)
                .unwrap()
                .len(),
            350
        );
    }

    #[test]
    fn traffic_type_is_independent_of_http_version_and_lifecycle() {
        use transmog_core::stream::{StreamProtocol, StreamState, StreamStatus};
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for id in 1..=4 {
            service.catalog().apply(started(id));
            if id <= 3 {
                let state = StreamState {
                    protocol: if id == 3 {
                        StreamProtocol::Sse
                    } else {
                        StreamProtocol::WebSocket
                    },
                    status: StreamStatus::Open,
                    at_millis: 1000,
                    reason: None,
                };
                service.catalog().apply(ObserverEvent {
                    exchange_id: ExchangeId(id),
                    sequence: 2,
                    kind: ObserverEventKind::StreamState(state.clone()),
                });
                if id == 2 {
                    service.catalog().apply(ObserverEvent {
                        exchange_id: ExchangeId(id),
                        sequence: 3,
                        kind: ObserverEventKind::Performance(
                            transmog_core::performance::PerformanceEvidence {
                                protocols: vec![transmog_core::performance::ProtocolObservation {
                                    boundary: "client-request".into(),
                                    version: "HTTP/2".into(),
                                    reason: None,
                                }],
                                ..Default::default()
                            },
                        ),
                    });
                }
                if id == 1 {
                    service.catalog().apply(ObserverEvent {
                        exchange_id: ExchangeId(id),
                        sequence: 3,
                        kind: ObserverEventKind::StreamState(StreamState {
                            status: StreamStatus::Closed,
                            at_millis: 3000,
                            ..state
                        }),
                    });
                }
            }
        }
        let query = SessionQueryInput {
            filter_groups: vec![TrafficFilterGroup {
                saved_values: Vec::new(),
                selection_mode: TrafficSelectionMode::default(),
                dimension: TrafficDimension::Facet(TrafficFacet::TrafficType),
                values: vec![TrafficFilterValue::Text("websocket".into())],
            }],
            ..Default::default()
        };
        let rows = ordered_rows(
            &service,
            &query,
            &crate::traces::TraceRegistry::default(),
            None,
        )
        .unwrap()
        .0;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].terminal, "completed");
        assert_eq!(rows[1].protocol, "HTTP/2");
    }

    #[test]
    fn stream_duration_preserves_http_waterfall_and_import_boundaries() {
        use transmog_core::performance::{Milestone, TimingPoint};
        use transmog_core::stream::{StreamProtocol, StreamState, StreamStatus};
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        service.catalog().apply(started(1));
        let mut snapshot = service.catalog().get(ExchangeId(1)).unwrap();
        snapshot.performance.points = vec![
            TimingPoint {
                milestone: Milestone::RequestHeaders,
                unix_millis: 1000,
                offset_micros: 0,
            },
            TimingPoint {
                milestone: Milestone::ResponseHeaders,
                unix_millis: 1002,
                offset_micros: 2500,
            },
            TimingPoint {
                milestone: Milestone::ExchangeDone,
                unix_millis: 1005,
                offset_micros: 5750,
            },
        ];
        let state = StreamState {
            protocol: StreamProtocol::WebSocket,
            status: StreamStatus::Connecting,
            at_millis: 1000,
            reason: None,
        };
        snapshot.stream_history.observe_state(&state, false);
        snapshot.stream = Some(state.clone());
        snapshot.imported = true;
        let row = summarize(&snapshot, SystemTime::now(), false);
        assert_eq!(row.duration_ms, None);
        assert_eq!(row.http_duration_ms, Some(5));
        let open = StreamState {
            status: StreamStatus::Open,
            at_millis: 2000,
            ..state
        };
        snapshot.stream_history.observe_state(&open, false);
        snapshot.stream = Some(open.clone());
        let first = summarize(&snapshot, SystemTime::now(), false);
        assert_eq!(first.duration_ms, None);
        assert_eq!(first.stream_lifetime.unwrap().boundary, "open-at-capture");
        snapshot.stream_history.observed_until = Some(7000);
        snapshot.stream_history.elapsed_millis = Some(5000);
        let row = summarize(&snapshot, SystemTime::now(), false);
        assert_eq!(row.duration_ms, Some(5000));
        assert_eq!(row.response_headers_ms, Some(2));
        assert_eq!(
            timeline_row(
                &snapshot,
                SystemTime::now(),
                &crate::traces::TraceRegistry::default()
            )
            .duration_micros,
            Some(5750)
        );
        let later = SystemTime::now() + std::time::Duration::from_hours(24 * 365);
        assert_eq!(summarize(&snapshot, later, false).duration_ms, Some(5000));
        for status in [
            StreamStatus::Closed,
            StreamStatus::Failed,
            StreamStatus::Interrupted,
        ] {
            let mut ended = snapshot.clone();
            let state = StreamState {
                status,
                at_millis: 9000,
                ..open.clone()
            };
            ended.stream_history.observe_state(&state, false);
            ended.stream = Some(state);
            let summary = crate::streams::StreamSummary::from_snapshot(&ended).unwrap();
            assert_eq!(summary.lifetime.duration_ms, Some(7000));
            assert_eq!(summary.lifetime.ended_at, Some(9000));
            assert!(!summary.lifetime.live);
        }
    }
    #[test]
    fn every_selectable_facet_option_roundtrips_and_omissions_are_explicit() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let traces = crate::traces::TraceRegistry::default();
        for id in 1..=3 {
            let mut event = started(id);
            if id == 1
                && let ObserverEventKind::ExchangeStarted { metadata } = &mut event.kind
            {
                let mut target = metadata.original_target.as_target().clone();
                target.path = format!("/{}", "x".repeat(300));
                Arc::make_mut(metadata).original_target =
                    transmog_core::intercept::OriginalTarget::new(target);
            }
            service.catalog().apply(event);
            if id > 1 {
                observe_request(
                    &service,
                    id,
                    2,
                    transmog_core::observe::ExchangeBoundary::ClientRequest,
                    "GET",
                    transmog_core::HeaderBlock::from_fields(vec![
                        transmog_core::HeaderField::try_new(
                            "Sec-Fetch-Dest",
                            if id == 2 {
                                "future-destination"
                            } else {
                                "DOCUMENT"
                            },
                        )
                        .unwrap(),
                    ]),
                );
            }
        }
        for dimension in [
            TrafficDimension::Column(TrafficColumn::Url),
            TrafficDimension::Column(TrafficColumn::Path),
            TrafficDimension::Facet(TrafficFacet::FetchDestination),
        ] {
            let request = TrafficFacetInput {
                include_values: vec![],
                query: SessionQueryInput::default(),
                dimension,
                search: None,
                offset: 0,
                limit: None,
            };
            let page = facet_counts(&service, &request, &traces, None).unwrap();
            assert_eq!(page.matching_entries, 3);
            let is_destination =
                dimension == TrafficDimension::Facet(TrafficFacet::FetchDestination);
            assert_eq!(page.omitted_entries, 0);
            assert_eq!(
                page.options
                    .iter()
                    .map(|option| option.count)
                    .sum::<usize>(),
                if is_destination { 4 } else { 3 }
            );
            for option in page.options {
                let query = SessionQueryInput {
                    filter_groups: vec![TrafficFilterGroup {
                        saved_values: Vec::new(),
                        selection_mode: TrafficSelectionMode::default(),
                        dimension,
                        values: vec![option.value],
                    }],
                    ..Default::default()
                };
                assert_eq!(
                    matching_ids(&service, &query, &traces, None).unwrap().len(),
                    option.count
                );
            }
        }
    }
    #[test]
    fn explicit_facet_counts_ignore_option_search_and_paging_but_keep_scope() {
        let service = facet_fixture();
        let traces = crate::traces::TraceRegistry::default();
        let request = TrafficFacetInput {
            query: SessionQueryInput {
                search: Some("example.test".into()),
                filter_groups: vec![exact_group(
                    TrafficColumn::Method,
                    vec![TrafficFilterValue::Text("GET".into())],
                )],
                ..Default::default()
            },
            dimension: TrafficDimension::Column(TrafficColumn::Status),
            search: Some("nothing".into()),
            offset: 500,
            limit: Some(1),
            include_values: vec![
                TrafficFilterValue::Number("200".into()),
                TrafficFilterValue::Number("404".into()),
                TrafficFilterValue::Unavailable,
            ],
        };
        let page = facet_counts(&service, &request, &traces, None).unwrap();
        assert_eq!(page.options, [] as [crate::TrafficFacetOption; 0]);
        assert_eq!(page.matching_entries, 175);
        assert!(
            page.included_options
                .iter()
                .any(|option| option.key == "number:200" && option.count == 175)
        );
        assert!(
            page.included_options
                .iter()
                .any(|option| option.key == "number:404" && option.count == 0)
        );
        assert!(
            page.included_options
                .iter()
                .any(|option| option.key == "unavailable" && option.count == 0)
        );
        let mut invalid = request;
        invalid.include_values = vec![TrafficFilterValue::Text("200".into())];
        assert!(facet_counts(&service, &invalid, &traces, None).is_err());
        let mut many = invalid;
        many.include_values = (100..400)
            .map(|n| TrafficFilterValue::Number(n.to_string()))
            .collect();
        assert_eq!(
            facet_counts(&service, &many, &traces, None)
                .unwrap()
                .included_options
                .len(),
            300
        );
    }

    #[test]
    fn stream_bytes_are_nullable_decoded_totals_separate_from_http_and_missing_time() {
        use transmog_core::stream::{StreamProtocol, StreamState, StreamStatus};
        let service = facet_fixture();
        let mut snapshot = service.catalog().get(ExchangeId(1)).unwrap();
        let http = summarize(&snapshot, SystemTime::now(), false);
        assert_eq!(http.stream_sent, None);
        snapshot.stream = Some(StreamState {
            protocol: StreamProtocol::WebSocket,
            status: StreamStatus::Open,
            at_millis: 1000,
            reason: None,
        });
        let unknown = summarize(&snapshot, SystemTime::now(), false);
        assert_eq!((unknown.stream_sent, unknown.stream_received), (None, None));
        assert!(
            !exact_group(
                TrafficColumn::StreamSent,
                vec![TrafficFilterValue::Number("0".into())]
            )
            .matches(&unknown)
        );
        assert!(
            exact_group(
                TrafficColumn::StreamSent,
                vec![TrafficFilterValue::Unavailable]
            )
            .matches(&unknown)
        );
        snapshot.stream_history.client_bytes_known = true;
        snapshot.stream_history.server_bytes_known = true;
        snapshot.stream_history.client_bytes = 17;
        snapshot.stream_history.server_bytes = 31;
        let row = summarize(&snapshot, SystemTime::now(), false);
        assert_eq!((row.stream_sent, row.stream_received), (Some(17), Some(31)));
        assert_eq!(
            (row.request_bytes, row.response_bytes),
            (http.request_bytes, http.response_bytes)
        );
        snapshot.imported = true;
        assert_eq!(
            summarize(&snapshot, SystemTime::now(), false).stream_sent,
            Some(17)
        );
        let mut zero = row.clone();
        zero.stream_sent = Some(0);
        zero.started_at = 0;
        assert_eq!(numeric_value(&zero, TrafficColumn::StartedAt), None);
        assert!(
            exact_group(
                TrafficColumn::StreamSent,
                vec![TrafficFilterValue::Number("0".into())]
            )
            .matches(&zero)
        );
        assert!(
            !exact_group(
                TrafficColumn::StreamSent,
                vec![TrafficFilterValue::Unavailable]
            )
            .matches(&zero)
        );
        assert!(
            exact_group(
                TrafficColumn::StreamSent,
                vec![TrafficFilterValue::Unavailable]
            )
            .matches(&http)
        );
        let mut rows = vec![http, row, zero];
        sort_rows(
            &mut rows,
            &SessionSort {
                column: TrafficColumn::StreamSent,
                direction: SortDirection::Descending,
            },
        );
        assert_eq!(
            rows.iter().map(|row| row.stream_sent).collect::<Vec<_>>(),
            vec![Some(17), Some(0), None]
        );
    }
    fn saved_selection_fixture() -> ApplicationSessionService {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        for (index, (host, method)) in [
            ("api.example.test", "GET"),
            ("api.example.test", "POST"),
            ("cdn.domain.example", "GET"),
            ("eu.cdn.domain.example", "GET"),
            ("domain.example", "POST"),
            ("otherdomain.example", "GET"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = index as u128 + 1;
            let mut event = started(id);
            if let ObserverEventKind::ExchangeStarted { metadata } = &mut event.kind {
                let mut target = metadata.original_target.as_target().clone();
                target.host = host.into();
                target.authority = host.into();
                Arc::make_mut(metadata).original_target =
                    transmog_core::intercept::OriginalTarget::new(target);
            }
            service.catalog().apply(event);
            observe_request(
                &service,
                id,
                2,
                transmog_core::observe::ExchangeBoundary::ClientRequest,
                method,
                transmog_core::HeaderBlock::default(),
            );
        }
        service
    }
    #[test]
    fn saved_host_selections_share_preview_list_timeline_and_id_predicates() {
        use TrafficSelectionMode::{Both, Either, IgnoreSaved};
        let service = saved_selection_fixture();
        let traces = crate::traces::TraceRegistry::default();
        let base = vec![
            TrafficFilterValue::Text("API.EXAMPLE.TEST.".into()),
            TrafficFilterValue::HostSubdomains("DOMAIN.EXAMPLE.".into()),
        ];
        for (mode, picked, add_apex, expected) in [
            (Either, None, false, 5),
            (Either, None, true, 5),
            (Either, Some("domain.example"), false, 5),
            (Both, Some("domain.example"), false, 1),
            (Both, Some("domain.example"), true, 1),
            (Both, Some("otherdomain.example"), false, 0),
            (Both, Some("cdn.domain.example"), false, 1),
            (Either, Some("cdn.domain.example"), false, 5),
            (IgnoreSaved, Some("domain.example"), false, 1),
            (IgnoreSaved, None, false, 6),
        ] {
            let mut saved = base.clone();
            if add_apex {
                saved.push(TrafficFilterValue::Text("domain.example".into()));
            }
            let query = SessionQueryInput {
                filter_groups: vec![TrafficFilterGroup {
                    dimension: TrafficDimension::Column(TrafficColumn::Host),
                    values: picked
                        .map_or_default(|value| vec![TrafficFilterValue::Text(value.into())]),
                    saved_values: saved,
                    selection_mode: mode,
                }],
                limit: Some(1),
                ..Default::default()
            };
            let ids = matching_ids(&service, &query, &traces, None).unwrap();
            assert_eq!(ids.len(), expected);
            let request = TrafficFacetInput {
                query: query.clone(),
                dimension: TrafficDimension::Column(TrafficColumn::Host),
                search: Some("other".into()),
                include_values: base.clone(),
                offset: 0,
                limit: Some(1),
            };
            let page = facet_counts(&service, &request, &traces, None).unwrap();
            assert_eq!((page.draft_entries, page.matching_entries), (expected, 6));
            assert_eq!(
                page.included_options
                    .iter()
                    .map(|option| option.count)
                    .sum::<usize>(),
                5
            );
            let views = Arc::new(Mutex::new(TrafficViews::default()));
            let view = traffic_view(&service, &views, &query, &traces, None).unwrap();
            assert_eq!(view.page.total_matched, expected);
            let timeline =
                traffic_timeline_rows(&service, &views, &view.id, 0, 100, &traces).unwrap();
            assert_eq!(timeline.len(), expected);
        }
        let query = SessionQueryInput {
            filter_groups: vec![TrafficFilterGroup {
                dimension: TrafficDimension::Column(TrafficColumn::Host),
                values: vec![],
                saved_values: base,
                selection_mode: TrafficSelectionMode::Either,
            }],
            filters: vec![SessionColumnFilter {
                column: TrafficColumn::Host,
                operator: FilterOperator::Contains,
                value: "cdn".into(),
            }],
            ..Default::default()
        };
        assert_eq!(
            matching_ids(&service, &query, &traces, None).unwrap().len(),
            2
        );
    }
}
