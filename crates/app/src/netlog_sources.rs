//! Source labels and timing for the recorded event browser. This is independent
//! of request ownership: a socket reference is not proof that a request ran.
use super::{
    NetlogEvent, NetlogEventQuery, NetlogField, NetlogSummarySource, Reader, Request, Requests,
    serialize_source_id,
};
use crate::AppError;
use crate::traces::json::netlog_store::check;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};

const MAX_LABELS: usize = 8;
const MAX_RELATED: usize = 32;

#[derive(Debug, Default)]
struct Source {
    kind: Arc<str>,
    trace: Option<Box<TraceIdentity>>,
    mixed_identity: bool,
    has_untimed: bool,
    active: bool,
    first_record: usize,
    created: Option<f64>,
    first_time: Option<f64>,
    // A single timestamp establishes a start, but no measured interval.
    last_time: Option<f64>,
    count: usize,
    details: Option<Box<SourceDetails>>,
}

// Most short-lived sources have no names, outcomes or links. Keep those
// allocations out of the per-source timing and identity index.
#[derive(Debug, Default)]
struct SourceDetails {
    hosts: Vec<String>,
    address: Option<String>,
    failure: Option<String>,
    outcome: Option<String>,
    related: Vec<u64>,
    limited: bool,
    via: Option<u64>,
}

impl Source {
    fn details(&self) -> &SourceDetails {
        static EMPTY: LazyLock<SourceDetails> = LazyLock::new(SourceDetails::default);
        self.details.as_deref().unwrap_or(&EMPTY)
    }

    fn details_mut(&mut self) -> &mut SourceDetails {
        self.details.get_or_insert_default()
    }

    fn sort_id(&self, id: u64) -> Result<u64, &str> {
        self.original_id().map_or(Ok(id), |original| {
            super::numeric_source_id(original).ok_or(original)
        })
    }

    fn creation(&self) -> Option<f64> {
        self.created
            .filter(|&tick| self.first_time.is_none_or(|first| tick <= first))
    }

    fn start(&self) -> Option<f64> {
        self.creation().or(self.first_time)
    }
}

// Ordinary NetLogs use the numeric source ID directly. Only normalized trace
// tracks need a separate filter value and a process-scoped display label.
#[derive(Debug)]
struct TraceIdentity {
    original: String,
    display: String,
}

impl Source {
    fn original_id(&self) -> Option<&str> {
        self.trace.as_ref().map(|trace| trace.original.as_str())
    }

    fn display_id(&self) -> Option<String> {
        self.trace.as_ref().map(|trace| trace.display.clone())
    }

    fn record_hosts(&mut self, event: &NetlogEvent) {
        for host in event.fields.iter().filter(|f| f.label == "Host") {
            let info = self.details_mut();
            if info.hosts.contains(&host.value) {
                continue;
            }
            if info.hosts.len() == MAX_LABELS {
                info.limited = true;
                break;
            }
            info.hosts.push(host.value.clone());
        }
    }
}

#[derive(Debug, Default)]
struct Span {
    begin: usize,
    ambiguous: bool,
    time: Option<f64>,
    host: Option<String>,
    address: Option<String>,
}

// Pair lifetimes at import so incomplete sockets never enter either list.
// A zoom can then seek to its first bin without rebuilding a list of edges.
#[derive(Debug, Default)]
struct SocketLifetimes {
    opened: Vec<f64>,
    closed: Vec<f64>,
}

impl SocketLifetimes {
    fn record(&mut self, start: Option<f64>, end: Option<f64>) {
        if let Some((start, end)) = start.zip(end)
            && start < end
        {
            self.opened.push(start);
            self.closed.push(end);
        }
    }

    fn peak(
        &self,
        start: f64,
        stop: f64,
        check: &impl Fn() -> Result<(), AppError>,
    ) -> Result<u64, AppError> {
        // Half-open lifetimes. Count sockets spanning the left edge, then
        // sample only at opens, applying any closes at the same tick first.
        let mut opened = self.opened.partition_point(|&t| t <= start);
        let mut closed = self.closed.partition_point(|&t| t <= start);
        let mut peak = opened - closed;
        while let Some(&time) = self.opened.get(opened).filter(|&&t| t < stop) {
            if opened.is_multiple_of(1024) {
                check()?;
            }
            while self.closed.get(closed).is_some_and(|&t| t <= time) {
                if closed.is_multiple_of(1024) {
                    check()?;
                }
                closed += 1;
            }
            opened += 1;
            peak = peak.max(opened - closed);
        }
        Ok(peak as u64)
    }
}

#[derive(Debug, Default)]
struct SpanIndex {
    // Only pairs for diagnostic operations, never payloads or raw URLs.
    pairs: HashMap<usize, Span>,
    open: HashMap<(u64, String, Option<i64>), Vec<Span>>,
    // Keep the source until ordering is final so replay can replace a
    // provisional lifetime without counting it twice.
    sockets: Vec<(u64, f64, f64)>,
}

#[derive(Debug, Default)]
pub(crate) struct SourceIndex {
    rows: BTreeMap<u64, Source>,
    kinds: HashSet<Arc<str>>,
    mixed_clocks: bool,
    spans: SpanIndex,
    reordered: BTreeSet<u64>,
    bindings: Vec<(u64, u64)>,
    socket_lifetimes: SocketLifetimes,
    pub(crate) start: Option<f64>,
    pub(crate) end: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Related {
    #[serde(serialize_with = "serialize_source_id")]
    source_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_display_id: Option<String>,
    source_type: String,
    host: Option<String>,
    address: Option<String>,
    outcome: Option<String>,
    start_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SourceInfo {
    active: bool,
    hosts: Vec<String>,
    #[serde(serialize_with = "super::serialize_optional_source_id")]
    via: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    via_display_id: Option<String>,
    address: Option<String>,
    failure: Option<String>,
    outcome: Option<String>,
    count: usize,
    created_ms: Option<f64>,
    start_ms: Option<f64>,
    end_ms: Option<f64>,
    related: Vec<Related>,
    hops: Vec<Hop>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    matching_request_ids: Vec<String>,
    limited: bool,
}

// Different records on a source can satisfy different terms. Prefer the
// steps explaining all request-specific terms. If there is no common step,
// show each contributing step. Event-only terms do not select a redirect.
pub(super) struct StepFilter<'a> {
    terms: Vec<String>,
    outcome: Option<&'a str>,
}

impl<'a> StepFilter<'a> {
    pub(super) fn new(query: &'a NetlogEventQuery) -> Self {
        let terms = query
            .search
            .iter()
            .chain(query.window.iter().flat_map(|window| &window.terms))
            .map(|term| term.trim().to_lowercase())
            .filter(|term| !term.is_empty())
            .collect();
        Self {
            terms,
            outcome: query.request_outcome.as_deref(),
        }
    }

    fn matching<'r>(
        &self,
        hops: &'r [Request],
        available: &impl Fn(&str) -> bool,
    ) -> impl Iterator<Item = &'r Request> {
        // One bit for each step the source pane can display.
        const { assert!(MAX_RELATED <= u64::BITS as usize) }
        let outcome = self.outcome;
        let mut eligible = 0_u64;
        let mut any = 0_u64;
        let mut common = u64::MAX;
        let visible = hops.iter().take(MAX_RELATED).enumerate();
        for (i, hop) in visible.clone() {
            if outcome.is_none_or(|kind| hop.result_kind == kind) {
                eligible |= 1 << i;
            }
        }
        for term in &self.terms {
            let mut matched = 0_u64;
            for (i, hop) in visible.clone() {
                if eligible & (1 << i) == 0 {
                    continue;
                }
                let (context, linked) = super::match_request(hop, term, available);
                if context || linked {
                    matched |= 1 << i;
                }
            }
            if matched != 0 {
                common &= matched;
                any |= matched;
            }
        }
        let selected = if any == 0 && outcome.is_some() {
            eligible
        } else if any == 0 || common == 0 {
            any
        } else {
            common
        };
        visible.filter_map(move |(i, hop)| (selected & (1 << i) != 0).then_some(hop))
    }
}

#[derive(Clone, Copy)]
struct RankedSource {
    id: u64,
    record: usize,
}

impl SourceInfo {
    pub(super) fn mark_window_steps(
        &mut self,
        filter: &StepFilter<'_>,
        hops: &[Request],
        available: &impl Fn(&str) -> bool,
    ) {
        self.matching_request_ids = filter
            .matching(hops, available)
            .map(|r| r.original.clone())
            .collect();
    }

    // Use the full request matches even when a path is shortened for display.
    pub(super) fn mark_matching_steps(&mut self, matches: &super::RequestMatches<'_>) {
        self.matching_request_ids = self
            .hops
            .iter()
            .map(|hop| &hop.original_id)
            .filter(|id| {
                matches.context.contains(id.as_str()) || matches.direct.contains(id.as_str())
            })
            .cloned()
            .collect();
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Hop {
    destination: String,
    result_kind: &'static str,
    final_error: Option<usize>,
    original_id: String,
    host: Option<String>,
    status: Option<u16>,
    available: bool,
}

// Keep the method and resource name visible, and signal omitted text.
pub(super) fn destination_label(value: &str) -> String {
    let mut chars = value.char_indices();
    if let Some((prefix, _)) = chars.nth(128)
        && let Some((tail, _)) = chars.nth_back(126)
        && chars.next().is_some()
    {
        return format!("{}…{}", &value[..prefix], &value[tail..]);
    }
    value.to_owned()
}

fn field(event: &NetlogEvent, label: &str) -> Option<String> {
    event
        .fields
        .iter()
        .find(|f| f.label == label)
        .map(|f| f.value.clone())
}

// Projected fields are deduplicated. Multiple values for a label cannot
// identify a single host or endpoint for the other half of an operation.
fn unique_field<'a>(event: &'a NetlogEvent, label: &str) -> Option<&'a String> {
    let mut fields = event.fields.iter().filter(|f| f.label == label);
    let first = fields.next()?;
    fields.next().is_none().then_some(&first.value)
}

fn attempt_address(event: &NetlogEvent) -> Option<&String> {
    // A TCP_CONNECT address list contains candidates. Each actual attempt
    // records its own endpoint on TCP_CONNECT_ATTEMPT.
    unique_field(event, "Remote address").or_else(|| {
        if event.event_type == "TCP_CONNECT_ATTEMPT" {
            unique_field(event, "Address")
        } else {
            None
        }
    })
}

fn link(row: &mut Source, id: u64) {
    let info = row.details_mut();
    if !info.related.contains(&id) {
        if info.related.len() < MAX_RELATED {
            info.related.push(id);
        } else {
            info.limited = true;
        }
    }
}

fn single_host(row: &Source) -> Option<&String> {
    match row.details().hosts.as_slice() {
        [host] => Some(host),
        _ => None,
    }
}

// Request origins can differ from the socket peer (proxying, coalescing).
// Present only the requests already associated by the setup window.
fn add_related_hosts<'a>(
    fields: &mut Vec<NetlogField>,
    requests: &Requests,
    ids: impl Iterator<Item = &'a String>,
) {
    if fields
        .iter()
        .any(|f| matches!(f.label.as_str(), "Host" | "Related host" | "Source host"))
    {
        return;
    }
    let mut hosts = Vec::new();
    for host in ids.filter_map(|id| requests.get(id)?.host.as_ref()) {
        if !hosts.contains(&host) {
            fields.push(NetlogField {
                label: "Related host".into(),
                value: host.clone(),
            });
            hosts.push(host);
            if hosts.len() == MAX_LABELS {
                break;
            }
        }
    }
}

fn update_outcome(
    row: &mut Source,
    event: &NetlogEvent,
    span: Option<&Span>,
    net_error: Option<i64>,
) {
    if event.failed {
        if row.details().outcome.as_deref() == Some("Pending") {
            row.details_mut().outcome = None;
        }
        let failure = field(event, "Network error")
            .or_else(|| field(event, "Failure"))
            .or_else(|| {
                field(event, "DNS response code").map(|code| super::dns_response_label(&code))
            })
            .or_else(|| field(event, "OS error").map(|n| format!("OS error {n}")))
            .unwrap_or_else(|| "Failure recorded".into());
        // A later successful attempt may use a different address. Use only
        // the address on this attempt, never the source's last endpoint.
        row.details_mut().failure = Some(if event.event_type == "TCP_CONNECT_ATTEMPT" {
            let endpoint = attempt_address(event).or_else(|| span?.address.as_ref());
            let target = endpoint.map_or_else(String::new, |s| format!(" to {s}"));
            format!("Attempt{target} failed ({failure})")
        } else {
            failure
        });
    } else if let Some(status) = field(event, "HTTP status")
        && status.parse::<u16>().is_ok_and(|n| n == 101 || n >= 200)
    {
        // Captures can contain headers without a reconstructable request.
        row.details_mut().outcome = Some(format!("HTTP {status}"));
    } else if matches!(event.phase.as_str(), "PHASE_END" | "PHASE_COMPLETE") {
        let completed = match event.event_type.as_str() {
            "TCP_CONNECT" | "TCP_CONNECT_ATTEMPT" | "SSL_CONNECT" => "Connected",
            "DNS_TRANSACTION" | "HOST_RESOLVER_MANAGER_REQUEST" => "Lookup finished",
            _ => return,
        };
        // ERR_IO_PENDING is not a terminal result, even on an END record.
        if net_error == Some(-1) {
            row.details_mut()
                .outcome
                .get_or_insert_with(|| "Pending".into());
        } else {
            row.details_mut().outcome = Some(completed.into());
        }
    }
}

impl SourceIndex {
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    // Compute one key per matching source. Keep only the requested column
    // while sorting and preserve source order for ties in either direction.
    fn rank_by<'a, K: Copy + PartialOrd>(
        &'a self,
        reader: &mut Reader<'_>,
        records: Option<&[usize]>,
        descending: bool,
        key: impl Fn(u64, &'a Source) -> K,
    ) -> Result<Vec<RankedSource>, AppError> {
        let mut rows = Vec::with_capacity(records.map_or(self.rows.len(), <[usize]>::len));
        if let Some(records) = records {
            for &record in records {
                reader.check()?;
                let id = reader
                    .meta(record)?
                    .source()
                    .ok_or_else(|| crate::traces::invalid("The recorded source is missing"))?;
                rows.push((key(id, &self.rows[&id]), RankedSource { id, record }));
            }
        } else {
            for (&id, source) in &self.rows {
                reader.check()?;
                rows.push((
                    key(id, source),
                    RankedSource {
                        id,
                        record: source.first_record,
                    },
                ));
            }
        }
        reader.sort_rows(&mut rows, |(x, a), (y, b)| {
            let (x, y) = if descending { (y, x) } else { (x, y) };
            x.partial_cmp(y)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        })?;
        Ok(rows.into_iter().map(|(_, row)| row).collect())
    }

    fn rank(
        &self,
        reader: &mut Reader<'_>,
        requests: &Requests,
        query: &NetlogEventQuery,
        available: &impl Fn(&str) -> bool,
        records: Option<&[usize]>,
    ) -> Result<Vec<RankedSource>, AppError> {
        let sort = query.source_sort.as_deref().unwrap_or("id");
        let key = sort.strip_prefix('-').unwrap_or(sort);
        let desc = sort.starts_with('-');
        match key {
            "id" => self.rank_by(reader, records, desc, |id, row| row.sort_id(id)),
            "type" => self.rank_by(reader, records, desc, |_, row| row.kind.as_ref()),
            "active" => self.rank_by(reader, records, desc, |_, row| row.active),
            "records" => self.rank_by(reader, records, desc, |_, row| row.count),
            "start" | "duration" => self.rank_by(reader, records, desc, |_, row| {
                let time = if key == "start" {
                    row.start()
                } else {
                    row.last_time
                        .zip(row.first_time)
                        .map(|(last, first)| last - first)
                };
                time.unwrap_or(if desc {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                })
            }),
            "desc" => {
                let filter = StepFilter::new(query);
                self.rank_by(reader, records, desc, |id, row| {
                    let hops = requests.own(id);
                    let info = row.details();
                    filter
                        .matching(hops, available)
                        .next()
                        .or_else(|| hops.first())
                        .map(|r| r.destination.as_str())
                        .or_else(|| info.hosts.first().map(String::as_str))
                        .or(info.address.as_deref())
                        .unwrap_or_default()
                })
            }
            _ => Err(crate::traces::invalid(
                "Sort sources by id, type, desc, active, duration, start or records",
            )),
        }
    }

    pub(super) fn sort_matches(
        &self,
        reader: &mut Reader<'_>,
        requests: &Requests,
        query: &NetlogEventQuery,
        available: &impl Fn(&str) -> bool,
        records: &mut [usize],
    ) -> Result<(), AppError> {
        let rows = self.rank(reader, requests, query, available, Some(records))?;
        for (record, row) in records.iter_mut().zip(rows) {
            *record = row.record;
        }
        Ok(())
    }

    pub(super) fn sorted(
        &self,
        reader: &mut Reader<'_>,
        requests: &Requests,
        query: &NetlogEventQuery,
        available: &impl Fn(&str) -> bool,
    ) -> Result<std::vec::IntoIter<u64>, AppError> {
        let cursor = query
            .after
            .or(query.before)
            .map(|index| reader.meta(index))
            .transpose()?
            .and_then(super::Event::source);
        let rows = self.rank(reader, requests, query, available, None)?;
        let mut ids: Vec<_> = rows.into_iter().map(|row| row.id).collect();
        if query.before.is_some() {
            ids.reverse();
        }
        let skip = cursor.map_or(0, |id| {
            ids.iter()
                .position(|&v| v == id)
                .map_or(ids.len(), |index| index + 1)
        });
        ids.drain(..skip);
        Ok(ids.into_iter())
    }

    pub(super) fn history_size(&self, ids: &[u64]) -> usize {
        ids.iter()
            .filter_map(|id| self.rows.get(id))
            .map(|row| row.count)
            .sum()
    }

    pub(super) fn mixed_clock(&self, id: u64) -> bool {
        self.mixed_clocks
            && self
                .rows
                .get(&id)
                .is_some_and(|row| row.has_untimed && row.first_time.is_some())
    }

    pub(super) fn active(&self, id: u64) -> bool {
        self.rows.get(&id).is_some_and(|source| source.active)
    }

    pub(super) fn pair(&self, end: usize) -> Option<(usize, f64)> {
        let span = self.spans.pairs.get(&end)?;
        Some((span.begin, span.time?))
    }

    #[allow(clippy::cast_precision_loss)]
    pub(crate) fn socket_counts(
        &self,
        activity: &mut super::Activity,
        range: std::ops::Range<f64>,
        check: impl Fn() -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if self.socket_lifetimes.opened.is_empty() {
            return Ok(());
        }
        let (Some(&first), Some(&last)) = (
            activity.bins.keys().next(),
            activity.bins.keys().next_back(),
        ) else {
            return Ok(());
        };
        let start = self
            .start
            .map_or(range.start, |origin| range.start.max(origin));
        for tick in (first..=last).step_by(usize::try_from(activity.width).unwrap_or(1)) {
            check()?;
            let from = start.max(tick as f64);
            let stop = range.end.min((tick + activity.width) as f64);
            activity.bins.entry(tick).or_default()[9] =
                self.socket_lifetimes.peak(from, stop, &check)?;
        }
        Ok(())
    }

    pub(crate) fn outcome(&self, id: u64) -> Option<&str> {
        self.rows.get(&id)?.details().outcome.as_deref()
    }

    fn record_time(&mut self, event: &NetlogEvent, synthetic: bool) {
        // Chromium snapshots pre-existing requests using their creation ticks.
        // A synthesized span end can extend the chart but cannot anchor it.
        if let Some(t) = event.timestamp_ms
            && !event.already_active
            && !event.passive
        {
            if !synthetic {
                self.start.get_or_insert(t);
            }
            self.end = Some(self.end.map_or(t, |v| v.max(t)));
        }
    }

    pub(crate) fn record(
        &mut self,
        event: &NetlogEvent,
        synthetic: bool,
        complete_end: Option<f64>,
        net_error: Option<i64>,
        created: Option<f64>,
    ) {
        self.record_time(event, synthetic);
        let Some(id) = event.source_id else { return };
        let kind = event.event_type.as_str();
        let row = self.rows.entry(id).or_default();
        row.created = row.created.or(created);
        if let Some(t) = event.timestamp_ms {
            if let Some(first) = row.first_time {
                if !synthetic && t < row.last_time.unwrap_or(first) {
                    self.reordered.insert(id);
                }
                row.first_time = Some(first.min(t));
                row.last_time = Some(row.last_time.unwrap_or(first).max(t));
            } else {
                row.first_time = Some(t);
            }
        }
        row.has_untimed |= event.timestamp_ms.is_none();
        self.mixed_clocks |= row.has_untimed && row.first_time.is_some();
        // A trace X record carries its result on the original event. Its
        // synthetic end extends the observed interval without adding a row.
        if synthetic {
            return;
        }
        if kind == "SOCKET_ALIVE" && complete_end.is_some() {
            self.socket_lifetimes
                .record(event.timestamp_ms, complete_end);
        }
        if row.count == 0 {
            row.kind = if let Some(kind) = self.kinds.get(event.source_type.as_str()) {
                Arc::clone(kind)
            } else {
                let kind: Arc<str> = Arc::from(event.source_type.as_str());
                self.kinds.insert(Arc::clone(&kind));
                kind
            };
            row.trace = event.source_original_id.as_ref().map(|id| {
                Box::new(TraceIdentity {
                    original: id.clone(),
                    display: event
                        .source_scope
                        .as_ref()
                        .map_or_else(|| id.clone(), |scope| format!("{id} ({scope})")),
                })
            });
        } else if row.kind.as_ref() != event.source_type
            || row.original_id() != event.source_original_id.as_deref()
        {
            row.mixed_identity = true;
        }
        row.count += 1;
        row.observe(id, event, net_error, row.count == 1, &mut self.spans);
        for dep in &event.dependencies {
            let peer = dep.source_id;
            if peer == id {
                continue;
            }
            link(self.rows.entry(id).or_default(), peer);
            link(self.rows.entry(peer).or_default(), id);
            // Only transfer names across explicit setup relationships. Pool
            // inventories and streams on a reused connection are not ownership.
            match kind {
                "SOCKET_ALIVE" | "HTTP2_SESSION_INITIALIZED" | "QUIC_SESSION_CREATED"
                    if dep.source_type.ends_with("CONNECT_JOB")
                        || dep.source_type.ends_with("STREAM_ATTEMPT") =>
                {
                    self.bindings.push((id, peer));
                }
                "CONNECT_JOB_SET_SOCKET"
                | "TCP_CONNECT_JOB_CONNECTOR_CONNECT_START"
                | "HOST_RESOLVER_MANAGER_JOB_ATTACH"
                | "DNS_TRANSACTION_ATTEMPT"
                | "HTTP2_SESSION"
                | "QUIC_SESSION"
                | "SSL_CONNECT_JOB_CONNECT" => self.bindings.push((peer, id)),
                "HOST_RESOLVER_MANAGER_JOB_REQUEST_ATTACH" => self.bindings.push((id, peer)),
                _ => {}
            }
        }
    }

    // The request importer uses capture order if any timestamp is missing.
    // Only fully timed sources with inversions need their observations replayed.
    pub(crate) fn prepare_replay(&mut self) -> BTreeSet<u64> {
        self.spans.open = HashMap::new();
        let mut ids = std::mem::take(&mut self.reordered);
        ids.retain(|id| !self.rows[id].has_untimed);
        self.spans.sockets.retain(|(id, _, _)| !ids.contains(id));
        ids
    }

    pub(crate) fn replay(
        &mut self,
        id: u64,
        event: &NetlogEvent,
        net_error: Option<i64>,
        first: bool,
    ) {
        let row = self
            .rows
            .get_mut(&id)
            .expect("source registered before observation");
        // A reordered end may now be unmatched or ambiguous.
        self.spans.pairs.remove(&event.index);
        row.observe(id, event, net_error, first, &mut self.spans);
    }

    pub(crate) fn finish(
        &mut self,
        requests: &Requests,
        canceled: &AtomicBool,
    ) -> Result<(), AppError> {
        self.spans.open = HashMap::new();
        for (_, start, end) in std::mem::take(&mut self.spans.sockets) {
            check(canceled)?;
            self.socket_lifetimes.record(Some(start), Some(end));
        }
        check(canceled)?;
        self.socket_lifetimes
            .opened
            .sort_unstable_by(f64::total_cmp);
        check(canceled)?;
        self.socket_lifetimes
            .closed
            .sort_unstable_by(f64::total_cmp);
        check(canceled)?;
        self.bindings.sort_unstable();
        self.bindings.dedup();
        // Resolve explicit setup chains independently of source ID ordering.
        // Ambiguous parents, cycles and missing records convey no hostname.
        let parents = self
            .bindings
            .chunk_by(|a, b| a.0 == b.0)
            .filter_map(|group| match group {
                &[pair] => Some(pair),
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        self.bindings = Vec::new();
        for (&id, &via) in &parents {
            check(canceled)?;
            if !self.rows[&id].details().hosts.is_empty() {
                continue;
            }
            let mut parent = via;
            for _ in 0..MAX_RELATED {
                let source = &self.rows[&parent];
                if source.details().via.is_none() && !source.details().hosts.is_empty() {
                    let hosts = source.details().hosts.clone();
                    let row = self.rows.entry(id).or_default();
                    row.details_mut().via = Some(via);
                    row.details_mut().hosts = hosts;
                    break;
                }
                let Some(next) = parents.get(&parent) else {
                    break;
                };
                parent = *next;
            }
        }
        // Reuse the importer's scoped path through stream jobs, including
        // indirect connections. These references never alter request ownership.
        for request in requests.iter() {
            check(canceled)?;
            // Requests are in hop order. A failed destination or discarded
            // provisional response must not inherit an earlier HTTP status.
            if let Some(row) = self.rows.get_mut(&request.source) {
                row.details_mut().outcome = if request.cached {
                    Some(crate::netlog_evidence::CACHED_RESPONSE.into())
                } else {
                    request.status.map(|status| format!("HTTP {status}"))
                };
            }
            for &peer in &request.linked {
                if peer != request.source {
                    link(self.rows.entry(request.source).or_default(), peer);
                    link(self.rows.entry(peer).or_default(), request.source);
                }
            }
        }
        // A dependency can refer to a source outside the capture. Keep the
        // reference on its event, but only count sources with actual records.
        self.rows.retain(|_, row| row.count != 0);
        Ok(())
    }

    // Use the original displayed ID for scoped tracing sources. A reused ID
    // with conflicting labels must be checked against each individual event.
    pub(super) fn identity(&self, id: u64) -> Option<(&str, Option<&str>)> {
        let row = self.rows.get(&id)?;
        (!row.mixed_identity).then_some((&row.kind, row.original_id()))
    }

    pub(crate) fn display_id(&self, id: u64) -> Option<String> {
        self.rows.get(&id).and_then(Source::display_id)
    }

    pub(crate) fn first_observation(&self, id: u64) -> Option<(usize, &str)> {
        self.rows
            .get(&id)
            .map(|row| (row.first_record, row.kind.as_ref()))
    }

    // A bare, isolated lifetime marker has no connection finding. Preserve
    // dependencies, even if only the other end recorded the relationship.
    pub(crate) fn has_connection_context(&self, id: u64) -> bool {
        self.rows.get(&id).is_some_and(|source| {
            let info = source.details();
            source.count > 1
                || source.active
                || !info.related.is_empty()
                || !info.hosts.is_empty()
                || info.failure.is_some()
                || info.address.is_some()
        })
    }

    pub(crate) fn summarize(&self, summary: &mut NetlogSummarySource, requests: &Requests) {
        if let Some(row) = self.rows.get(&summary.source_id) {
            let info = row.details();
            summary.source_display_id = row.display_id();
            for host in &info.hosts {
                if !summary
                    .fields
                    .iter()
                    .any(|f| f.label == "Host" && &f.value == host)
                {
                    summary.fields.push(NetlogField {
                        label: if info.via.is_some() {
                            "Related host"
                        } else {
                            "Host"
                        }
                        .into(),
                        value: host.clone(),
                    });
                }
            }
        }
        add_related_hosts(
            &mut summary.fields,
            requests,
            summary.original_request_ids.iter(),
        );
    }

    pub(crate) fn matches(&self, id: Option<u64>, record: usize, text: &str) -> bool {
        let Some(row) = id.and_then(|id| self.rows.get(&id)) else {
            return false;
        };
        let span = self.spans.pairs.get(&record);
        // A failed END record can display the paired BEGIN address even
        // when the two are in different search blocks. A retry's address
        // elsewhere on the same source does not describe this attempt.
        if span
            .and_then(|s| s.address.as_ref())
            .is_some_and(|address| address.contains(text))
        {
            return true;
        }
        span.and_then(|s| s.host.as_ref())
            .or_else(|| single_host(row))
            .is_some_and(|host| host.to_lowercase().contains(text))
    }

    fn capture_offset(&self, tick: Option<f64>) -> Option<f64> {
        tick.zip(self.start).map(|(time, start)| time - start)
    }

    fn related(&self, info: &SourceDetails) -> Vec<Related> {
        let mut related = info
            .related
            .iter()
            .filter_map(|&id| {
                let peer = self.rows.get(&id)?;
                let details = peer.details();
                (peer.count > 0).then(|| Related {
                    source_id: id,
                    source_display_id: peer.display_id(),
                    source_type: peer.kind.to_string(),
                    host: single_host(peer).cloned(),
                    address: details.address.clone(),
                    outcome: match (&details.failure, &details.outcome) {
                        (Some(failure), Some(outcome)) => Some(format!("{outcome} · {failure}")),
                        (failure, outcome) => failure.clone().or_else(|| outcome.clone()),
                    },
                    start_ms: self.capture_offset(peer.start()),
                })
            })
            .collect::<Vec<_>>();
        related.sort_by(|a, b| {
            a.start_ms
                .unwrap_or(f64::INFINITY)
                .total_cmp(&b.start_ms.unwrap_or(f64::INFINITY))
        });
        related
    }

    pub(crate) fn annotate(
        &self,
        event: &mut NetlogEvent,
        details: bool,
        requests: &Requests,
        recorded: Vec<&String>,
        hop_host: Option<&String>,
        available: &impl Fn(&str) -> bool,
    ) {
        event.offset_ms = self.capture_offset(event.timestamp_ms);
        for dependency in &mut event.dependencies {
            dependency.source_display_id = self
                .rows
                .get(&dependency.source_id)
                .and_then(Source::display_id);
        }
        let Some(id) = event.source_id else { return };
        let Some(row) = self.rows.get(&id) else {
            return;
        };
        let info = row.details();
        let span = self.spans.pairs.get(&event.index);
        event.duration_ms = span.and_then(|s| s.time);
        if let Some(host) = hop_host
            .or_else(|| span.and_then(|s| s.host.as_ref()))
            .or_else(|| single_host(row))
            && !event.fields.iter().any(|f| f.label == "Host")
        {
            event.fields.push(NetlogField {
                label: if info.via.is_some() {
                    "Related host"
                } else {
                    "Source host"
                }
                .into(),
                value: host.clone(),
            });
        }
        if let Some(address) = span.and_then(|s| s.address.as_ref())
            && !event.fields.iter().any(|f| f.value == *address)
        {
            event.fields.push(NetlogField {
                label: "Attempt address".into(),
                value: address.clone(),
            });
        }
        if info.hosts.is_empty() && matches!(event.category.as_str(), "socket" | "tls" | "dns") {
            add_related_hosts(&mut event.fields, requests, recorded.into_iter());
        }
        if !details {
            return;
        }
        let hops = requests.own(id);
        event.source_info = Some(SourceInfo {
            active: row.active,
            matching_request_ids: Vec::new(),
            hops: hops
                .iter()
                .take(MAX_RELATED)
                .map(|request| Hop {
                    destination: destination_label(&request.destination),
                    result_kind: request.result_kind,
                    final_error: request.outcome.filter(|_| request.result_kind == "failed"),
                    original_id: request.original.clone(),
                    host: request.host.clone(),
                    status: request.status,
                    available: available(&request.exchange),
                })
                .collect(),
            hosts: info.hosts.clone(),
            via: info.via,
            via_display_id: info
                .via
                .and_then(|id| self.rows.get(&id))
                .and_then(Source::display_id),
            address: info.address.clone(),
            failure: info.failure.clone(),
            outcome: info.outcome.clone(),
            count: row.count,
            created_ms: row.creation(),
            start_ms: row.first_time,
            end_ms: row.last_time,
            related: self.related(info),
            limited: info.limited || hops.len() > MAX_RELATED,
        });
    }

    pub(crate) fn bytes(&self) -> u64 {
        let strings = |v: &Option<String>| v.as_ref().map_or(0, String::capacity);
        let sources: usize = self
            .rows
            .values()
            .map(|row| {
                let info = row.details();
                size_of::<(u64, Source)>()
                    + row
                        .details
                        .as_ref()
                        .map_or(0, |_| size_of::<SourceDetails>())
                    + row.trace.as_ref().map_or(0, |trace| {
                        size_of::<TraceIdentity>()
                            + trace.original.capacity()
                            + trace.display.capacity()
                    })
                    + info.hosts.capacity() * size_of::<String>()
                    + info.hosts.iter().map(String::capacity).sum::<usize>()
                    + strings(&info.address)
                    + strings(&info.failure)
                    + strings(&info.outcome)
                    + info.related.capacity() * size_of::<u64>()
            })
            .sum();
        (sources
            + self.kinds.capacity() * size_of::<Arc<str>>()
            + self.kinds.iter().map(|kind| kind.len()).sum::<usize>()
            + (self.socket_lifetimes.opened.capacity() + self.socket_lifetimes.closed.capacity())
                * size_of::<f64>()
            + self.spans.pairs.capacity() * size_of::<(usize, Span)>()
            + self
                .spans
                .pairs
                .values()
                .map(|s| strings(&s.host) + strings(&s.address))
                .sum::<usize>()) as u64
    }
}

#[test]
fn netlog_long_destinations_keep_both_ends_on_character_boundaries() {
    let path = format!("GET /{}/資料", "é".repeat(248));
    assert_eq!(destination_label(&path), path);
    let clipped = destination_label(&format!("{path}1"));
    assert_eq!(clipped.chars().count(), 256);
    assert!(clipped.starts_with("GET /"));
    assert!(clipped.contains('…'));
    assert!(clipped.ends_with("/資料1"));
}

impl Source {
    fn observe(
        &mut self,
        id: u64,
        event: &NetlogEvent,
        net_error: Option<i64>,
        first: bool,
        spans: &mut SpanIndex,
    ) {
        if first {
            self.first_record = event.index;
            self.active = event.phase == "PHASE_BEGIN";
            if let Some(details) = &mut self.details {
                details.hosts.clear();
                details.address = None;
                details.failure = None;
                details.outcome = None;
            }
        }
        // A stream or a caller using a pooled connection can name an
        // unrelated origin. Keep that evidence on its own records only.
        if event.shared_attribution == super::SharedAttribution::Source {
            self.record_hosts(event);
            if let Some(peer) = attempt_address(event).or_else(|| unique_field(event, "Address")) {
                self.details_mut().address = Some(peer.clone());
            }
        }
        record_span(self, event, id, spans);
        update_outcome(self, event, spans.pairs.get(&event.index), net_error);
    }
}

fn record_span(row: &mut Source, event: &NetlogEvent, id: u64, spans: &mut SpanIndex) {
    let kind = event.event_type.as_str();
    let address = attempt_address(event);
    if event.phase == "PHASE_END"
        && matches!(
            kind,
            "REQUEST_ALIVE" | "SOCKET_ALIVE" | "HTTP2_SESSION" | "QUIC_SESSION"
        )
    {
        row.active = false;
    }
    if !kind.contains("BYTES") {
        let key = || (id, kind.to_owned(), event.stream_id);
        if event.phase == "PHASE_BEGIN" {
            let pending = spans.open.entry(key()).or_default();
            // Concurrent TCP attempts on the same socket can finish in
            // either order. Their ends cannot establish an address or
            // duration by stack order alone.
            let ambiguous = kind == "TCP_CONNECT_ATTEMPT" && !pending.is_empty();
            if ambiguous && let Some(prior) = pending.last_mut() {
                prior.ambiguous = true;
            }
            pending.push(Span {
                begin: event.index,
                ambiguous,
                time: event.timestamp_ms,
                host: unique_field(event, "Host").cloned(),
                address: address.cloned(),
            });
        } else if event.phase == "PHASE_END"
            && let std::collections::hash_map::Entry::Occupied(mut entry) = spans.open.entry(key())
            && let Some(mut span) = entry.get_mut().pop()
        {
            if entry.get().is_empty() {
                entry.remove();
            }
            // A partially timed source stays in file order. Do not attach a
            // later attempt's endpoint to an earlier failure.
            if span
                .time
                .zip(event.timestamp_ms)
                .is_some_and(|(start, end)| start > end)
            {
                return;
            }
            if span.begin == row.first_record {
                row.active = false;
            }
            if span.ambiguous {
                return;
            }
            if kind == "SOCKET_ALIVE"
                && let Some((start, end)) = span.time.zip(event.timestamp_ms)
            {
                spans.sockets.push((id, start, end));
            }
            // Explicit end fields take precedence in both display and search.
            if address.is_some() {
                span.address = None;
            }
            if event.fields.iter().any(|f| f.label == "Host") {
                span.host = None;
            }
            span.time = event
                .timestamp_ms
                .zip(span.time)
                .map(|(end, begin)| end - begin);
            spans.pairs.insert(event.index, span);
        }
    }
}
