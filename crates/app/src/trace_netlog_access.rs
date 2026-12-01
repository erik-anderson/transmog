use super::{TraceRegistry, unavailable};
use crate::{
    AppError, Application,
    netlog_evidence::{NetlogEventPage, NetlogEventQuery, NetlogEvidence, NetlogRawEvent},
    response_assets::parse_exchange_id,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

impl TraceRegistry {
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

    fn original_netlog(&self, trace_id: &str) -> Result<Arc<NetlogEvidence>, AppError> {
        self.lock()
            .artifacts
            .get(trace_id)
            .and_then(|origin| origin.netlog_evidence.clone())
            .ok_or_else(|| unavailable("Open the original browser log to view its recorded events"))
    }
}

impl Application {
    /// Searches a page of recorded events in one original browser log.
    ///
    /// # Errors
    /// The original log must be loaded in this workspace.
    pub fn netlog_events(
        &self,
        trace_id: &str,
        query: &NetlogEventQuery,
    ) -> Result<NetlogEventPage, AppError> {
        let evidence = self.traces.original_netlog(trace_id)?;
        let visible = if evidence.request_refs.is_empty() {
            HashSet::new()
        } else {
            self.service
                .catalog()
                .ordered_visible_ids()
                .into_iter()
                .collect()
        };
        Ok(evidence.events(query, |id| {
            parse_exchange_id(id).is_ok_and(|id| visible.contains(&id))
        }))
    }

    /// Reads one retained original event when the user asks to see its JSON.
    ///
    /// # Errors
    /// The original log and the requested raw event must still be available.
    pub fn netlog_raw_event(
        &self,
        trace_id: &str,
        index: usize,
    ) -> Result<NetlogRawEvent, AppError> {
        self.traces
            .original_netlog(trace_id)?
            .raw_event(index)
            .ok_or_else(|| unavailable("Original data is unavailable for this event"))
    }

    /// Resolves a portable request link to a visible request within one original or saved source.
    #[must_use]
    pub fn netlog_request_link(&self, trace_id: &str, original_id: &str) -> Option<String> {
        let id = {
            let state = self.traces.lock();
            let mut matches = state.entries.iter().filter(|(_, entry)| {
                entry.trace_id == trace_id && entry.original_id == original_id
            });
            let (id, _) = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            id.clone()
        };
        let exchange_id = parse_exchange_id(&id).ok()?;
        self.service.catalog().with_heads(exchange_id, |_| id)
    }
}
