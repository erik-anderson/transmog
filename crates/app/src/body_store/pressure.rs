//! Retire whole exchanges off the forwarding path. A memory sample is never
//! used to decide whether to accept a chunk or a new request.
use std::time::{Duration, Instant};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::sync::mpsc;
use transmog_session::SessionCatalog;

use super::{BodyStoreInner, ExchangeId, HashSet};

const INTERVAL: Duration = Duration::from_millis(500);

pub(super) struct LiveHistory {
    catalog: SessionCatalog,
    evicted: mpsc::UnboundedReceiver<ExchangeId>,
    pending: HashSet<ExchangeId>,
    next: Instant,
    batch: usize,
}

impl LiveHistory {
    pub(super) fn new(catalog: &SessionCatalog, inner: &BodyStoreInner) -> Self {
        inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finished
            .get_or_insert_default();
        Self {
            catalog: catalog.clone(),
            evicted: catalog.track_live_evictions(),
            pending: HashSet::new(),
            next: Instant::now() + INTERVAL,
            batch: 1,
        }
    }

    pub(super) fn until_sample(&self) -> Duration {
        self.next.saturating_duration_since(Instant::now())
    }

    pub(super) fn sample(&mut self, inner: &BodyStoreInner) {
        self.sample_with(inner, resident_bytes);
    }

    pub(super) fn sample_with(
        &mut self,
        inner: &BodyStoreInner,
        measure: impl FnOnce() -> Option<u64>,
    ) {
        self.release_evicted(inner);
        let threshold = inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .buffer
            .eviction_threshold;
        if let Some(threshold) = threshold
            && self.catalog.has_live_history()
            && measure().is_some_and(|used| used > threshold)
            && self.catalog.evict_live_history(self.batch, |id| {
                // Do not wait on storage while the catalog is locked. Retry
                // on the next sample if a reader or settings change won.
                let state = inner.state.try_lock().ok()?;
                (state.buffer.eviction_threshold == Some(threshold)).then(|| !state.leased(id))
            }) > 0
        {
            self.release_evicted(inner);
            // Re-measure after one removal first. Ramp up for long runs of
            // small exchanges, yielding to incoming traffic between batches.
            self.batch = (self.batch * 2).min(512);
            self.next = Instant::now() + Duration::from_millis(50);
        } else {
            self.batch = 1;
            self.next = Instant::now() + INTERVAL;
        }
    }

    pub(super) fn release_evicted(&mut self, inner: &BodyStoreInner) {
        while let Ok(id) = self.evicted.try_recv() {
            self.pending.insert(id);
        }
        if self.pending.is_empty() {
            return;
        }
        let mut state = inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A range read or save may have started since catalog selection. Check
        // again under the same lock that removes the records and their files.
        let mut ready = std::mem::take(&mut self.pending);
        ready.retain(|id| {
            if state.leased(*id) {
                self.pending.insert(*id);
                false
            } else {
                true
            }
        });
        if !ready.is_empty() {
            state.forget(&ready, false, true);
        }
    }
}

pub(crate) fn resident_bytes() -> Option<u64> {
    let mut system = System::new();
    let pid = Pid::from_u32(std::process::id());
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        false,
        ProcessRefreshKind::nothing().with_memory(),
    );
    system.process(pid).map(sysinfo::Process::memory)
}

#[cfg(test)]
#[test]
fn resident_sample_reports_native_process_memory() {
    assert!(resident_bytes().is_some_and(|bytes| bytes > 0));
}
