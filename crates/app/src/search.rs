//! Explicit searches over immutable snapshots of retained evidence.
use crate::{AppError, BodyAvailability, BodyStore, ErrorCategory, inspector};
use regex::{Regex, RegexBuilder};
use regex_automata::nfa::thompson::{NFA, WhichCaptures};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    num::NonZeroU64,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use stream::Source;
use transmog_core::{intercept::ExchangeId, observe::ExchangeBoundary};
use transmog_session::{ApplicationSessionService, SessionSnapshot};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

fn metadata_text(snapshot: &SessionSnapshot) -> String {
    let target = snapshot.metadata.original_target.as_target();
    let mut url = crate::request_actions::target_url(target);
    if let Some(alias) = crate::sessions::url_without_default_port(&url) {
        url.push('\n');
        url.push_str(&alias);
    }
    if target.path == "*" {
        url.push_str("\nOPTIONS *");
    }
    format!(
        "{url}\n{:?}\n{}\n{}",
        snapshot.metadata.client_identity,
        snapshot
            .request_heads
            .last()
            .map_or("", |head| head.head.method.as_str()),
        snapshot
            .response_heads
            .last()
            .map_or_else(String::new, |head| head.head.status.to_string())
    )
}
// The label is repeated once per occurrence. Keep the ordinal and
// preview here, and search the complete name and value in header_text.
fn header_label(field: &transmog_core::HeaderField, index: usize) -> String {
    let name = field.name();
    let prefix = &name[..name.len().min(128)];
    let suffix = if prefix.len() < name.len() { "…" } else { "" };
    format!(
        "{}{suffix} · field {}",
        String::from_utf8_lossy(prefix),
        index + 1
    )
}
fn header_text(field: &transmog_core::HeaderField) -> String {
    format!(
        "{}: {}",
        String::from_utf8_lossy(field.name()),
        if field.is_redacted() {
            String::new()
        } else {
            String::from_utf8_lossy(field.value()).into_owned()
        }
    )
}
fn scoped_headers<'a>(
    snapshot: &'a SessionSnapshot,
    request: &TrafficSearchRequest,
) -> Vec<(ExchangeBoundary, &'a transmog_core::HeaderBlock)> {
    snapshot
        .request_heads
        .iter()
        .filter(|_| request.request_headers)
        .map(|head| (head.boundary, &head.head.headers))
        .chain(
            snapshot
                .response_heads
                .iter()
                .filter(|_| request.response_headers)
                .map(|head| (head.boundary, &head.head.headers)),
        )
        .collect()
}

/// Highlighted occurrence in original decoded text, never in its normalized copy.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSearchMatch {
    /// Original HTTP boundary, or metadata.
    pub boundary: String,
    /// Header name and stable original field index, or body/metadata label.
    pub field: String,
    /// UTF-16 start offset in this field, matching browser string indexing.
    pub start_utf16: usize,
    /// UTF-16 end offset; a zero-width regex can have equal offsets.
    pub end_utf16: usize,
    /// Original text immediately before the match (bounded context).
    pub before: String,
    /// Original matched text, bounded to 160 Unicode scalars.
    pub matched: String,
    /// Original text immediately after the match (bounded context).
    pub after: String,
    /// A long match has been shortened for presentation only.
    pub shortened: bool,
}
/// Bounded, on-demand locations for one entry in a saved search result.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSearchEntry {
    /// Workspace traffic entry identity.
    pub entry_id: String,
    /// At most 200 highlighted occurrences, in document order.
    pub matches: Vec<TrafficSearchMatch>,
    /// More occurrences exist beyond the presentation budget.
    pub more_matches: bool,
}
const MAX_ENTRY_MATCHES: usize = 200;

#[path = "search_index.rs"]
mod index;
#[cfg(test)]
#[path = "search_locations.rs"]
mod locations;
#[path = "search_stream.rs"]
mod stream;

const MAX_PATTERN: usize = 4096;
const MAX_TEXT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RESULTS: usize = 200_000;

/// String or bounded linear-time regular expression matching.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrafficSearchMode {
    /// Literal substring matching.
    Text,
    /// Rust regular expressions with a finite compilation budget.
    Regex,
}
/// One explicit content search; binary bodies are quietly inapplicable.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)] // Independent search scopes and matching options.
pub struct TrafficSearchRequest {
    /// Caller operation identity for cancellation and stale responses.
    pub operation_id: String,
    /// Literal text or regular expression.
    pub pattern: String,
    /// Matching engine.
    pub mode: TrafficSearchMode,
    /// Preserve character case when comparing.
    pub case_sensitive: bool,
    /// Remove Unicode combining accents for literal string searches.
    pub ignore_diacritics: bool,
    /// Include URL, method, process, PID and status.
    pub metadata: bool,
    /// Search retained request headers.
    pub request_headers: bool,
    /// Search retained response headers.
    pub response_headers: bool,
    /// Include decoded original request bodies (falling back to upstream bodies).
    pub request_bodies: bool,
    /// Include decoded text client-response bodies.
    pub response_bodies: bool,
    /// Maximum bytes per stored body, decoding layer and text stream message.
    /// None adds no size limit. Scoped HTTP searches also enforce their own budget.
    pub body_limit_bytes: Option<NonZeroU64>,
}
/// Progress without changing existing results or selections.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSearchProgress {
    /// Caller operation identity.
    pub operation_id: String,
    /// Entries examined.
    pub completed: usize,
    /// Snapshot entry count.
    pub total: usize,
}
/// Complete snapshot result used for both paging and selecting all matches.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSearchResult {
    /// Opaque bounded query handle; IDs need not be resent on every page.
    pub id: String,
    /// Caller operation identity.
    pub operation_id: String,
    /// Every matching entry, including off-page matches, in admission order.
    pub ids: Vec<String>,
    /// Number of entries in the searched snapshot.
    pub examined: usize,
    /// Inapplicable binary bodies; no user prompt is needed for these.
    pub binary_bodies: usize,
    /// Text bodies unavailable or not safely decodable.
    pub unavailable_bodies: usize,
    /// HTTP bodies skipped by the chosen size limit.
    pub oversized_bodies: usize,
    /// Individual text stream messages skipped by the chosen size limit.
    pub oversized_messages: usize,
}

struct SavedSearch {
    token: String,
    ids: Arc<HashSet<String>>,
    // Keep ID filters usable independently of the cached match details.
    index: Option<Arc<index::Index>>,
}

#[derive(Default)]
struct SearchOperation {
    canceled: Arc<AtomicBool>,
    retained: HashSet<ExchangeId>,
    evicted: HashSet<(ExchangeId, &'static str)>,
}

#[derive(Default)]
struct SearchState {
    operations: HashMap<String, SearchOperation>,
    results: VecDeque<SavedSearch>,
}
// One live store can supply multiple workspaces. Weak subscriptions let
// each close independently, even while the proxy continues capturing.
#[derive(Default)]
pub(crate) struct BodyEvictions(Mutex<Vec<std::sync::Weak<Mutex<SearchState>>>>);

impl BodyEvictions {
    pub(crate) fn watch(&self, searches: &SearchRegistry) {
        let observer = Arc::downgrade(&searches.state);
        let mut observers = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        observers.retain(|old| old.strong_count() != 0);
        if !observers.iter().any(|old| old.ptr_eq(&observer)) {
            observers.push(observer);
        }
    }

    pub(crate) fn evicted(&self, id: ExchangeId, boundary: &'static str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|observer| {
                let Some(state) = observer.upgrade() else {
                    return false;
                };
                let mut state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for op in state.operations.values_mut() {
                    if op.retained.contains(&id) {
                        op.evicted.insert((id, boundary));
                    }
                }
                for result in &mut state.results {
                    if result
                        .index
                        .as_ref()
                        .is_some_and(|index| index.has_body(id, boundary))
                    {
                        result.index = None;
                    }
                }
                true
            });
    }
}

#[derive(Clone, Default)]
pub(crate) struct SearchRegistry {
    state: Arc<Mutex<SearchState>>,
}
impl SearchRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, SearchState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(crate) fn forget(&self, ids: &[ExchangeId]) {
        if ids.is_empty() {
            return;
        }
        let mut state = self.lock();
        for operation in state.operations.values_mut() {
            for id in ids {
                operation.retained.remove(id);
            }
        }
        for result in &mut state.results {
            if result
                .index
                .as_ref()
                .is_some_and(|index| ids.iter().any(|id| index.contains(id)))
            {
                result.index = None;
            }
        }
    }

    pub(crate) fn deferred_forget(&self) -> impl Fn(&[ExchangeId]) + Send + Sync + 'static {
        let state = Arc::downgrade(&self.state);
        move |ids| {
            if let Some(state) = state.upgrade() {
                Self { state }.forget(ids);
            }
        }
    }

    pub(crate) fn discard(&self) {
        let mut state = self.lock();
        for operation in state.operations.values() {
            operation.canceled.store(true, Ordering::Release);
        }
        state.results.clear();
    }

    pub(crate) fn cancel(&self, id: &str) {
        if let Some(operation) = self.lock().operations.get(id) {
            operation.canceled.store(true, Ordering::Release);
        }
    }
    pub(crate) fn resolve(
        &self,
        id: Option<&str>,
    ) -> Result<Option<Arc<HashSet<String>>>, AppError> {
        id.map(|id| {
            self.lock()
                .results
                .iter()
                .find(|result| result.token == id)
                .map(|result| result.ids.clone())
                .ok_or_else(|| unavailable("Search results expired. Run the search again."))
        })
        .transpose()
    }
    pub(crate) async fn entry(
        &self,
        search_id: &str,
        id: &str,
        offset: usize,
        service: ApplicationSessionService,
        store: Option<BodyStore>,
        traces: crate::traces::TraceRegistry,
    ) -> Result<TrafficSearchEntry, AppError> {
        let index = self
            .lock()
            .results
            .iter()
            .find(|result| result.token == search_id && result.ids.contains(id))
            .and_then(|result| result.index.clone())
            .ok_or_else(|| {
                unavailable("This entry is not in the saved search result, or the search expired")
            })?;
        let id = ExchangeId(inspector::parse_session_id(id)?);
        tokio::task::spawn_blocking(move || {
            let snapshot = service
                .catalog()
                .get_metadata(id)
                .ok_or_else(|| unavailable("This entry is no longer retained"))?;
            if snapshot.imported && index.has_payload(id) {
                traces.check_search_sources(std::iter::once(id))?;
            }
            index.read(&snapshot, store.as_ref(), offset)
        })
        .await
        .map_err(|_| unavailable("Match details worker failed"))?
    }
    pub(crate) async fn search(
        &self,
        request: TrafficSearchRequest,
        service: ApplicationSessionService,
        store: Option<BodyStore>,
        traces: crate::traces::TraceRegistry,
        progress: Arc<dyn Fn(TrafficSearchProgress) + Send + Sync>,
    ) -> Result<TrafficSearchResult, AppError> {
        let matcher = Matcher::new(&request)?;
        if request.operation_id.is_empty()
            || request.operation_id.len() > 128
            || !(request.metadata
                || (request.request_headers || request.response_headers)
                || request.request_bodies
                || request.response_bodies)
        {
            return Err(invalid("Choose search fields and a valid operation"));
        }
        let canceled = Arc::new(AtomicBool::new(false));
        {
            let mut state = self.lock();
            if state.operations.len() >= 4
                || state.operations.contains_key(&request.operation_id)
                || state
                    .operations
                    .values()
                    .any(|operation| !operation.canceled.load(Ordering::Acquire))
            {
                return Err(unavailable(
                    "Cancel the current search before starting another",
                ));
            }
            state.operations.insert(
                request.operation_id.clone(),
                SearchOperation {
                    canceled: canceled.clone(),
                    ..SearchOperation::default()
                },
            );
        }
        let registration = Arc::new(Registration {
            registry: self.clone(),
            operation: request.operation_id.clone(),
        });
        let worker = registration.clone();
        let cancellation = ScopedCancellation(canceled.clone());
        let runtime = tokio::runtime::Handle::current();
        let result = tokio::task::spawn_blocking(move || {
            let result = runtime.block_on(scan(
                &request,
                &matcher,
                &service,
                store.as_ref(),
                &canceled,
                progress.as_ref(),
                ScanTarget::Desktop(&worker),
            ))?;
            if let Some(index) = &result.1 {
                traces.check_search_sources(index.payload_entries())?;
            }
            Ok::<_, AppError>(result)
        })
        .await;
        let (mut result, index) =
            result.map_err(|_| unavailable("Traffic search worker failed"))??;
        check_canceled(&cancellation.0)?;
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random)
            .map_err(|_| unavailable("Search result identity could not be created"))?;
        result.id = format!("search-{:032x}", u128::from_le_bytes(random));
        let ids = Arc::new(result.ids.iter().cloned().collect());
        let mut state = self.lock();
        check_canceled(&cancellation.0)?;
        let index = index.expect("desktop searches save an index");
        let operation = &state.operations[&registration.operation];
        if !index.still_retained(operation) {
            return Err(unavailable(
                "The retained evidence changed. Search again to refresh matches.",
            ));
        }
        if state.results.len() == 8 {
            state.results.pop_front();
        }
        state.results.push_back(SavedSearch {
            token: result.id.clone(),
            ids,
            index: Some(Arc::new(index)),
        });
        Ok(result)
    }
}

// A dropped UI future cancels the work. Keep its slot until the blocking
// worker actually exits, even when no one is waiting for the response.
struct Registration {
    registry: SearchRegistry,
    operation: String,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.registry.lock().operations.remove(&self.operation);
    }
}

enum Matcher {
    Text(stream::Literal),
    Alternatives(Vec<stream::Literal>),
    Regex { fast: Regex, nfa: NFA },
}
impl Matcher {
    fn new(request: &TrafficSearchRequest) -> Result<Self, AppError> {
        if request.pattern.is_empty() {
            return Err(invalid("Enter search text"));
        }
        match request.mode {
            TrafficSearchMode::Text => {
                let pattern = normalize(
                    &request.pattern,
                    request.case_sensitive,
                    request.ignore_diacritics,
                );
                if pattern.is_empty() {
                    return Err(invalid(
                        "Enter at least one character after ignoring accents",
                    ));
                }
                Ok(Self::Text(stream::Literal::new(
                    &pattern,
                    request.case_sensitive,
                    request.ignore_diacritics,
                )))
            }
            TrafficSearchMode::Regex => {
                if request.ignore_diacritics {
                    return Err(invalid("Ignore accents is available for text matching"));
                }
                let fast = RegexBuilder::new(&request.pattern)
                    .case_insensitive(!request.case_sensitive)
                    .size_limit(8 * 1024 * 1024)
                    .dfa_size_limit(16 * 1024 * 1024)
                    .build()
                    .map_err(|error| invalid(&format!("Invalid regular expression: {error}")))?;
                let nfa = NFA::compiler()
                    .syntax(
                        regex_automata::util::syntax::Config::new()
                            .case_insensitive(!request.case_sensitive),
                    )
                    .configure(
                        NFA::config()
                            .which_captures(WhichCaptures::None)
                            .nfa_size_limit(Some(8 * 1024 * 1024)),
                    )
                    .build(&request.pattern)
                    .map_err(|error| invalid(&format!("Invalid regular expression: {error}")))?;
                if let Some(matcher) = stream::Literal::from_regex(&nfa) {
                    return Ok(matcher);
                }
                Ok(Self::Regex { fast, nfa })
            }
        }
    }
    #[cfg(test)]
    fn matches(&self, value: &str) -> bool {
        self.contains(&Source::text(value), &AtomicBool::new(false))
            .unwrap()
    }
}
fn normalize(value: &str, case_sensitive: bool, ignore_diacritics: bool) -> String {
    let value = if ignore_diacritics {
        value
            .nfd()
            .filter(|character| !is_combining_mark(*character))
            .collect()
    } else {
        value.to_owned()
    };
    if case_sensitive {
        value
    } else {
        value.to_lowercase()
    }
}

fn check_canceled(canceled: &AtomicBool) -> Result<(), AppError> {
    if canceled.load(Ordering::Acquire) {
        return Err(unavailable("Traffic search canceled"));
    }
    Ok(())
}

struct Scan<'a> {
    matcher: &'a Matcher,
    canceled: &'a AtomicBool,
    index: Option<index::Builder>,
}

impl Scan<'_> {
    fn field(
        &mut self,
        entry: &mut index::Entry,
        boundary: &str,
        field: &str,
        text: &str,
    ) -> Result<bool, AppError> {
        check_canceled(self.canceled)?;
        if let Some(index) = &mut self.index {
            index.field(
                entry,
                &Source::text(text),
                &mut self.matcher.cursor(),
                boundary,
                field,
                self.canceled,
            )?;
            Ok(false)
        } else {
            // Scoped API searches only need to know whether the entry matched.
            self.matcher.contains(&Source::text(text), self.canceled)
        }
    }

    async fn entry(
        &mut self,
        snapshot: &SessionSnapshot,
        request: &TrafficSearchRequest,
        store: Option<&BodyStore>,
        scope: Option<&ScanScope>,
        result: &mut TrafficSearchResult,
    ) -> Result<bool, AppError> {
        let mut entry = index::Entry::default();
        if request.metadata {
            let text = metadata_text(snapshot);
            if self.field(
                &mut entry,
                "metadata",
                "URL, method, process, PID and status",
                &text,
            )? {
                return Ok(true);
            }
            if !snapshot.imported && entry.count != 0 {
                entry.include_metadata(&text);
            }
        }
        for (head, headers) in scoped_headers(snapshot, request) {
            let start = entry.count;
            let boundary = inspector::boundary(head);
            for (index, field) in headers.iter().enumerate() {
                let omitted = scope.is_some_and(|scope| {
                    (scope.omit_header)(&String::from_utf8_lossy(field.name()))
                });
                let text = if omitted {
                    String::from_utf8_lossy(field.name()).into_owned()
                } else {
                    header_text(field)
                };
                if self.field(&mut entry, &boundary, &header_label(field, index), &text)? {
                    return Ok(true);
                }
            }
            if !snapshot.imported && entry.count != start {
                entry.include_headers(head, headers);
            }
        }
        let limit = request.body_limit_bytes.map_or(u64::MAX, NonZeroU64::get);
        for (enabled, direction) in [
            (request.request_bodies, true),
            (request.response_bodies, false),
        ] {
            if !enabled {
                continue;
            }
            check_canceled(self.canceled)?;
            match search_body(
                self,
                &mut entry,
                snapshot.exchange_id,
                store,
                direction,
                limit,
            )
            .await?
            {
                BodyText::Searched(true) if scope.is_some() => return Ok(true),
                BodyText::Searched(_) => {}
                BodyText::Binary => result.binary_bodies += 1,
                BodyText::Unavailable => result.unavailable_bodies += 1,
                BodyText::Oversized => result.oversized_bodies += 1,
            }
        }
        for item in &snapshot.stream_history.items {
            check_canceled(self.canceled)?;
            if !stream_searchable(item, request) {
                continue;
            }
            // Imported messages can be lazy. Check their recorded length before I/O.
            if item.message.byte_count > limit {
                result.oversized_messages += 1;
                continue;
            }
            if let Ok(message) = item.read() {
                if message.payload.len() as u64 > limit {
                    result.oversized_messages += 1;
                    continue;
                }
                if self.field(
                    &mut entry,
                    "stream",
                    &format!("{} message {}", message.sender, item.sequence),
                    &String::from_utf8_lossy(&message.payload),
                )? {
                    return Ok(true);
                }
            } else {
                result.unavailable_bodies += 1;
                if scope.is_some() {
                    break;
                }
            }
        }
        Ok(self
            .index
            .as_mut()
            .is_some_and(|index| index.commit(snapshot, entry)))
    }
}

enum ScanTarget<'a> {
    Desktop(&'a Registration),
    Scoped(&'a ScanScope),
}

async fn scan(
    request: &TrafficSearchRequest,
    matcher: &Matcher,
    service: &ApplicationSessionService,
    store: Option<&BodyStore>,
    canceled: &AtomicBool,
    progress: &(dyn Fn(TrafficSearchProgress) + Send + Sync),
    target: ScanTarget<'_>,
) -> Result<(TrafficSearchResult, Option<index::Index>), AppError> {
    if let Some(store) = store {
        store
            .flush()
            .map_err(|_| unavailable("Recent body data could not be synchronized"))?;
    }
    // Snapshot only visible IDs. Release bookkeeping stays bounded by
    // this set even as later traffic enters and leaves a rolling catalog.
    let mut entries = service.catalog().ordered_visible_ids();
    let scope = match target {
        ScanTarget::Desktop(registration) => {
            if let Some(store) = store
                && (request.request_bodies || request.response_bodies)
            {
                store.watch_search_evictions(&registration.registry);
            }
            let retained = entries.iter().copied().collect();
            registration
                .registry
                .lock()
                .operations
                .get_mut(&registration.operation)
                .expect("registered worker")
                .retained = retained;
            None
        }
        ScanTarget::Scoped(scope) => {
            entries.retain(|id| scope.ids.contains(id));
            if entries.len() > MAX_RESULTS {
                return Err(invalid("The search snapshot exceeds the entry limit"));
            }
            Some(scope)
        }
    };
    let mut worker = Scan {
        matcher,
        canceled,
        index: scope.is_none().then(index::Builder::new),
    };
    let mut result = TrafficSearchResult {
        id: String::new(),
        operation_id: request.operation_id.clone(),
        ids: Vec::new(),
        examined: entries.len(),
        binary_bodies: 0,
        unavailable_bodies: 0,
        oversized_bodies: 0,
        oversized_messages: 0,
    };
    for (position, id) in entries.iter().enumerate() {
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Traffic search canceled"));
        }
        let Some(snapshot) = service.catalog().get(*id) else {
            continue;
        };
        if worker
            .entry(&snapshot, request, store, scope, &mut result)
            .await?
        {
            result.ids.push(format!("{:032x}", id.0));
        }
        if position % 64 == 0 || position + 1 == entries.len() {
            progress(TrafficSearchProgress {
                operation_id: request.operation_id.clone(),
                completed: position + 1,
                total: entries.len(),
            });
        }
    }
    if canceled.load(Ordering::Acquire) {
        return Err(unavailable("Traffic search canceled"));
    }
    Ok((result, worker.index.map(index::Builder::finish)))
}

struct ScanScope {
    ids: HashSet<ExchangeId>,
    omit_header: fn(&str) -> bool,
}

/// Cancellation of the awaiting API also stops its independent search worker.
struct ScopedCancellation(Arc<AtomicBool>);
impl Drop for ScopedCancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(crate) async fn search_scoped(
    request: TrafficSearchRequest,
    ids: Vec<String>,
    service: ApplicationSessionService,
    store: Option<BodyStore>,
    omit_header: fn(&str) -> bool,
) -> Result<TrafficSearchResult, AppError> {
    if request.pattern.len() > MAX_PATTERN {
        return Err(invalid("Enter up to 4096 bytes of search text"));
    }
    let matcher = Matcher::new(&request)?;
    if ids.len() > MAX_RESULTS {
        return Err(invalid("The search snapshot exceeds the entry limit"));
    }
    let ids = ids
        .iter()
        .map(|id| inspector::parse_session_id(id).map(ExchangeId))
        .collect::<Result<HashSet<_>, _>>()?;
    let scope = ScanScope { ids, omit_header };
    let cancel = ScopedCancellation(Arc::new(AtomicBool::new(false)));
    let canceled = cancel.0.clone();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(scan(
            &request,
            &matcher,
            &service,
            store.as_ref(),
            &canceled,
            &|_| {},
            ScanTarget::Scoped(&scope),
        ))
    })
    .await
    .map_err(|_| unavailable("Traffic search worker failed"))?
    .map(|(result, _)| result)
}

enum BodyText {
    Searched(bool),
    Oversized,
    Binary,
    Unavailable,
}

// Feed the matcher directly from the retained reader. Only undecided
// matches (including regex rewinds) and snippet context need to survive
// between chunks. Nothing is published until decoding and validation finish.
struct BodyWriter<'a> {
    collector: crate::capture_text::TextCollector<'a>,
    cursor: stream::Cursor<'a>,
    index: Option<&'a mut index::Builder>,
    entry: &'a mut index::Entry,
    boundary: &'static str,
    canceled: &'a AtomicBool,
    text: String,
    base: usize,
    matched: bool,
    error: Option<AppError>,
}

impl<'a> BodyWriter<'a> {
    fn new(
        scan: &'a mut Scan<'_>,
        entry: &'a mut index::Entry,
        boundary: &'static str,
        charset: Option<&'a str>,
    ) -> Self {
        Self {
            collector: crate::capture_text::TextCollector::new(charset),
            cursor: scan.matcher.cursor(),
            index: scan.index.as_mut(),
            entry,
            boundary,
            canceled: scan.canceled,
            text: String::new(),
            base: 0,
            matched: false,
            error: None,
        }
    }

    fn feed(&mut self, chunk: String, complete: bool) -> Result<(), AppError> {
        if self.matched && self.index.is_none() {
            return Ok(());
        }
        if self.text.is_empty() {
            self.text = chunk;
        } else {
            self.text.push_str(&chunk);
        }
        let input = Source::part(&self.text, self.base, complete);
        if let Some(index) = &mut self.index {
            self.matched |= index.field(
                self.entry,
                &input,
                &mut self.cursor,
                self.boundary,
                "Decoded text body",
                self.canceled,
            )?;
        } else {
            self.matched = self.cursor.contains(&input, self.canceled)?;
        }
        if !complete {
            let discard = self
                .text
                .floor_char_boundary(self.cursor.retain_from().saturating_sub(self.base));
            self.text.drain(..discard);
            self.base += discard;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Option<bool>, AppError> {
        let Some(tail) = self.collector.finish() else {
            return Ok(None);
        };
        self.feed(tail, true)?;
        Ok(Some(self.matched))
    }
}

impl std::io::Write for BodyWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        for chunk in bytes.chunks(stream::CHUNK) {
            self.collector.append(chunk);
            if let Some(text) = self.collector.take_chunk()
                && !text.is_empty()
                && let Err(error) = self.feed(text, false)
            {
                self.error = Some(error);
                return Err(std::io::Error::other("Traffic search interrupted"));
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn search_body(
    scan: &mut Scan<'_>,
    entry: &mut index::Entry,
    id: ExchangeId,
    store: Option<&BodyStore>,
    request_body: bool,
    limit: u64,
) -> Result<BodyText, AppError> {
    let canceled = scan.canceled;
    let restricted = scan.index.is_none();
    let Some(store) = store else {
        return Ok(BodyText::Unavailable);
    };
    let bodies = store.metadata(id);
    let (primary, fallback) = if request_body {
        ("client-request", "upstream-request")
    } else {
        ("client-response", "upstream-response")
    };
    let Some(metadata) = bodies
        .iter()
        .find(|body| body.boundary == primary)
        .or_else(|| bodies.iter().find(|body| body.boundary == fallback))
    else {
        return Ok(BodyText::Unavailable);
    };
    let boundary = match metadata.boundary {
        "client-request" => ExchangeBoundary::ClientRequest,
        "upstream-request" => ExchangeBoundary::UpstreamRequest,
        "client-response" => ExchangeBoundary::ClientResponse,
        _ => ExchangeBoundary::UpstreamResponse,
    };
    if metadata
        .media_type
        .as_deref()
        .is_some_and(|mime| !inspector::is_text_media_type(mime))
    {
        return Ok(BodyText::Binary);
    }
    if metadata.availability != BodyAvailability::Complete {
        return Ok(BodyText::Unavailable);
    }
    // Report a caller-selected skip separately from evidence unavailable
    // under the scoped API's own HTTP decoding budget.
    let (limit, oversized) = if restricted && limit > MAX_TEXT_BYTES {
        (MAX_TEXT_BYTES, BodyText::Unavailable)
    } else {
        (limit, BodyText::Oversized)
    };
    if metadata.length_known && metadata.retained_bytes > limit {
        return Ok(oversized);
    }
    let Ok(mut lease) = store.open_complete(id, boundary) else {
        return Ok(BodyText::Unavailable);
    };
    let before = entry.count;
    let mut text = BodyWriter::new(scan, entry, metadata.boundary, metadata.charset.as_deref());
    if let Err(error) = crate::response_file::decode_into(
        &mut lease,
        &mut text,
        &metadata.content_codings,
        metadata.length_known.then_some(metadata.retained_bytes),
        limit,
        canceled,
    )
    .await
    {
        if let Some(error) = text.error {
            return Err(error);
        }
        check_canceled(canceled)?;
        entry.rollback(before);
        return Ok(if error.category == ErrorCategory::Limit {
            oversized
        } else {
            BodyText::Unavailable
        });
    }
    check_canceled(canceled)?;
    let Some(matched) = text.finish()? else {
        entry.rollback(before);
        return Ok(
            if metadata
                .media_type
                .as_deref()
                .is_some_and(inspector::is_text_media_type)
            {
                BodyText::Unavailable
            } else {
                BodyText::Binary
            },
        );
    };
    if matched && !restricted {
        entry.include_body(metadata.boundary);
    }
    Ok(BodyText::Searched(matched))
}

fn invalid(message: &str) -> AppError {
    AppError::new(ErrorCategory::InvalidInput, message, false)
}
fn unavailable(message: &str) -> AppError {
    AppError::new(ErrorCategory::Unavailable, message, true)
}

fn stream_searchable(
    item: &transmog_core::stream::StreamItem,
    request: &TrafficSearchRequest,
) -> bool {
    matches!(item.message.kind.as_str(), "text" | "event")
        && if item.message.sender == "client" {
            request.request_bodies
        } else {
            request.response_bodies
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppConfig, Application, BodyStoreConfig, SessionQueryInput, TraceImportRequest};
    use std::{fs::File, io::Write};

    fn request(pattern: &str) -> TrafficSearchRequest {
        TrafficSearchRequest {
            operation_id: "test-search".into(),
            pattern: pattern.into(),
            mode: TrafficSearchMode::Text,
            case_sensitive: false,
            ignore_diacritics: false,
            metadata: false,
            request_headers: false,
            response_headers: false,
            request_bodies: false,
            response_bodies: true,
            body_limit_bytes: None,
        }
    }
    async fn fixture(root: &std::path::Path) -> Application {
        let encoded =
            inspector::encode_content(&["gzip".into()], "Café compressed body".as_bytes().to_vec())
                .await
                .unwrap();
        encoded_fixture(root, encoded).await
    }

    async fn encoded_fixture(root: &std::path::Path, encoded: Vec<u8>) -> Application {
        let path = root.join("trace.saz");
        let utf16 = "CAFÉ Unicode body"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let payloads = [
            (
                "text/plain; charset=utf-8",
                encoded,
                "Content-Encoding: gzip\r\n",
            ),
            ("text/plain; charset=utf-16le", utf16, ""),
            ("image/png", vec![0, 255, 1, 2], ""),
        ];
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        for (index, (mime, bytes, coding)) in payloads.into_iter().enumerate() {
            let source = index + 1;
            let upload = "Upload Café";
            let request = format!(
                "POST https://example.invalid/{source} HTTP/1.1\r\nX-Long: {}END-NEEDLE\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n{upload}",
                "x".repeat(7000),
                upload.len()
            );
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\n{coding}Content-Length: {}\r\n\r\n",
                bytes.len()
            )
            .into_bytes();
            response.extend(bytes);
            for (name, bytes) in [
                (format!("raw/{source}_c.txt"), request.into_bytes()),
                (format!("raw/{source}_s.txt"), response),
            ] {
                zip.start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(&bytes).unwrap();
            }
        }
        zip.finish().unwrap();
        let application = Application::new(AppConfig {
            body_store: Some(BodyStoreConfig::product_default(root.join("bodies"))),
            ..AppConfig::default()
        })
        .unwrap();
        application
            .import_trace(
                TraceImportRequest {
                    password: None,
                    path,
                    operation_id: "import".into(),
                    max_file_bytes: 64 * 1024 * 1024,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        application
    }
    #[tokio::test]
    async fn search_size_limit_is_per_body_and_inclusive() {
        let root = tempfile::tempdir().unwrap();
        let app = fixture(root.path()).await;
        let mut query = request("Upload");
        query.request_bodies = true;
        let length = "Upload Café".len() as u64;
        query.body_limit_bytes = NonZeroU64::new(length - 1);
        let skipped = app
            .search_traffic(query.clone(), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(skipped.ids, [] as [String; 0]);
        assert_eq!(skipped.oversized_bodies, 5);
        assert_eq!(skipped.binary_bodies, 1);
        assert_eq!(skipped.unavailable_bodies, 0);

        query.body_limit_bytes = NonZeroU64::new(length);
        let included = app.search_traffic(query, Arc::new(|_| {})).await.unwrap();
        assert_eq!(included.ids.len(), 3);
        assert_eq!(included.oversized_bodies, 2);
        assert_eq!(included.binary_bodies, 1);

        let mut scoped = request("Upload");
        scoped.request_bodies = true;
        scoped.response_bodies = false;
        scoped.body_limit_bytes = NonZeroU64::new(length - 1);
        let result = app
            .search_traffic_scoped(scoped, included.ids, |_| false)
            .await
            .unwrap();
        assert_eq!(result.ids, [] as [String; 0]);
        assert_eq!(result.oversized_bodies, 3);
        assert_eq!(result.unavailable_bodies, 0);
    }

    #[tokio::test]
    async fn decoded_size_limit_discards_early_matches_but_preserves_headers() {
        let root = tempfile::tempdir().unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(b"earlyneedle").unwrap();
        for i in 0..10_000 {
            writeln!(encoder, "repeated log entry {i:05}").unwrap();
        }
        let compressed = encoder.finish().unwrap();
        let limit = stream::CHUNK * 2;
        assert!(compressed.len() < limit);
        let app = encoded_fixture(root.path(), compressed).await;
        let mut query = request("needle");
        query.request_headers = true;
        query.body_limit_bytes = NonZeroU64::new(limit as u64);
        let result = app
            .search_traffic(query.clone(), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(result.ids.len(), 3);
        assert_eq!(result.oversized_bodies, 1);
        assert_eq!(result.unavailable_bodies, 0);
        for id in &result.ids {
            let page = app.traffic_search_entry(&result.id, id).await.unwrap();
            assert_eq!(page.matches.len(), 1);
            assert_eq!(page.matches[0].boundary, "client-request");
        }
        query.body_limit_bytes = None;
        query.request_headers = false;
        let full = app.search_traffic(query, Arc::new(|_| {})).await.unwrap();
        assert_eq!(full.ids.len(), 1);
        assert_eq!(full.oversized_bodies, 0);
    }

    #[tokio::test]
    async fn desktop_search_and_decoded_pages_reach_past_the_old_body_budget() {
        let root = tempfile::tempdir().unwrap();
        let offset = 16 * 1024 * 1024 + 100;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
        encoder.write_all(&vec![b'a'; offset]).unwrap();
        let marker = "z".repeat(5000) + " end";
        encoder.write_all(marker.as_bytes()).unwrap();
        let app = encoded_fixture(root.path(), encoder.finish().unwrap()).await;
        let mut query = request(&marker);
        query.case_sensitive = true;
        let result = app.search_traffic(query, Arc::new(|_| {})).await.unwrap();
        assert_eq!(result.ids.len(), 1);
        let id = &result.ids[0];
        let mut scoped = request("end");
        scoped.body_limit_bytes = NonZeroU64::new(32 * 1024 * 1024);
        let bounded = app
            .search_traffic_scoped(scoped, vec![id.clone()], |_| false)
            .await
            .unwrap();
        assert_eq!(bounded.ids, [] as [String; 0]);
        assert_eq!(bounded.oversized_bodies, 0);
        assert_eq!(bounded.unavailable_bodies, 1);

        let preview = app
            .inspect_body(crate::BodyInspectionRequest {
                session_id: id.clone(),
                boundary: "client-response".into(),
                representation: crate::BodyRepresentation::OriginalText,
                decode_content: true,
                offset: 0,
                max_bytes: Some(32),
            })
            .await
            .unwrap();
        assert!(preview.truncated && preview.decoded);
        assert_eq!(preview.display, "a".repeat(32));
        let page = app
            .capture_body_page(id.clone(), "client-response".into(), true, offset)
            .await
            .unwrap();
        assert_eq!(page.text, marker);
        assert!(!page.truncated);
        let request = crate::BodyRangeRequest {
            session_id: id.clone(),
            boundary: "client-response".into(),
            offset: offset.to_string(),
            max_bytes: Some(8192),
        };
        let page = app.read_body_page(request, true).await.unwrap();
        assert_eq!(page.bytes, marker.as_bytes());
        assert_eq!(page.total_bytes, (offset + marker.len()) as u64);
        assert_ne!(page.total_bytes, page.metadata.retained_bytes);
    }

    #[tokio::test]
    #[ignore = "338 MiB streaming search exercise"]
    async fn large_search_reads_the_final_page_without_the_original_body() {
        use std::io::Read as _;
        let bytes = 338_u64 * 1024 * 1024;
        let mut input = std::io::repeat(b'a')
            .take(bytes - 1001)
            .chain(std::io::repeat(b'x').take(1001));
        let cancel = AtomicBool::new(false);
        let matcher = Matcher::new(&request("x")).unwrap();
        let mut scan = Scan {
            matcher: &matcher,
            canceled: &cancel,
            index: Some(index::Builder::new()),
        };
        let mut entry = index::Entry::default();
        let mut writer = BodyWriter::new(&mut scan, &mut entry, "client-response", None);
        crate::response_file::decode_into(
            &mut input,
            &mut writer,
            &[],
            Some(bytes),
            u64::MAX,
            &cancel,
        )
        .await
        .unwrap();
        let app = url_fixture("http", "test.invalid", "test.invalid:80", 80);
        let snapshot = app
            .session_service()
            .catalog()
            .get_metadata(ExchangeId(1))
            .unwrap();
        assert!(writer.text.len() < stream::CHUNK);
        assert!(writer.base > usize::try_from(bytes).unwrap() - stream::CHUNK * 2);
        assert_eq!(writer.finish().unwrap(), Some(true));
        let mut index = scan.index.unwrap();
        assert!(index.commit(&snapshot, entry));
        let index = index.finish();
        let last = index.read(&snapshot, None, 1000).unwrap();
        assert_eq!(last.matches.len(), 1);
        assert_eq!(last.matches[0].end_utf16 as u64, bytes);
        assert!(!last.more_matches);
        assert!(index.read(&snapshot, None, 0).unwrap().more_matches);
    }

    #[test]
    fn indexed_pages_survive_dropping_the_source_text_and_reject_stale_evidence() {
        let app = url_fixture("http", "test.invalid", "test.invalid:80", 80);
        let mut snapshot = app
            .session_service()
            .catalog()
            .get_metadata(ExchangeId(1))
            .unwrap();
        let mut index = index::Builder::new();
        let mut entry = index::Entry::default();
        let matcher = Matcher::new(&request("💻")).unwrap();
        let canceled = AtomicBool::new(false);
        {
            let row = "x".repeat(99) + "💻";
            let text = row.repeat(5003);
            index
                .field(
                    &mut entry,
                    &Source::text(&text),
                    &mut matcher.cursor(),
                    "stream",
                    "server message 2",
                    &canceled,
                )
                .unwrap();
        }
        assert!(index.commit(&snapshot, entry));
        let index = index.finish();
        snapshot.last_sequence += 1;
        let last = index.read(&snapshot, None, 5000).unwrap();
        assert_eq!(last.matches.len(), 3);
        assert_eq!(last.matches[2].start_utf16, 5002 * 101 + 99);
        assert_eq!(last.matches[2].matched, "💻");
        assert_eq!(last.matches[2].after, "");
        assert!(!last.more_matches);
        let previous = index.read(&snapshot, None, 399).unwrap();
        assert_eq!(previous.matches.len(), 200);
        assert_eq!(previous.matches[0].before, "x".repeat(80));
        assert_eq!(previous.matches[199].start_utf16, 598 * 101 + 99);
        assert!(previous.more_matches);
        assert!(
            index
                .read(&snapshot, None, usize::MAX)
                .unwrap()
                .matches
                .is_empty()
        );
        snapshot.stream_history.evicted += 1;
        assert!(index.read(&snapshot, None, 0).is_err());
    }

    #[test]
    fn streamed_pages_keep_unicode_context_and_offsets_across_decoder_boundaries() {
        let text = format!(
            "{}{}🚦BEGIN{}END{} AΣ{}!",
            "abcdefgh".repeat(250),
            "p".repeat(stream::CHUNK - 2002),
            "💻".repeat(stream::CHUNK / 2),
            "a".repeat(420),
            "\u{301}".repeat(stream::CHUNK)
        );
        let app = url_fixture("http", "test.invalid", "test.invalid:80", 80);
        let snapshot = app
            .session_service()
            .catalog()
            .get_metadata(ExchangeId(1))
            .unwrap();
        let cancel = AtomicBool::new(false);
        for (pattern, mode) in [
            ("a", TrafficSearchMode::Text),
            ("🚦BEGIN", TrafficSearchMode::Text),
            ("ς", TrafficSearchMode::Text),
            ("(?s)BEGIN.*END|🚦|$", TrafficSearchMode::Regex),
            ("(?s)BEGIN.*absent|BEGIN|END", TrafficSearchMode::Regex),
        ] {
            let mut query = request(pattern);
            query.mode = mode;
            let matcher = Matcher::new(&query).unwrap();
            let expected = matcher.locations(
                &text,
                "client-response",
                "Decoded text body",
                usize::MAX,
                &mut 0,
            );
            assert!(!expected.is_empty(), "{pattern}");
            let mut scan = Scan {
                matcher: &matcher,
                canceled: &cancel,
                index: Some(index::Builder::new()),
            };
            let mut entry = index::Entry::default();
            let mut writer = BodyWriter::new(&mut scan, &mut entry, "client-response", None);
            for chunk in text.as_bytes().chunks(8192) {
                writer.write_all(chunk).unwrap();
            }
            assert_eq!(writer.finish().unwrap(), Some(true));
            let mut index = scan.index.unwrap();
            assert!(index.commit(&snapshot, entry));
            let index = index.finish();
            let mut actual = Vec::new();
            loop {
                let page = index.read(&snapshot, None, actual.len()).unwrap();
                assert!(!page.matches.is_empty());
                actual.extend(page.matches);
                if !page.more_matches {
                    break;
                }
            }
            assert_eq!(actual.len(), expected.len(), "{pattern}");
            for (a, b) in actual.iter().zip(expected) {
                assert_eq!(
                    serde_json::to_value(a).unwrap(),
                    serde_json::to_value(b).unwrap(),
                    "{pattern}"
                );
            }
        }
    }

    #[tokio::test]
    async fn invalid_trailing_bytes_discard_early_matches_and_scoped_search_stays_private() {
        let root = tempfile::tempdir().unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
        encoder.write_all(b"earlyneedle").unwrap();
        encoder.write_all(&vec![b'a'; stream::CHUNK * 2]).unwrap();
        encoder.write_all(&[0xff]).unwrap();
        let app = encoded_fixture(root.path(), encoder.finish().unwrap()).await;
        let result = app
            .search_traffic(request("earlyneedle"), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(result.ids, [] as [String; 0]);
        assert_eq!(result.unavailable_bodies, 1);
        assert_eq!(result.binary_bodies, 1);
        let mut both = request("needle");
        both.request_headers = true;
        let combined = app.search_traffic(both, Arc::new(|_| {})).await.unwrap();
        assert_eq!(combined.ids.len(), 3);
        for id in &combined.ids {
            let page = app.traffic_search_entry(&combined.id, id).await.unwrap();
            assert_eq!(page.matches.len(), 1);
            assert_eq!(page.matches[0].boundary, "client-request");
        }
        let mut input = request("END-NEEDLE");
        input.response_bodies = false;
        input.request_headers = true;
        let all = app
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions;
        let scoped = search_scoped(
            input,
            vec![all[0].id.clone()],
            app.service.clone(),
            app.body_store.clone(),
            |name| name.eq_ignore_ascii_case("X-Long"),
        )
        .await
        .unwrap();
        assert_eq!(scoped.ids, [] as [String; 0]);
        assert_eq!(app.searches.lock().results.len(), 2);
    }

    #[tokio::test]
    async fn page_over_occurrences_in_multiple_search_fields() {
        let root = tempfile::tempdir().unwrap();
        let app = fixture(root.path()).await;
        let mut input = request("x");
        input.response_bodies = false;
        input.request_headers = true;
        input.case_sensitive = true;
        let result = app.search_traffic(input, Arc::new(|_| {})).await.unwrap();
        let id = &result.ids[0];
        let first = app.traffic_search_entry(&result.id, id).await.unwrap();
        assert!(first.more_matches);
        let next = app
            .traffic_search_entry_page(&result.id, id, 200)
            .await
            .unwrap();
        assert_eq!(next.matches[0].start_utf16, first.matches[199].end_utf16);
        let last = app
            .traffic_search_entry_page(&result.id, id, 6999)
            .await
            .unwrap();
        // The final x in X-Long is followed by the x in Content-Type: text/plain.
        assert_eq!(last.matches.len(), 2);
        assert_ne!(last.matches[0].field, last.matches[1].field);
        assert!(!last.more_matches);
    }

    #[test]
    fn repeated_header_labels_leave_long_names_searchable() {
        let name = "x".repeat(70_000) + "-tail";
        let field = transmog_core::HeaderField::from_recorded(name, "value").unwrap();
        let label = header_label(&field, 8);
        assert!(label.ends_with("… · field 9"));
        assert!(label.len() < 160);
        let matcher = Matcher::new(&request("tail: value")).unwrap();
        let hits = matcher.locations(&header_text(&field), "client-request", &label, 200, &mut 0);
        assert_eq!(hits[0].start_utf16, 70_001);
    }

    #[test]
    fn string_options_and_bounded_regex_are_independent() {
        let mut input = request("cafe");
        assert!(!Matcher::new(&input).unwrap().matches("Café"));
        input.ignore_diacritics = true;
        assert!(Matcher::new(&input).unwrap().matches("CAFÉ"));
        assert!(Matcher::new(&input).unwrap().matches("Cafe\u{301}"));
        input.case_sensitive = true;
        assert!(!Matcher::new(&input).unwrap().matches("Café"));
        input.mode = TrafficSearchMode::Regex;
        input.ignore_diacritics = false;
        input.case_sensitive = false;
        input.pattern = "^caf[ée]$".into();
        assert!(Matcher::new(&input).unwrap().matches("CAFÉ"));
        input.pattern = "(".into();
        assert!(Matcher::new(&input).is_err());
    }
    fn url_fixture(scheme: &str, host: &str, authority: &str, port: u16) -> Application {
        use transmog_core::{
            ConnectionId, HttpLegVersion, SessionId, SessionMetadata, StreamId, Target,
            intercept::ExchangeMetadata,
            observe::{ObserverEvent, ObserverEventKind},
        };
        let app = Application::new(AppConfig::default()).unwrap();
        let mut session = SessionMetadata {
            session_id: SessionId(1),
            downstream_connection_id: ConnectionId(1),
            stream_id: StreamId(1),
            client_addr: "127.0.0.1:1".parse().unwrap(),
            client_identity: transmog_core::ClientIdentity::default(),
            proxy_addr: "127.0.0.1:2".parse().unwrap(),
            ingress_version: HttpLegVersion::Http1,
            egress_version: None,
        };
        for (id, path, authority, port) in [
            (1, "/other", authority.to_owned(), port),
            (2, "/assembler", authority.to_owned(), port),
            (3, "/assembler", authority.to_owned(), port),
            (
                4,
                "/assembler",
                format!("{}:8443", authority.rsplit_once(':').unwrap().0),
                8443,
            ),
        ] {
            session.session_id = SessionId(id);
            session.stream_id = StreamId(id);
            let target = Target {
                scheme: scheme.into(),
                host: host.into(),
                authority,
                port,
                path: path.into(),
                query: Some("section=news".into()),
            };
            app.session_service().catalog().apply(ObserverEvent {
                exchange_id: ExchangeId(id),
                sequence: 1,
                kind: ObserverEventKind::ExchangeStarted {
                    metadata: Arc::new(ExchangeMetadata::from_session(&session, target)),
                },
            });
        }
        app
    }
    #[tokio::test]
    async fn changed_live_headers_invalidate_saved_matches_but_appends_do_not() {
        use transmog_core::{
            HeaderBlock, HeaderField, HttpLegVersion, RequestHead,
            observe::{ObserverEvent, ObserverEventKind},
            stream::StreamMessage,
        };
        let app = url_fixture("http", "live.test", "live.test:80", 80);
        let service = app.session_service();
        let catalog = service.catalog();
        let id = ExchangeId(1);
        let mut head = RequestHead {
            method: "GET".into(),
            target: catalog
                .get_metadata(id)
                .unwrap()
                .metadata
                .original_target
                .as_target()
                .clone(),
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("X-Old", "needle").unwrap(),
            ]),
            source_version: HttpLegVersion::Http1,
        };
        catalog.apply(ObserverEvent {
            exchange_id: id,
            sequence: 2,
            kind: ObserverEventKind::RequestHeadFinalized(head.clone()),
        });
        let mut input = request("needle");
        input.response_bodies = false;
        input.request_headers = true;
        let result = app.search_traffic(input, Arc::new(|_| {})).await.unwrap();
        assert_eq!(result.ids.len(), 1);
        let page = || app.traffic_search_entry(&result.id, &result.ids[0]);
        catalog.apply(ObserverEvent {
            exchange_id: id,
            sequence: 3,
            kind: ObserverEventKind::StreamMessage(StreamMessage::new(
                "client",
                "text",
                bytes::Bytes::from_static(b"later"),
            )),
        });
        assert_eq!(page().await.unwrap().matches[0].matched, "needle");
        head.headers = HeaderBlock::new();
        catalog.apply(ObserverEvent {
            exchange_id: id,
            sequence: 4,
            kind: ObserverEventKind::RequestHeadObserved {
                boundary: ExchangeBoundary::UpstreamRequest,
                head,
            },
        });
        assert!(page().await.is_err());
    }

    #[tokio::test]
    async fn stream_search_respects_direction_and_reports_retained_message_locations() {
        use transmog_core::{
            observe::{ObserverEvent, ObserverEventKind},
            stream::StreamMessage,
        };
        let app = url_fixture("http", "stream.test", "stream.test:80", 80);
        let needle = "retained needle".to_owned() + &"x".repeat(5000);
        for (sequence, sender, kind) in [
            (2, "client", "text"),
            (3, "server", "text"),
            (4, "server", "binary"),
        ] {
            app.session_service().catalog().apply(ObserverEvent {
                exchange_id: ExchangeId(1),
                sequence,
                kind: ObserverEventKind::StreamMessage(StreamMessage::new(
                    sender,
                    kind,
                    bytes::Bytes::from(format!("{sender} {needle}")),
                )),
            });
        }
        let input = request(&needle);
        let mut limited = input.clone();
        limited.body_limit_bytes = NonZeroU64::new(1024);
        let skipped = app.search_traffic(limited, Arc::new(|_| {})).await.unwrap();
        assert_eq!(skipped.ids, [] as [String; 0]);
        assert_eq!(skipped.oversized_bodies, 0);
        assert_eq!(skipped.oversized_messages, 1);
        let result = app
            .search_traffic(input.clone(), Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(result.ids.len(), 1);
        let entry = app
            .traffic_search_entry(&result.id, &result.ids[0])
            .await
            .unwrap();
        assert_eq!(entry.matches.len(), 1);
        assert_eq!(entry.matches[0].boundary, "stream");
        assert_eq!(entry.matches[0].field, "server message 3");
        let page = app
            .stream_page(&crate::StreamQuery {
                session_id: result.ids[0].clone(),
                offset: 0,
                limit: 100,
                tail: false,
                anchor: None,
                sender: Some("client".to_string()),
                controls: false,
                search: needle,
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.rows[0].sequence, 2);
        let mut upload = input;
        upload.response_bodies = false;
        upload.request_bodies = true;
        let result = app.search_traffic(upload, Arc::new(|_| {})).await.unwrap();
        let entry = app
            .traffic_search_entry(&result.id, &result.ids[0])
            .await
            .unwrap();
        assert_eq!(entry.matches.len(), 1);
        assert_eq!(entry.matches[0].field, "client message 2");
    }

    #[tokio::test]
    async fn url_search_matches_across_default_port_and_path() {
        for (scheme, host, authority, port) in [
            (
                "https",
                "www.washingtonpost.com",
                "www.washingtonpost.com:443",
                443,
            ),
            ("http", "example.test", "example.test:80", 80),
            ("https", "::1", "[::1]:443", 443),
        ] {
            let app = url_fixture(scheme, host, authority, port);
            let domain = authority.rsplit_once(':').unwrap().0;
            let url = format!("{scheme}://{domain}/assembler");
            let expected = vec![format!("{:032x}", 2), format!("{:032x}", 3)];
            for pattern in [
                url.to_uppercase(),
                format!("{domain}/assembler"),
                format!("{url}?section=news"),
                format!("{scheme}://{authority}/assembler"),
            ] {
                let query = SessionQueryInput {
                    search: Some(pattern.clone()),
                    limit: Some(1),
                    ..Default::default()
                };
                let page = app.query_sessions(query.clone()).unwrap();
                assert_eq!(page.total_matched, 2, "live filter: {pattern}");
                assert_eq!(page.sessions[0].id, expected[0]);
                assert_eq!(app.matching_traffic_ids(&query).unwrap(), expected);
                for mode in [TrafficSearchMode::Text, TrafficSearchMode::Regex] {
                    let mut input = request(&pattern);
                    input.mode = mode;
                    if matches!(mode, TrafficSearchMode::Regex) {
                        input.pattern = regex::escape(&pattern);
                    }
                    input.metadata = true;
                    input.response_bodies = false;
                    let result = app.search_traffic(input, Arc::new(|_| {})).await.unwrap();
                    assert_eq!(result.ids, expected, "content search: {pattern}");
                    let counts = app
                        .traffic_facets(&crate::TrafficFacetInput {
                            include_values: vec![],
                            query: SessionQueryInput {
                                search_result_id: Some(result.id.clone()),
                                ..Default::default()
                            },
                            dimension: crate::TrafficDimension::Column(
                                crate::TrafficColumn::Method,
                            ),
                            search: None,
                            offset: 0,
                            limit: Some(100),
                        })
                        .unwrap();
                    assert_eq!(counts.matching_entries, 2);
                    assert_eq!(
                        counts
                            .options
                            .iter()
                            .filter(|option| option.value != crate::TrafficFilterValue::Other)
                            .map(|option| option.count)
                            .sum::<usize>(),
                        2
                    );
                    let entry = app
                        .traffic_search_entry(&result.id, &expected[0])
                        .await
                        .unwrap();
                    assert!(
                        entry
                            .matches
                            .iter()
                            .any(|location| location.matched.eq_ignore_ascii_case(&pattern))
                    );
                }
            }
            for pattern in [host, "/assembler", "/assembler?section=news"] {
                let query = SessionQueryInput {
                    search: Some(pattern.into()),
                    ..Default::default()
                };
                assert_eq!(
                    app.query_sessions(query).unwrap().total_matched,
                    if pattern == host { 4 } else { 3 }
                );
            }
        }
    }
    #[tokio::test]
    async fn decoded_unicode_results_page_over_all_matches_and_skip_binary_quietly() {
        let root = tempfile::tempdir().unwrap();
        let app = fixture(root.path()).await;
        let mut input = request("cafe");
        input.ignore_diacritics = true;
        let result = app.search_traffic(input, Arc::new(|_| {})).await.unwrap();
        assert_eq!(result.ids.len(), 2);
        assert_eq!(result.binary_bodies, 1);
        assert_eq!(result.unavailable_bodies, 0);
        let page = app
            .query_sessions(SessionQueryInput {
                search_result_id: Some(result.id.clone()),
                offset: Some(0),
                limit: Some(1),
                ..SessionQueryInput::default()
            })
            .unwrap();
        assert_eq!(page.total_matched, 2);
        assert_eq!(page.sessions.len(), 1);
        let second = app
            .query_sessions(SessionQueryInput {
                search_result_id: Some(result.id.clone()),
                offset: Some(1),
                limit: Some(1),
                ..SessionQueryInput::default()
            })
            .unwrap();
        assert_ne!(second.sessions[0].id, page.sessions[0].id);
        let scoped = app
            .matching_traffic_ids(&SessionQueryInput {
                search_result_id: Some(result.id.clone()),
                filters: vec![crate::SessionColumnFilter {
                    column: crate::TrafficColumn::Path,
                    operator: crate::FilterOperator::Equals,
                    value: "/1".into(),
                }],
                ..SessionQueryInput::default()
            })
            .unwrap();
        assert_eq!(scoped.len(), 1);
        let mut headers = request("END-NEEDLE");
        headers.response_bodies = false;
        headers.request_headers = true;
        headers.response_headers = true;
        assert_eq!(
            app.search_traffic(headers, Arc::new(|_| {}))
                .await
                .unwrap()
                .ids
                .len(),
            3
        );
    }
    #[tokio::test]
    async fn request_response_scopes_and_saved_query_locations_keep_original_text() {
        let root = tempfile::tempdir().unwrap();
        let app = fixture(root.path()).await;
        let mut input = request("END-NEEDLE");
        input.request_headers = true;
        input.response_headers = true;
        input.response_bodies = false;
        input.request_headers = false;
        assert_eq!(
            app.search_traffic(input.clone(), Arc::new(|_| {}))
                .await
                .unwrap()
                .ids,
            [] as [std::string::String; 0]
        );
        input.request_headers = true;
        input.response_headers = false;
        let result = app.search_traffic(input, Arc::new(|_| {})).await.unwrap();
        assert_eq!(result.ids.len(), 3);
        let entry = app
            .traffic_search_entry(&result.id, &result.ids[0])
            .await
            .unwrap();
        assert_eq!(entry.matches[0].boundary, "client-request");
        assert_eq!(entry.matches[0].matched, "END-NEEDLE");
        assert_eq!(entry.matches[0].start_utf16, 7008);
        let mut input = request("cafe");
        input.ignore_diacritics = true;
        let result = app.search_traffic(input, Arc::new(|_| {})).await.unwrap();
        let entry = app
            .traffic_search_entry(&result.id, &result.ids[0])
            .await
            .unwrap();
        assert_eq!(entry.matches[0].matched, "Café");
        assert_eq!(entry.matches[0].boundary, "client-response");
        let mut upload = request("upload");
        upload.response_bodies = false;
        upload.request_bodies = true;
        let upload_result = app.search_traffic(upload, Arc::new(|_| {})).await.unwrap();
        assert_eq!(upload_result.ids.len(), 3);
        let entry = app
            .traffic_search_entry(&upload_result.id, &upload_result.ids[0])
            .await
            .unwrap();
        assert_eq!(entry.matches[0].boundary, "client-request");
        assert_eq!(entry.matches[0].matched, "Upload");
        let rows = app
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions;
        let binary = rows
            .iter()
            .find(|row| !result.ids.contains(&row.id))
            .unwrap();
        assert!(
            app.traffic_search_entry(&result.id, &binary.id)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn navigation_rejects_changed_archives_and_eviction_releases_affected_body_indexes() {
        let root = tempfile::tempdir().unwrap();
        let app = fixture(root.path()).await;
        let result = app
            .search_traffic(request("Unicode"), Arc::new(|_| {}))
            .await
            .unwrap();
        let id = &result.ids[0];
        let page = || app.traffic_search_entry(&result.id, id);
        assert!(page().await.is_ok());
        std::fs::OpenOptions::new()
            .append(true)
            .open(root.path().join("trace.saz"))
            .unwrap()
            .write_all(b"x")
            .unwrap();
        assert!(page().await.is_err());
        let err = app
            .search_traffic(request("Unicode"), Arc::new(|_| {}))
            .await
            .unwrap_err();
        assert!(err.message.contains("Reopen"), "{}", err.message);

        let evictions = BodyEvictions::default();
        evictions.watch(&app.searches);
        let index = Arc::downgrade(app.searches.lock().results[0].index.as_ref().unwrap());
        let id = ExchangeId(inspector::parse_session_id(id).unwrap());
        evictions.evicted(id, "client-request");
        assert!(index.upgrade().is_some());
        evictions.evicted(id, "client-response");
        assert!(index.upgrade().is_none());
    }

    #[tokio::test]
    async fn reducing_live_retention_drops_indexes_with_evicted_evidence() {
        use transmog_core::{
            intercept::{ExchangeFailure, ExchangeFailureKind, ExchangeStage},
            observe::{ObserverEvent, ObserverEventKind},
        };
        let app = url_fixture("http", "live.test", "live.test:80", 80);
        let catalog = app.service.catalog();
        let id = ExchangeId(1);
        let metadata = catalog.get_metadata(id).unwrap().metadata;
        catalog.apply(ObserverEvent {
            exchange_id: id,
            sequence: 2,
            kind: ObserverEventKind::Failed(ExchangeFailure {
                metadata,
                stage: ExchangeStage::Upstream,
                kind: ExchangeFailureKind::Upstream,
                request_committed: false,
                response_committed: false,
                message: "unavailable".into(),
            }),
        });
        let mut input = request("/other");
        input.response_bodies = false;
        input.metadata = true;
        app.search_traffic(input, Arc::new(|_| {})).await.unwrap();
        let index = Arc::downgrade(app.searches.lock().results[0].index.as_ref().unwrap());
        catalog.set_live_entry_limit(std::num::NonZeroUsize::new(3));
        assert!(catalog.get_metadata(id).is_none());
        assert!(index.upgrade().is_none());
    }

    #[tokio::test]
    async fn permanent_release_expires_only_affected_indexes_and_blocks_late_publication() {
        let app = url_fixture("http", "live.test", "live.test:80", 80);
        let mut input = request("/other");
        input.response_bodies = false;
        input.metadata = true;
        let first = app
            .search_traffic(input.clone(), Arc::new(|_| {}))
            .await
            .unwrap();
        let index = Arc::downgrade(app.searches.lock().results[0].index.as_ref().unwrap());
        let clear = app.clear_traffic().await.unwrap();
        assert!(clear.undoable && index.upgrade().is_some());
        app.clear_traffic_replacing_undo(&clear.ids).await.unwrap();
        assert!(index.upgrade().is_none());
        assert!(app.searches.resolve(Some(&first.id)).is_ok());

        let app = url_fixture("http", "live.test", "live.test:80", 80);
        let registry = app.searches.clone();
        let err = app
            .search_traffic(
                input.clone(),
                Arc::new(move |progress| {
                    if progress.completed != progress.total {
                        return;
                    }
                    let unrelated = (10..10_010).map(ExchangeId).collect::<Vec<_>>();
                    registry.forget(&unrelated);
                    {
                        let state = registry.lock();
                        let operation = &state.operations["test-search"];
                        assert_eq!(operation.retained.len(), 4);
                        assert!(operation.evicted.is_empty());
                    }
                    registry.forget(&[ExchangeId(1)]);
                }),
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("evidence changed"), "{}", err.message);
        assert!(app.searches.lock().results.is_empty());
        app.search_traffic(input, Arc::new(|_| {})).await.unwrap();
        app.searches.forget(&[ExchangeId(2)]);
        assert!(app.searches.lock().results[0].index.is_some());
        app.discard_traffic().unwrap();
        assert!(app.searches.lock().results.is_empty());
    }

    #[tokio::test]
    async fn cancellation_has_no_partial_result_and_unselected_removal_ignores_paging() {
        let root = tempfile::tempdir().unwrap();
        let app = fixture(root.path()).await;
        let registry = app.searches.clone();
        assert!(
            app.search_traffic(
                request("body"),
                Arc::new(move |_| registry.cancel("test-search"))
            )
            .await
            .is_err()
        );
        assert!(app.searches.lock().results.is_empty());
        let rows = app
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions;
        let removed = app
            .remove_unselected_traffic_entries(&[rows[0].id.clone()])
            .await
            .unwrap();
        assert_eq!(removed.len(), 2);
        assert_eq!(
            app.query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions
                .len(),
            1
        );
        assert_eq!(
            app.remove_traffic_entries(&removed, true)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            app.query_sessions(SessionQueryInput::default())
                .unwrap()
                .sessions
                .len(),
            3
        );
    }
}
