//! Source labels and timing for the recorded event browser. This is independent
//! of request ownership: a socket reference is not proof that a request ran.
use super::{NetlogEvent, NetlogField, NetlogSummarySource, Requests, serialize_source_id};
use crate::AppError;
use crate::traces::json::netlog_store::check;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::AtomicBool;

const MAX_LABELS: usize = 8;
const MAX_RELATED: usize = 32;

#[derive(Debug, Default)]
struct Source {
    kind: String,
    trace: Option<Box<TraceIdentity>>,
    mixed_identity: bool,
    hosts: Vec<String>,
    address: Option<String>,
    failure: Option<String>,
    outcome: Option<String>,
    created: Option<f64>,
    first_time: Option<f64>,
    // A single timestamp establishes a start, but no measured interval.
    last_time: Option<f64>,
    count: usize,
    related: Vec<u64>,
    limited: bool,
    via: Option<u64>,
}

impl Source {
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
            if self.hosts.contains(&host.value) {
                continue;
            }
            if self.hosts.len() == MAX_LABELS {
                self.limited = true;
                break;
            }
            self.hosts.push(host.value.clone());
        }
    }
}

#[derive(Debug, Default)]
struct Span {
    time: Option<f64>,
    host: Option<String>,
    address: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct SourceIndex {
    rows: BTreeMap<u64, Source>,
    // Store only pairs for diagnostic operations, never payloads or raw URLs.
    spans: HashMap<usize, Span>,
    open: HashMap<(u64, String), Vec<Span>>,
    bindings: Vec<(u64, u64)>,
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

impl SourceInfo {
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
fn destination_label(value: &str) -> String {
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
    if !row.related.contains(&id) {
        if row.related.len() < MAX_RELATED {
            row.related.push(id);
        } else {
            row.limited = true;
        }
    }
}

fn single_host(row: &Source) -> Option<&String> {
    if row.hosts.len() == 1 {
        row.hosts.first()
    } else {
        None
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
        if row.outcome.as_deref() == Some("Pending") {
            row.outcome = None;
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
        row.failure = Some(if event.event_type == "TCP_CONNECT_ATTEMPT" {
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
        row.outcome = Some(format!("HTTP {status}"));
    } else if matches!(event.phase.as_str(), "PHASE_END" | "PHASE_COMPLETE") {
        let completed = match event.event_type.as_str() {
            "TCP_CONNECT" | "TCP_CONNECT_ATTEMPT" | "SSL_CONNECT" => "Connected",
            "DNS_TRANSACTION" | "HOST_RESOLVER_MANAGER_REQUEST" => "Lookup finished",
            _ => return,
        };
        // ERR_IO_PENDING is not a terminal result, even on an END record.
        if net_error == Some(-1) {
            row.outcome.get_or_insert_with(|| "Pending".into());
        } else {
            row.outcome = Some(completed.into());
        }
    }
}

impl SourceIndex {
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    // Sort source metadata once per search, never a page of representative
    // records. The record cursor identifies a whole source, even for ties.
    pub(super) fn sorted(
        &self,
        sort: &str,
        cursor: Option<u64>,
        reverse: bool,
    ) -> Result<std::vec::IntoIter<u64>, AppError> {
        let key = sort.strip_prefix('-').unwrap_or(sort);
        if !matches!(key, "duration" | "start" | "records") {
            return Err(crate::traces::invalid(
                "Sort sources by duration, start or records",
            ));
        }
        let desc = sort.starts_with('-');
        let mut rows: Vec<_> = self.rows.iter().collect();
        let time = |row: &Source| {
            if key == "start" {
                row.start()
            } else {
                row.last_time
                    .zip(row.first_time)
                    .map(|(last, first)| last - first)
            }
        };
        rows.sort_unstable_by(|(a, left), (b, right)| {
            let (left, right) = if desc { (right, left) } else { (left, right) };
            let cmp = if key == "records" {
                left.count.cmp(&right.count)
            } else {
                let missing = if desc {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                };
                time(left)
                    .unwrap_or(missing)
                    .total_cmp(&time(right).unwrap_or(missing))
            };
            cmp.then_with(|| a.cmp(b))
        });
        let mut ids: Vec<_> = rows.into_iter().map(|(&id, _)| id).collect();
        if reverse {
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

    pub(crate) fn outcome(&self, id: u64) -> Option<&str> {
        self.rows.get(&id)?.outcome.as_deref()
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
                row.first_time = Some(first.min(t));
                row.last_time = Some(row.last_time.unwrap_or(first).max(t));
            } else {
                row.first_time = Some(t);
            }
        }
        // A trace X record carries its result on the original event. Its
        // synthetic end extends the observed interval without adding a row.
        if synthetic {
            return;
        }
        if row.count == 0 {
            row.kind.clone_from(&event.source_type);
            row.trace = event.source_original_id.as_ref().map(|id| {
                Box::new(TraceIdentity {
                    original: id.clone(),
                    display: event
                        .source_scope
                        .as_ref()
                        .map_or_else(|| id.clone(), |scope| format!("{id} ({scope})")),
                })
            });
        } else if row.kind != event.source_type
            || row.original_id() != event.source_original_id.as_deref()
        {
            row.mixed_identity = true;
        }
        row.count += 1;
        row.record_hosts(event);
        let address = attempt_address(event);
        if let Some(peer) = address.or_else(|| unique_field(event, "Address")) {
            row.address = Some(peer.clone());
        }
        if matches!(
            event.category.as_str(),
            "dns" | "socket" | "tls" | "request"
        ) && !kind.contains("BYTES")
        {
            if event.phase == "PHASE_BEGIN" {
                self.open
                    .entry((id, kind.to_owned()))
                    .or_default()
                    .push(Span {
                        time: event.timestamp_ms,
                        host: unique_field(event, "Host").cloned(),
                        address: address.cloned(),
                    });
            } else if event.phase == "PHASE_END"
                && let Some(mut span) = self.open.get_mut(&(id, kind.to_owned())).and_then(Vec::pop)
            {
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
                    .map(|(end, begin)| end - begin)
                    .filter(|d| *d >= 0.0);
                self.spans.insert(event.index, span);
            }
        }
        update_outcome(row, event, self.spans.get(&event.index), net_error);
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

    pub(crate) fn finish(
        &mut self,
        requests: &Requests,
        canceled: &AtomicBool,
    ) -> Result<(), AppError> {
        self.open = HashMap::new();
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
            if !self.rows[&id].hosts.is_empty() {
                continue;
            }
            let mut parent = via;
            for _ in 0..MAX_RELATED {
                let source = &self.rows[&parent];
                if source.via.is_none() && !source.hosts.is_empty() {
                    let hosts = source.hosts.clone();
                    let row = self.rows.entry(id).or_default();
                    row.via = Some(via);
                    row.hosts = hosts;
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
                row.outcome = if request.cached {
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

    pub(crate) fn summarize(&self, summary: &mut NetlogSummarySource, requests: &Requests) {
        if let Some(row) = self.rows.get(&summary.source_id) {
            summary.source_display_id = row.display_id();
            for host in &row.hosts {
                if !summary
                    .fields
                    .iter()
                    .any(|f| f.label == "Host" && &f.value == host)
                {
                    summary.fields.push(NetlogField {
                        label: if row.via.is_some() {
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
        let span = self.spans.get(&record);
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
        let span = self.spans.get(&event.index);
        event.duration_ms = span.and_then(|s| s.time);
        if let Some(host) = hop_host
            .or_else(|| span.and_then(|s| s.host.as_ref()))
            .or_else(|| single_host(row))
            && !event.fields.iter().any(|f| f.label == "Host")
        {
            event.fields.push(NetlogField {
                label: if row.via.is_some() {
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
        if row.hosts.is_empty() && matches!(event.category.as_str(), "socket" | "tls" | "dns") {
            add_related_hosts(&mut event.fields, requests, recorded.into_iter());
        }
        if !details {
            return;
        }
        let mut related = row
            .related
            .iter()
            .filter_map(|&id| {
                let peer = self.rows.get(&id)?;
                (peer.count > 0).then(|| Related {
                    source_id: id,
                    source_display_id: peer.display_id(),
                    source_type: peer.kind.clone(),
                    host: single_host(peer).cloned(),
                    address: peer.address.clone(),
                    outcome: match (&peer.failure, &peer.outcome) {
                        (Some(failure), Some(outcome)) => Some(format!("{outcome} · {failure}")),
                        _ => peer.failure.clone().or_else(|| peer.outcome.clone()),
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
        let hops = requests.own(id);
        event.source_info = Some(SourceInfo {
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
            hosts: row.hosts.clone(),
            via: row.via,
            via_display_id: row
                .via
                .and_then(|id| self.rows.get(&id))
                .and_then(Source::display_id),
            address: row.address.clone(),
            failure: row.failure.clone(),
            outcome: row.outcome.clone(),
            count: row.count,
            created_ms: row.creation(),
            start_ms: row.first_time,
            end_ms: row.last_time,
            related,
            limited: row.limited || hops.len() > MAX_RELATED,
        });
    }

    pub(crate) fn bytes(&self) -> u64 {
        let strings = |v: &Option<String>| v.as_ref().map_or(0, String::capacity);
        let sources: usize = self
            .rows
            .values()
            .map(|row| {
                size_of::<(u64, Source)>()
                    + row.kind.capacity()
                    + row.trace.as_ref().map_or(0, |trace| {
                        size_of::<TraceIdentity>()
                            + trace.original.capacity()
                            + trace.display.capacity()
                    })
                    + row.hosts.capacity() * size_of::<String>()
                    + row.hosts.iter().map(String::capacity).sum::<usize>()
                    + strings(&row.address)
                    + strings(&row.failure)
                    + strings(&row.outcome)
                    + row.related.capacity() * size_of::<u64>()
            })
            .sum();
        (sources
            + self.spans.capacity() * size_of::<(usize, Span)>()
            + self
                .spans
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
