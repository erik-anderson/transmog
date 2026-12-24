//! Seekable result orders for the desktop. Keep record numbers and compact
//! summaries here. Project only the requested slice, including live links.
use super::{
    AppError, NetlogEvent, NetlogEventPage, NetlogEventQuery, NetlogEvidence, Reader, Requests,
    search, sources,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, PoisonError};

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
/// Options for a seekable event list.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent grouping, request scope, activity and match navigation options"
)]
pub struct WindowRequest {
    /// Zero-based visible row.
    pub start: usize,
    /// Group adjacent records with the same meaning.
    pub fold: bool,
    /// Expanded groups, keyed by their first record.
    pub expanded: Vec<usize>,
    /// Restrict an original request to direct evidence.
    pub direct: bool,
    /// Additional positive text terms.
    pub terms: Vec<String>,
    /// Excluded text, types, IDs or flags. Outer quotes force literal text.
    pub exclude: Vec<String>,
    /// Limit results to sources still open at capture end.
    pub active: bool,
    /// Navigate hits within one matching source, in chronological order.
    pub source_matches: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
/// Visible positions and compact row annotations.
pub struct EventWindow {
    start: usize,
    rows: usize,
    revealed: Option<usize>,
    focus: Option<usize>,
    request: Option<RequestInfo>,
    details: Vec<RowDetail>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct RowDetail {
    depth: u8,
    related: bool,
    shared: bool,
    reasons: Vec<(String, usize)>,
    group: Option<String>,
    expanded: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestInfo {
    destination: String,
    host: Option<String>,
    status: Option<u16>,
    previous: Option<String>,
    next: Option<String>,
    direct: usize,
    related: usize,
    jumps: Vec<(&'static str, usize)>,
}

#[derive(Default, Debug)]
struct Order {
    ids: Vec<usize>,
    depth: Vec<u8>,
    groups: HashMap<usize, Group>,
    reasons: HashMap<usize, Vec<(String, usize)>>,
    request: Option<RequestInfo>,
    matches: usize,
    live_links: Vec<bool>,
}

#[derive(Debug)]
struct CachedOrder {
    key: NetlogEventQuery,
    order: Arc<Order>,
    bytes: usize,
}

#[derive(Debug, Default)]
pub(super) struct Cache {
    entries: VecDeque<CachedOrder>,
}

impl Cache {
    pub(super) fn bytes(&self) -> u64 {
        let spare = self.entries.capacity() - self.entries.len();
        (spare * size_of::<CachedOrder>() + self.entries.iter().map(|e| e.bytes).sum::<usize>())
            as u64
    }

    fn insert(&mut self, entry: CachedOrder) {
        // Retain both halves of a split view. Discard historical queries,
        // including raw search strings, as new searches replace them.
        self.entries.retain(|other| other.key != entry.key);
        self.entries.truncate(2);
        let mut budget = (32 * 1024 * 1024usize).saturating_sub(entry.bytes);
        self.entries.retain(|other| {
            if other.bytes > budget {
                return false;
            }
            budget -= other.bytes;
            true
        });
        self.entries.push_front(entry);
    }
}

fn query_bytes(key: &NetlogEventQuery) -> usize {
    let strings = |items: &Vec<String>| {
        items.capacity() * size_of::<String>() + items.iter().map(String::capacity).sum::<usize>()
    };
    // The cache key omits the search token and expanded rows.
    key.search
        .iter()
        .chain(&key.original_request_id)
        .chain(&key.source_sort)
        .chain(&key.request_outcome)
        .chain(&key.category)
        .map(String::capacity)
        .sum::<usize>()
        + (key.linked_sources.capacity() + key.compare_sources.capacity()) * size_of::<u64>()
        + key.records.capacity() * size_of::<usize>()
        + strings(&key.source_types)
        + strings(&key.source_ids)
        + key
            .window
            .as_ref()
            .map_or(0, |w| strings(&w.terms) + strings(&w.exclude))
}

// A group is always a consecutive sequence of original record numbers.
// Store just its first record in the cached order. This lets multiple
// windows open different groups without re-projecting large byte payloads.
#[derive(Debug)]
struct Group {
    position: usize,
    count: usize,
    label: String,
}

#[derive(Default)]
struct Layout {
    rows: usize,
    focus: Option<usize>,
    revealed: Option<usize>,
    open: Vec<Expansion>,
}

struct Expansion {
    row: usize,
    position: usize,
    extra: usize,
}

impl Layout {
    // Return the collapsed position and the offset inside a group.
    fn at(&self, row: usize) -> (usize, usize) {
        let end = self.open.partition_point(|g| g.row <= row);
        let Some(g) = self.open[..end].last() else {
            return (row, 0);
        };
        let distance = row - g.row;
        if distance <= g.extra {
            (g.position, distance)
        } else {
            (g.position + distance - g.extra, 0)
        }
    }
}

impl Order {
    fn locate(&self, reader: &Reader<'_>, id: usize) -> Result<Option<(usize, usize)>, AppError> {
        for (i, chunk) in self.ids.chunks(4096).enumerate() {
            reader.check()?;
            if let Some(at) = chunk.iter().position(|&r| r == id) {
                return Ok(Some((i * 4096 + at, 0)));
            }
        }
        for (&first, group) in &self.groups {
            reader.check()?;
            if id > first && id - first < group.count {
                return Ok(Some((group.position, id - first)));
            }
        }
        Ok(None)
    }

    fn layout(
        &self,
        reader: &Reader<'_>,
        focus: Option<usize>,
        expanded: &[usize],
    ) -> Result<Layout, AppError> {
        let target = focus
            .map(|id| self.locate(reader, id))
            .transpose()?
            .flatten();
        let mut layout = Layout {
            rows: self.ids.len(),
            focus: target.map(|(pos, offset)| pos + offset),
            ..Layout::default()
        };
        let mut groups: Vec<_> = expanded
            .iter()
            .filter_map(|id| self.groups.get(id))
            .collect();
        if let Some((position, offset)) = target
            && offset > 0
        {
            let first = self.ids[position];
            if !expanded.contains(&first) {
                layout.revealed = Some(first);
                groups.push(&self.groups[&first]);
            }
        }
        groups.sort_unstable_by_key(|g| g.position);
        groups.dedup_by_key(|g| g.position);
        for g in groups {
            let extra = g.count - 1;
            layout.open.push(Expansion {
                row: g.position + (layout.rows - self.ids.len()),
                position: g.position,
                extra,
            });
            layout.rows += extra;
            if let Some((pos, _)) = target
                && pos > g.position
                && let Some(index) = &mut layout.focus
            {
                *index += extra;
            }
        }
        Ok(layout)
    }

    // A dense order costs one record number per event. Reserve the rest
    // of the budget for grouping metadata and the other half of a split view.
    fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.live_links.capacity()
            + self.ids.capacity() * size_of::<usize>()
            + self.depth.capacity()
            + self.groups.capacity() * size_of::<(usize, Group)>()
            + self
                .groups
                .values()
                .map(|g| g.label.capacity())
                .sum::<usize>()
            + self.reasons.capacity() * size_of::<(usize, Vec<(String, usize)>)>()
            + self
                .reasons
                .values()
                .map(|items| {
                    items.capacity() * size_of::<(String, usize)>()
                        + items.iter().map(|(s, _)| s.capacity()).sum::<usize>()
                })
                .sum::<usize>()
            + self.request.as_ref().map_or(0, |info| {
                info.destination.capacity()
                    + info
                        .host
                        .iter()
                        .chain(&info.previous)
                        .chain(&info.next)
                        .map(String::capacity)
                        .sum::<usize>()
                    + info.jumps.capacity() * size_of::<(&str, usize)>()
            })
    }
}

fn direct(request: &super::Request, requests: &Requests, meta: super::Event, index: usize) -> bool {
    super::request_relation(request, requests, meta, index) == Some(super::RequestRelation::Direct)
}

fn exclusion_text(term: &str) -> &str {
    term.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(term)
}

// Live Traffic IDs are searchable only while the corresponding row is
// present. Include the visibility of matching IDs in this cache lookup so
// individual removal and Undo also invalidate searches by partial ID.
fn link_state(
    reader: &Reader<'_>,
    requests: &Requests,
    query: &NetlogEventQuery,
    options: &WindowRequest,
    available: &impl Fn(&str) -> bool,
) -> Result<Vec<bool>, AppError> {
    let possible: Vec<_> = query
        .search
        .iter()
        .chain(&options.terms)
        .map(String::as_str)
        .chain(options.exclude.iter().map(|s| exclusion_text(s)))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    let mut visible = Vec::new();
    if !possible.is_empty() {
        for request in requests.iter() {
            reader.check()?;
            if possible.iter().any(|term| request.exchange.contains(term)) {
                visible.push(available(&request.exchange));
            }
        }
    }
    Ok(visible)
}

fn result_order(
    evidence: &NetlogEvidence,
    reader: &mut Reader<'_>,
    requests: &Requests,
    query: &NetlogEventQuery,
    options: &WindowRequest,
    available: &impl Fn(&str) -> bool,
) -> Result<Arc<Order>, AppError> {
    let mut key = query.clone();
    key.search_id = None;
    key.count_matches = false;
    key.limit = None;
    // Expansion changes offsets, never the underlying query or the groups.
    key.focus_record = None;
    let window = key.window.as_mut().unwrap();
    window.start = 0;
    window.expanded = Vec::new();
    if !key.compare_sources.is_empty() {
        key.linked_sources = std::mem::take(&mut key.compare_sources);
        key.chronological = true;
    }
    let cache = || {
        evidence
            .windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    };
    let live_links = link_state(reader, requests, query, options, available)?;
    let cached = cache()
        .entries
        .iter()
        .find(|entry| entry.key == key && entry.order.live_links == live_links)
        .map(|entry| Arc::clone(&entry.order));
    let order = if let Some(order) = cached {
        order
    } else {
        let mut order = build(
            reader,
            requests,
            &evidence.sources,
            &key,
            options,
            available,
        )?;
        order.live_links = live_links;
        let order = Arc::new(order);
        // Count variable-size labels and search terms once, outside the lock.
        let bytes = size_of::<CachedOrder>() + query_bytes(&key) + order.bytes();
        let mut entries = cache();
        reader.check()?;
        entries.insert(CachedOrder {
            key,
            order: Arc::clone(&order),
            bytes,
        });
        order
    };
    Ok(order)
}

pub(super) fn read(
    evidence: &NetlogEvidence,
    reader: &mut Reader<'_>,
    requests: &Requests,
    query: &NetlogEventQuery,
    options: &WindowRequest,
    available: &impl Fn(&str) -> bool,
) -> Result<NetlogEventPage, AppError> {
    let order = result_order(evidence, reader, requests, query, options, available)?;
    let layout = order.layout(reader, query.focus_record, &options.expanded)?;
    let rows = layout.rows;
    let focus = layout.focus;
    let limit = query
        .limit
        .unwrap_or(super::MAX_EVENT_PAGE)
        .clamp(1, super::MAX_EVENT_PAGE);
    let start = focus
        .map_or(options.start, |pos| pos.saturating_sub(limit / 3))
        .min(rows.saturating_sub(1));
    let positions: Vec<_> = (start..(start + limit).min(rows))
        .map(|row| layout.at(row))
        .collect();
    let slice: Vec<_> = positions
        .iter()
        .map(|&(pos, offset)| order.ids[pos] + offset)
        .collect();
    let projection = NetlogEventQuery {
        group_sources: query.group_sources,
        source_id: query.source_id,
        request_offset: query.request_offset,
        limit: Some(limit),
        ..NetlogEventQuery::default()
    };
    let mut page = search(
        reader,
        requests,
        &evidence.sources,
        &projection,
        available,
        None,
        Some(&slice),
    )?;
    let request = query
        .original_request_id
        .as_deref()
        .and_then(|id| requests.get(id));
    let mut details = Vec::new();
    // Project matches only for the visible sources. Rebuilding the capture's
    // request and dependency sets on every scroll defeats the cached order.
    let filter = query.group_sources.then(|| sources::StepFilter::new(query));
    for (i, event) in page.events.iter_mut().enumerate() {
        if let (Some(info), Some(filter), Some(id)) =
            (&mut event.source_info, &filter, event.source_id)
        {
            info.mark_window_steps(filter, requests.own(id), available);
        }
        let meta = reader.meta(event.index)?;
        details.push(RowDetail {
            depth: order.depth.get(positions[i].0).copied().unwrap_or_default(),
            related: request.is_some_and(|r| !direct(r, requests, meta, event.index)),
            shared: request.is_some()
                && super::requests_for(requests, event, meta).nth(1).is_some(),
            reasons: order.reasons.get(&event.index).cloned().unwrap_or_default(),
            group: order.groups.get(&event.index).map(|g| g.label.clone()),
            expanded: options.expanded.contains(&event.index)
                || layout.revealed == Some(event.index),
        });
    }
    page.matched = Some(order.matches);
    page.window = Some(EventWindow {
        start,
        rows,
        focus,
        revealed: layout.revealed,
        request: order.request.clone(),
        details,
    });
    Ok(page)
}

// Accumulate one bit per positive term. A record satisfying the entire
// search is more useful than a request-wide match for just the path. When
// the terms occur on separate records, the first hit opens the history.
fn compound_sources(
    reader: &mut Reader<'_>,
    query: &NetlogEventQuery,
    terms: &[String],
    collect: &impl Fn(&mut Reader<'_>, &NetlogEventQuery) -> Result<Vec<usize>, AppError>,
) -> Result<Vec<usize>, AppError> {
    let mut q = query.clone();
    q.group_sources = false;
    q.source_sort = None;
    q.chronological = !query.group_sources;
    q.window.as_mut().unwrap().source_matches = true;
    let mut mask = 0;
    let mut hits = if query.group_sources {
        vec![0_u64; reader.len()]
    } else {
        Vec::new()
    };
    let mut single = HashMap::<usize, u64>::new();
    for (index, term) in query
        .search
        .iter()
        .chain(terms)
        .filter(|s| !s.trim().is_empty())
        .enumerate()
    {
        let bit = 1_u64 << index;
        mask |= bit;
        q.search = Some(term.clone());
        let records = collect(reader, &q)?;
        if records.is_empty() {
            return Ok(Vec::new());
        }
        for record in records {
            reader.check()?;
            if query.group_sources {
                hits[record] |= bit;
            } else {
                *single.entry(record).or_default() |= bit;
            }
        }
    }
    if !query.group_sources {
        let common = single.values().any(|&bits| bits == mask);
        let records: Vec<_> = single
            .into_iter()
            .filter_map(|(id, bits)| (!common || bits == mask).then_some(id))
            .collect();
        return reader.chronological_selection(&records, None, None);
    }
    // The source index can be in recording order for partially timed
    // sources. Break ties on record number just as the history does.
    let mut result = Vec::new();
    let mut previous = None;
    let mut seen = 0;
    let mut best = (true, f64::INFINITY, usize::MAX);
    for item in reader.grouped_records(None, None)? {
        reader.check()?;
        let Some(event) = item? else { continue };
        let source = event.source;
        let record = event.record();
        let bits = hits[record];
        if bits == 0 {
            continue;
        }
        if previous != Some(source) {
            if seen == mask {
                result.push(best.2);
            }
            previous = Some(source);
            seen = 0;
            best = (true, f64::INFINITY, usize::MAX);
        }
        seen |= bits;
        let key = (bits != mask, event.chronological_time(), record);
        if key < best {
            best = key;
        }
    }
    if seen == mask && previous.is_some() {
        result.push(best.2);
    }
    Ok(result)
}

// Evaluate each term against the entire source in Sources, or against the
// individual event in Events. The original query supplies the stable order.
fn matching(
    reader: &mut Reader<'_>,
    requests: &Requests,
    sources: &super::SourceIndex,
    query: &NetlogEventQuery,
    options: &WindowRequest,
    available: &impl Fn(&str) -> bool,
) -> Result<Vec<usize>, AppError> {
    if options.terms.len() + options.exclude.len() > 32 {
        return Err(crate::traces::invalid("Use at most 32 search terms"));
    }
    let collect = |reader: &mut Reader<'_>, q: &NetlogEventQuery| {
        let mut records = Vec::new();
        search(
            reader,
            requests,
            sources,
            q,
            available,
            Some(&mut records),
            None,
        )?;
        Ok(records)
    };
    let navigate = options.source_matches && query.source_id.is_some() && !query.group_sources;
    let compound =
        (query.group_sources || navigate) && options.terms.iter().any(|t| !t.trim().is_empty());
    let mut ids = if compound {
        compound_sources(reader, query, &options.terms, &collect)?
    } else {
        collect(reader, query)?
    };
    for (term, negative) in options
        .terms
        .iter()
        .filter(|_| !compound)
        .map(|s| (s, false))
        .chain(options.exclude.iter().map(|s| (s, true)))
    {
        if ids.is_empty() {
            break;
        }
        let mut q = query.clone();
        q.source_sort = None;
        q.search = None;
        let lower = term.to_ascii_lowercase();
        let inverse_active = negative && lower == "is:active";
        if negative && lower == "is:error" {
            q.failures_only = true;
        } else if negative && lower.starts_with("type:") {
            q.source_types = lower[5..].split(',').map(str::to_owned).collect();
        } else if negative && lower.starts_with("id:") {
            q.source_ids = lower[3..].split(',').map(str::to_owned).collect();
        } else {
            let text = if negative { exclusion_text(term) } else { term };
            if text.trim().is_empty() {
                continue;
            }
            q.search = Some(text.to_owned());
        }
        let identity = |reader: &mut Reader<'_>, id: usize| -> Result<Option<u64>, AppError> {
            if query.group_sources {
                Ok(reader.meta(id)?.source())
            } else {
                Ok(Some(id as u64))
            }
        };
        let mut keys = HashSet::new();
        if !inverse_active {
            let found = collect(reader, &q)?;
            if navigate && negative && !found.is_empty() {
                return Ok(Vec::new());
            }
            for id in found {
                reader.check()?;
                keys.insert(identity(reader, id)?);
            }
        }
        let mut kept = 0;
        for i in 0..ids.len() {
            reader.check()?;
            let id = ids[i];
            let hit = if inverse_active {
                reader.meta(id)?.source().is_some_and(|s| sources.active(s))
            } else {
                keys.contains(&identity(reader, id)?)
            };
            if hit != negative {
                ids[kept] = id;
                kept += 1;
            }
        }
        ids.truncate(kept);
    }
    if query.group_sources
        && query.records.is_empty()
        && query.source_sort.is_some()
        && query.after.is_none()
        && query.before.is_none()
    {
        sources.sort_matches(reader, requests, query, available, &mut ids)?;
    }
    Ok(ids)
}

fn build(
    reader: &mut Reader<'_>,
    requests: &Requests,
    sources: &super::SourceIndex,
    query: &NetlogEventQuery,
    options: &WindowRequest,
    available: &impl Fn(&str) -> bool,
) -> Result<Order, AppError> {
    let ids = matching(reader, requests, sources, query, options, available)?;
    let request = query
        .original_request_id
        .as_deref()
        .and_then(|id| requests.get(id));
    let mut order = Order {
        request: request.map(|r| RequestInfo::new(requests, r)),
        ..Order::default()
    };
    let fold = options.fold && !query.group_sources && query.records.is_empty();
    if !fold && !options.active && request.is_none() {
        order.matches = ids.len();
        order.ids = ids;
        // A later search term can exclude most of a broad initial match.
        // Only retain the final result in the window cache.
        order.ids.shrink_to_fit();
        return Ok(order);
    }
    let mut run: Option<Run> = None;
    let mut depth = 0_u8;
    let mut previous = None;
    for id in ids {
        reader.check()?;
        let meta = reader.meta(id)?;
        let source = meta.source();
        if options.active && !source.is_some_and(|s| sources.active(s)) {
            continue;
        }
        let is_direct = request.is_some_and(|r| direct(r, requests, meta, id));
        if let Some(info) = &mut order.request
            && !info.include(is_direct, options.direct)
        {
            continue;
        }
        order.matches += 1;
        let event = (meta.has_details() && (fold || is_direct))
            .then(|| reader.projection(id, meta))
            .transpose()?;
        if let (Some(info), Some(r)) = (&mut order.request, request)
            && is_direct
        {
            info.add_jump(r, event.as_ref(), id);
        }
        let hop = source
            .and_then(|s| requests.exact(s, meta, id))
            .map(|r| r.hop);
        // Never combine transfers across streams or an omitted record.
        let same = previous.is_some_and(|(prev, s, h)| s == source && h == hop && prev + 1 == id);
        previous = Some((id, source, hop));
        if fold && let Some(e) = &event {
            let complete = if same && !e.failed && e.stream_id.is_none() {
                sources.pair(id)
            } else {
                None
            };
            if let Some((begin, ms)) = complete
                && order.ids.last() == Some(&begin)
                && !reader.meta(begin)?.failed()
                && !order.groups.contains_key(&begin)
            {
                depth = depth.saturating_sub(1);
                order.groups.insert(
                    begin,
                    Group {
                        position: order.ids.len() - 1,
                        count: 2,
                        label: format!("{} · {ms} ms", e.event_type),
                    },
                );
                continue;
            } else if e.phase == "PHASE_END" {
                depth = depth.saturating_sub(1);
            }
            let kind = Run::kind(e);
            if !same
                || run
                    .as_ref()
                    .is_some_and(|old| Some(old.kind.as_str()) != kind)
            {
                finish(&mut run, &mut order);
            }
            if let Some(kind) = kind {
                run.get_or_insert_with(|| Run::new(e.index, kind)).add(e);
            }
        } else {
            finish(&mut run, &mut order);
        }
        order.ids.push(id);
        if query.source_id.is_some() {
            order.depth.push(depth.min(6));
            if event.as_ref().is_some_and(|e| e.phase == "PHASE_BEGIN") {
                depth = depth.saturating_add(1);
            }
        }
    }
    finish(&mut run, &mut order);
    order.ids.shrink_to_fit();
    order.depth.shrink_to_fit();
    Ok(order)
}

fn finish(run: &mut Option<Run>, order: &mut Order) {
    if let Some(r) = run.take()
        && r.count > 1
    {
        let position = order.ids.len() - r.count;
        order.groups.insert(
            r.first,
            Group {
                position,
                count: r.count,
                label: r.label(),
            },
        );
        if !r.reasons.is_empty() {
            order.reasons.insert(
                r.first,
                r.reasons
                    .into_iter()
                    .map(|(label, (_, id))| (label, id))
                    .collect(),
            );
        }
        order.ids.truncate(position + 1);
        order.depth.truncate(position + 1);
    }
}

struct Run {
    first: usize,
    kind: String,
    count: usize,
    included: usize,
    excluded: usize,
    warnings: usize,
    bytes: u128,
    reasons: std::collections::BTreeMap<String, (usize, usize)>,
}

impl Run {
    fn kind(event: &NetlogEvent) -> Option<&str> {
        if event.stream_id.is_some()
            || event.failed
            || (event.phase != "PHASE_NONE" && !event.phase_missing)
            || event.source_id.is_none()
        {
            return None;
        }
        let kind = if event.event_type == "COOKIE_INCLUSION_STATUS" {
            match field(event, "Cookie operation")? {
                "send" => "Send cookies",
                "store" => "Store cookies",
                "expire" => "Expire cookies",
                _ => return None,
            }
        } else {
            match event.event_type.as_str() {
                "SOCKET_BYTES_RECEIVED"
                | "SOCKET_BYTES_SENT"
                | "SSL_SOCKET_BYTES_RECEIVED"
                | "SSL_SOCKET_BYTES_SENT"
                | "UDP_BYTES_RECEIVED"
                | "UDP_BYTES_SENT"
                | "URL_REQUEST_JOB_BYTES_READ"
                | "URL_REQUEST_JOB_FILTERED_BYTES_READ"
                    if field(event, "Bytes").is_some() =>
                {
                    &event.event_type
                }
                _ => return None,
            }
        };
        Some(kind)
    }

    fn new(first: usize, kind: &str) -> Self {
        Self {
            first,
            kind: kind.to_owned(),
            count: 0,
            included: 0,
            excluded: 0,
            warnings: 0,
            bytes: 0,
            reasons: std::collections::BTreeMap::new(),
        }
    }

    fn add(&mut self, event: &NetlogEvent) {
        self.count += 1;
        if let Some(bytes) = field(event, "Bytes").and_then(|b| b.parse::<u64>().ok()) {
            self.bytes += u128::from(bytes);
        }
        self.included += usize::from(field(event, "Cookie decision") == Some("Included"));
        self.excluded += usize::from(field(event, "Cookie exclusion").is_some());
        self.warnings += usize::from(field(event, "Cookie warning").is_some());
        for f in &event.fields {
            if matches!(f.label.as_str(), "Cookie warning" | "Cookie exclusion") {
                self.reasons
                    .entry(f.value.clone())
                    .or_insert((0, event.index))
                    .0 += 1;
            }
        }
    }
    fn label(&self) -> String {
        if !self.kind.ends_with("cookies") {
            return format!(
                "{} · {} transfers · {} bytes",
                self.kind, self.count, self.bytes
            );
        }
        let mut label = format!(
            "{} · {} decisions · {} included · {} excluded",
            self.kind, self.count, self.included, self.excluded
        );
        for (n, name) in [
            (self.count - self.included - self.excluded, "unknown"),
            (self.warnings, "warning"),
        ] {
            if n > 0 {
                let _ = write!(
                    label,
                    " · {n} {name}{}",
                    if n > 1 && name == "warning" { "s" } else { "" }
                );
            }
        }
        for (reason, (count, _)) in self.reasons.iter().take(4) {
            let _ = write!(label, " · {reason} × {count}");
        }
        label
    }
}
fn field<'a>(e: &'a NetlogEvent, label: &str) -> Option<&'a str> {
    e.fields
        .iter()
        .find(|f| f.label == label)
        .map(|f| f.value.as_str())
}

impl RequestInfo {
    fn include(&mut self, direct: bool, only_direct: bool) -> bool {
        if direct {
            self.direct += 1;
            true
        } else {
            self.related += 1;
            !only_direct
        }
    }

    fn new(requests: &Requests, r: &super::Request) -> Self {
        let hops = requests.own(r.source);
        let at = hops
            .iter()
            .position(|h| h.original == r.original)
            .unwrap_or_default();
        Self {
            destination: sources::destination_label(&r.destination),
            host: r.host.clone(),
            status: r.status,
            previous: at
                .checked_sub(1)
                .and_then(|n| hops.get(n))
                .map(|h| h.original.clone()),
            next: hops.get(at + 1).map(|h| h.original.clone()),
            ..RequestInfo::default()
        }
    }

    fn add_jump(&mut self, r: &super::Request, event: Option<&NetlogEvent>, id: usize) {
        let label = if r.sent_headers == Some(id) {
            Some("Request headers")
        } else if r.received_headers == Some(id)
            || (r.received_headers.is_none()
                && event
                    .is_some_and(|e| e.event_type == "URL_REQUEST_FAKE_RESPONSE_HEADERS_CREATED"))
        {
            Some("Response headers")
        } else if event.is_some_and(|e| e.event_type.starts_with("COOKIE_")) {
            Some("Cookie decisions")
        } else {
            None
        };
        if let Some(label) = label
            && !self.jumps.iter().any(|j| j.0 == label)
        {
            self.jumps.push((label, id));
        }
        if r.result_kind == "failed" && r.outcome == Some(id) {
            self.jumps.push(("Final failure", id));
        }
    }
}
