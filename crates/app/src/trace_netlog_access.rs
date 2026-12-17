use super::{TraceRegistry, unavailable};
use crate::{
    AppError, Application, ErrorCategory,
    netlog_evidence::{
        NetlogEventPage, NetlogEventQuery, NetlogEvidence, NetlogRawEvent, NetlogRequestContext,
    },
    response_assets::parse_exchange_id,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::Semaphore;

// Wait asynchronously before spawning a blocking worker. The index uses one
// reader at a time, so queued IPC calls should consume no blocking threads.
static NETLOG_READ_WORKER: Semaphore = Semaphore::const_new(1);

struct Access {
    evidence: Arc<NetlogEvidence>,
    revision: u64,
}

impl TraceRegistry {
    pub(crate) fn netlog_source_evidence(&self, trace_id: &str) -> Option<Arc<NetlogEvidence>> {
        self.lock().artifacts.get(trace_id)?.netlog_evidence.clone()
    }

    pub(crate) fn included_netlog_requests(
        &self,
        sessions: &[transmog_session::SessionSnapshot],
        sources: &HashSet<&str>,
    ) -> HashMap<String, HashSet<String>> {
        let mut included = HashMap::<String, HashSet<String>>::new();
        if !sources.is_empty() {
            let state = self.lock();
            for session in sessions {
                if let Some(entry) = state
                    .entries
                    .get(&format!("{:032x}", session.exchange_id.0))
                    && sources.contains(entry.trace_id.as_str())
                {
                    included
                        .entry(entry.trace_id.clone())
                        .or_default()
                        .insert(entry.original_id.clone());
                }
            }
        }
        included
    }

    pub(crate) fn suspend_netlog_access(&self) -> Vec<String> {
        let mut suspended = Vec::new();
        for (id, origin) in &self.lock().artifacts {
            if let Some(evidence) = &origin.netlog_evidence {
                evidence.suspend(true);
                suspended.push(id.clone());
            }
        }
        suspended.sort_unstable();
        suspended
    }

    pub(crate) fn restore_netlog_access(
        &self,
        ids: &[transmog_core::intercept::ExchangeId],
    ) -> Vec<String> {
        let state = self.lock();
        let mut restored = Vec::new();
        for id in ids {
            if let Some(entry) = state.entries.get(&format!("{:032x}", id.0))
                && let Some(evidence) = state
                    .artifacts
                    .get(&entry.trace_id)
                    .and_then(|origin| origin.netlog_evidence.as_ref())
                && evidence.active_revision().is_none()
            {
                evidence.suspend(false);
                restored.push(entry.trace_id.clone());
            }
        }
        restored.sort_unstable();
        restored
    }

    pub(crate) fn suspend_redone_netlog_access(
        &self,
        removed: &[transmog_core::intercept::ExchangeId],
        visible: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        let state = self.lock();
        let affected: HashSet<_> = removed
            .iter()
            .filter_map(|id| state.entries.get(&format!("{:032x}", id.0)))
            .map(|entry| entry.trace_id.as_str())
            .collect();
        let still_visible: HashSet<_> = state
            .entries
            .iter()
            .filter(|(id, entry)| affected.contains(entry.trace_id.as_str()) && visible(id))
            .map(|(_, entry)| entry.trace_id.as_str())
            .collect();
        let mut suspended = Vec::new();
        for id in affected.difference(&still_visible) {
            if let Some(evidence) = state
                .artifacts
                .get(*id)
                .and_then(|origin| origin.netlog_evidence.as_ref())
            {
                evidence.suspend(true);
                suspended.push((*id).to_owned());
            }
        }
        suspended.sort_unstable();
        suspended
    }

    pub(crate) fn netlog_retained_bytes(&self) -> u64 {
        self.lock()
            .artifacts
            .values()
            .filter_map(|origin| origin.netlog_evidence.as_ref())
            .map(|evidence| evidence.retained_bytes())
            .fold(0, u64::saturating_add)
    }

    fn original_netlog(&self, trace_id: &str) -> Result<Access, AppError> {
        let state = self.lock();
        if state.viewer_closed {
            return Err(unavailable("The capture viewer is closed"));
        }
        state
            .artifacts
            .get(trace_id)
            .and_then(|origin| origin.netlog_evidence.as_ref())
            .and_then(|evidence| {
                Some(Access {
                    revision: evidence.active_revision()?,
                    evidence: evidence.clone(),
                })
            })
            .ok_or_else(|| unavailable("Open the original browser log to view its recorded events"))
    }
}

impl Application {
    /// Fetch one saved observation that was too large to send with the list
    /// of capture summaries. Only the selected request crosses the IPC boundary.
    #[must_use]
    pub fn saved_netlog_observation(
        &self,
        trace_id: &str,
        original_id: &str,
    ) -> Option<serde_json::Value> {
        self.traces
            .lock()
            .metadata
            .get(trace_id)?
            .context
            .get("netlog")?
            .get("requests")?
            .get(original_id)
            .cloned()
    }

    /// Searches a page of recorded events in one original browser log.
    ///
    /// # Errors
    /// The original log must be loaded in this workspace.
    pub fn netlog_events(
        &self,
        trace_id: &str,
        query: &NetlogEventQuery,
    ) -> Result<NetlogEventPage, AppError> {
        let access = self.traces.original_netlog(trace_id)?;
        let canceled = access.evidence.begin_read(query.search_id.as_deref());
        self.read_netlog_events(trace_id, &access, query, &canceled)
    }

    /// Searches original events on a worker, with cancellation scoped to the search token.
    ///
    /// # Errors
    /// The capture must still be loaded when the result is ready.
    pub async fn search_netlog_events(
        &self,
        trace_id: String,
        query: NetlogEventQuery,
    ) -> Result<NetlogEventPage, AppError> {
        let access = self.traces.original_netlog(&trace_id)?;
        let canceled = access.evidence.begin_read(query.search_id.as_deref());
        self.run_netlog_read(
            trace_id,
            access,
            canceled,
            move |app, trace_id, access, canceled| {
                app.read_netlog_events(trace_id, access, &query, canceled)
            },
        )
        .await
    }

    async fn run_netlog_read<T: Send + 'static>(
        &self,
        trace_id: String,
        access: Access,
        canceled: Arc<AtomicBool>,
        work: impl FnOnce(&Self, &str, &Access, &Arc<AtomicBool>) -> Result<T, AppError>
        + Send
        + 'static,
    ) -> Result<T, AppError> {
        // The capture could have been cleared between lookup and read registration.
        self.check_netlog_lease(&trace_id, &access)?;
        let permit = tokio::select! {
            permit = NETLOG_READ_WORKER.acquire() => permit.expect("NetLog reader is never closed"),
            () = access.evidence.read_canceled(&canceled) =>
                return Err(unavailable("The browser evidence read was canceled")),
        };
        super::json::netlog_store::check(&canceled)?;
        self.check_netlog_lease(&trace_id, &access)?;
        let app = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work(&app, &trace_id, &access, &canceled)
        })
        .await
        .map_err(|_| unavailable("The browser event read worker failed"))?
    }

    fn read_netlog_events(
        &self,
        trace_id: &str,
        access: &Access,
        query: &NetlogEventQuery,
        canceled: &Arc<AtomicBool>,
    ) -> Result<NetlogEventPage, AppError> {
        let result = access.evidence.search(query, canceled, |id| {
            parse_exchange_id(id)
                .is_ok_and(|id| self.service.catalog().with_heads(id, |_| ()).is_some())
        })?;
        self.check_netlog_lease(trace_id, access)?;
        Ok(result)
    }

    fn check_netlog_lease(&self, trace_id: &str, access: &Access) -> Result<(), AppError> {
        let current = self.traces.original_netlog(trace_id)?;
        if current.revision == access.revision && Arc::ptr_eq(&current.evidence, &access.evidence) {
            Ok(())
        } else {
            Err(unavailable("The browser log is no longer loaded"))
        }
    }

    /// Reads one original event on demand.
    ///
    /// # Errors
    /// The original log and requested event must still be loaded.
    pub fn netlog_raw_event(
        &self,
        trace_id: &str,
        index: usize,
    ) -> Result<NetlogRawEvent, AppError> {
        let access = self.traces.original_netlog(trace_id)?;
        let canceled = access.evidence.begin_read(None);
        self.read_netlog_preview(trace_id, &access, index, None, &canceled)
    }

    /// Reads one original event on the shared `NetLog` read worker.
    ///
    /// # Errors
    /// The original capture and event must still be available.
    pub async fn preview_netlog_event(
        &self,
        trace_id: String,
        index: usize,
        search_id: Option<String>,
    ) -> Result<NetlogRawEvent, AppError> {
        self.netlog_event_page(trace_id, index, None, search_id)
            .await
    }

    /// Returns the initial preview or a UTF-8 page at an original event byte offset.
    ///
    /// # Errors
    /// The requested capture, event and byte boundary must still be available.
    pub async fn netlog_event_page(
        &self,
        trace_id: String,
        index: usize,
        offset: Option<usize>,
        search_id: Option<String>,
    ) -> Result<NetlogRawEvent, AppError> {
        let access = self.traces.original_netlog(&trace_id)?;
        let canceled = access.evidence.begin_read(search_id.as_deref());
        self.run_netlog_read(
            trace_id,
            access,
            canceled,
            move |app, trace_id, access, canceled| {
                app.read_netlog_preview(trace_id, access, index, offset, canceled)
            },
        )
        .await
    }

    fn read_netlog_preview(
        &self,
        trace_id: &str,
        access: &Access,
        index: usize,
        offset: Option<usize>,
        canceled: &Arc<AtomicBool>,
    ) -> Result<NetlogRawEvent, AppError> {
        let preview = access.evidence.preview(index, offset, canceled)?;
        self.check_netlog_lease(trace_id, access)?;
        Ok(preview)
    }

    /// Cancels the evidence read owned by a closed or superseded view.
    pub fn cancel_netlog_search(&self, trace_id: &str, search_id: &str) {
        // Clear can temporarily suspend the capture before this IPC arrives.
        if let Some(evidence) = self.traces.netlog_source_evidence(trace_id) {
            evidence.cancel_search(Some(search_id));
        }
    }

    /// Ends trace imports, archive choices and browser evidence reads for an owned viewer.
    pub fn close_trace_viewer(&self) {
        self.traces.close_viewer();
    }

    /// Assembles recorded request findings on the shared `NetLog` read worker.
    ///
    /// # Errors
    /// The request and capture must still be available.
    pub async fn load_netlog_request_context(
        &self,
        trace_id: String,
        original_id: String,
        id: String,
        search_id: Option<String>,
    ) -> Result<NetlogRequestContext, AppError> {
        let access = self.traces.original_netlog(&trace_id)?;
        let canceled = access.evidence.begin_read(search_id.as_deref());
        self.run_netlog_read(
            trace_id,
            access,
            canceled,
            move |app, trace_id, access, canceled| {
                app.read_netlog_context(trace_id, access, &original_id, &id, canceled)
            },
        )
        .await
    }

    fn read_netlog_context(
        &self,
        trace_id: &str,
        access: &Access,
        original_id: &str,
        id: &str,
        canceled: &AtomicBool,
    ) -> Result<NetlogRequestContext, AppError> {
        let exchange = parse_exchange_id(id)?;
        let catalog = self.service.catalog();
        let request_removed = || {
            AppError::new(
                ErrorCategory::Conflict,
                "The request is no longer retained in Traffic",
                false,
            )
        };
        if catalog.with_heads(exchange, |_| ()).is_none() {
            return Err(request_removed());
        }
        let result = access.evidence.request_context(original_id, id, canceled)?;
        self.check_netlog_lease(trace_id, access)?;
        if catalog.with_heads(exchange, |_| ()).is_none() {
            return Err(request_removed());
        }
        Ok(result)
    }

    /// Capture IDs affected by an individual Traffic removal or its undo.
    /// The trace registry keeps the source association while a request is undoable.
    #[must_use]
    pub fn affected_capture_ids(&self, ids: &[String]) -> HashSet<String> {
        let state = self.traces.lock();
        let mut sources = HashSet::new();
        for id in ids {
            if let Some(entry) = state.entries.get(id)
                && !sources.contains(&entry.trace_id)
            {
                sources.insert(entry.trace_id.clone());
            }
        }
        sources
    }

    /// Resolves a portable request link to a visible request within one original or saved source.
    #[must_use]
    pub fn netlog_request_link(&self, trace_id: &str, original_id: &str) -> Option<String> {
        self.netlog_request_links(trace_id, &HashSet::from([original_id]))
            .remove(original_id)
    }

    /// Check the displayed summary links in one pass, without exposing Traffic exchange IDs.
    #[must_use]
    pub fn available_netlog_requests(
        &self,
        trace_id: &str,
        original_ids: &[String],
    ) -> Vec<String> {
        let requested = original_ids.iter().map(String::as_str).collect();
        self.netlog_request_links(trace_id, &requested)
            .into_keys()
            .collect()
    }

    fn netlog_request_links(
        &self,
        trace_id: &str,
        requested: &HashSet<&str>,
    ) -> HashMap<String, String> {
        let mut links = HashMap::new();
        if requested.is_empty() {
            return links;
        }
        {
            let state = self.traces.lock();
            let mut matches = HashMap::new();
            for (id, entry) in &state.entries {
                let original = entry.original_id.as_str();
                if entry.trace_id == trace_id && requested.contains(original) {
                    // An ambiguous portable ID cannot safely be followed, even if
                    // one of the matching exchanges is currently hidden by Undo.
                    matches
                        .entry(original)
                        .and_modify(|target| *target = None)
                        .or_insert(Some(id));
                }
            }
            for (original, id) in matches {
                if let Some(id) = id {
                    links.insert(original.to_owned(), id.clone());
                }
            }
        }
        let catalog = self.service.catalog();
        links.retain(|_, id| {
            parse_exchange_id(id).is_ok_and(|id| catalog.with_heads(id, |_| ()).is_some())
        });
        links
    }
}
