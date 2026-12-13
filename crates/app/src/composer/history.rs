//! Replay evidence belongs to the sending window. Shared agent budgets are
//! independent of desktop memory pressure and never displace desktop drafts.
use super::{
    AppError, ComposerHistoryRequest, ComposerManager, ComposerOrigin, ComposerResult,
    ComposerSnapshot, ReplayScope, history_expired,
};
use crate::{
    BufferLimit,
    body_store::{installed_ram, pressure::resident_bytes},
    composer_response::ComposerResponse,
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use transmog_core::intercept::ExchangeId;

const AGENT_HISTORY_ENTRIES: usize = 100;
const AGENT_HISTORY_BYTES: u64 = 256 * 1024 * 1024;

type Recorded = (ComposerSnapshot, Arc<ComposerResponse>);
#[derive(Default)]
pub(super) struct History {
    next_id: u64,
    items: BTreeMap<u64, Recorded>,
    by_exchange: HashMap<ExchangeId, u64>,
    desktop: VecDeque<u64>,
    watching: bool,
}

impl History {
    fn remove(&mut self, id: u64) -> Option<Arc<ComposerResponse>> {
        let (_, response) = self.items.remove(&id)?;
        self.by_exchange.remove(&response.snapshot.exchange_id);
        Some(response)
    }

    fn trim_desktop(&mut self, batch: usize) -> Vec<Arc<ComposerResponse>> {
        let count = batch.min(self.desktop.len().saturating_sub(1));
        (0..count)
            .filter_map(|_| {
                let id = self.desktop.pop_front()?;
                self.remove(id)
            })
            .collect()
    }
}

pub(super) struct AgentEntry {
    owner: Weak<Mutex<History>>,
    id: u64,
    bytes: u64,
}
pub(super) type AgentPool = Arc<Mutex<VecDeque<AgentEntry>>>;

impl ComposerManager {
    pub(crate) fn set_buffer_limit(&self, limit: BufferLimit) {
        let threshold = if limit == BufferLimit::Automatic {
            limit.resolve(installed_ram()).eviction_threshold
        } else {
            None
        };
        self.threshold
            .store(threshold.unwrap_or(0), Ordering::Release);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &self,
        scope: ReplayScope,
        response: Arc<ComposerResponse>,
        method: String,
        target: String,
        status: u16,
        source: Option<ComposerOrigin>,
        elapsed_ms: u64,
        bytes: u64,
    ) -> u64 {
        // Serialize agent admission with eviction. Assigning a window ID first and
        // then waiting for the pool could retire a newer concurrent send first.
        // All paths that need both locks acquire the pool before a window.
        let agent = (scope == ReplayScope::Agent).then(|| {
            let bytes = response.retained_bytes();
            let pool = self
                .agent_pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (pool, bytes)
        });
        let mut history = self
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        history.next_id += 1;
        let id = history.next_id;
        let exchange = response.snapshot.exchange_id;
        history.by_exchange.insert(exchange, id);
        history.items.insert(
            id,
            (
                ComposerSnapshot {
                    id,
                    method,
                    target,
                    status: Some(status),
                    source,
                    attribution: response.attribution(),
                    entry_id: Some(format!("{:032x}", exchange.0)),
                    traffic_entry_id: None,
                    elapsed_ms: Some(elapsed_ms),
                    response_body_bytes: Some(bytes),
                    retained: true,
                },
                response,
            ),
        );
        if let Some((mut pool, bytes)) = agent {
            drop(history);
            self.retain_agent(&mut pool, id, bytes);
        } else {
            history.desktop.push_back(id);
            if history.desktop.len() > 1 && !history.watching {
                let owner = Arc::downgrade(&self.history);
                let threshold = self.threshold.clone();
                history.watching = std::thread::Builder::new()
                    .name("transmog-composer-history".into())
                    .spawn(move || watch(&owner, &threshold))
                    .is_ok();
            }
        }
        id
    }

    fn retain_agent(&self, pool: &mut VecDeque<AgentEntry>, id: u64, bytes: u64) {
        pool.retain(|entry| entry.owner.strong_count() > 0);
        pool.push_back(AgentEntry {
            owner: Arc::downgrade(&self.history),
            id,
            bytes,
        });
        while pool.len() > 1
            && (pool.len() > AGENT_HISTORY_ENTRIES
                || pool
                    .iter()
                    .fold(0u64, |sum, entry| sum.saturating_add(entry.bytes))
                    > AGENT_HISTORY_BYTES)
        {
            if let Some(entry) = pool.pop_front()
                && let Some(owner) = entry.owner.upgrade()
            {
                owner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(entry.id);
            }
        }
    }

    pub(crate) fn history(&self) -> Vec<ComposerSnapshot> {
        self.history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .items
            .values()
            .rev()
            .map(|(snapshot, response)| {
                let mut row = snapshot.clone();
                row.traffic_entry_id = response.traffic_entry_id();
                row
            })
            .collect()
    }

    fn recorded(&self, id: u64) -> Result<Recorded, AppError> {
        self.history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .items
            .get(&id)
            .cloned()
            .ok_or_else(history_expired)
    }

    pub(crate) fn history_result(&self, id: u64) -> Result<ComposerResult, AppError> {
        let (item, retained) = self.recorded(id)?;
        Ok(ComposerResult {
            detail: retained.detail()?,
            traffic_entry_id: retained.traffic_entry_id(),
            traffic_error: None,
            id,
            status: item.status.ok_or_else(history_expired)?,
            headers: retained.direct_headers(),
            body: String::new(),
            body_is_hex: false,
            truncated: false,
            attribution: item.attribution,
            source: item.source,
            elapsed_ms: item.elapsed_ms.unwrap_or(0),
            response_body_bytes: item.response_body_bytes.unwrap_or(0),
            sent_request: retained.sent_request(),
        })
    }

    pub(crate) fn history_request(&self, id: u64) -> Result<ComposerHistoryRequest, AppError> {
        self.recorded(id)?.1.history_request()
    }

    pub(crate) fn response(&self, id: &str) -> Option<Arc<ComposerResponse>> {
        let exchange = ExchangeId(crate::inspector::parse_session_id(id).ok()?);
        let history = self
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        history
            .items
            .get(history.by_exchange.get(&exchange)?)
            .map(|(_, response)| response.clone())
    }

    pub(crate) fn published_responses(&self) -> Vec<Arc<ComposerResponse>> {
        self.history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .items
            .values()
            .filter(|(_, response)| response.traffic_exchange().is_some())
            .map(|(_, response)| response.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn sample_history(&self, used: u64, batch: usize) -> bool {
        sample(&self.history, &self.threshold, || Some(used), batch)
    }
}

fn sample(
    owner: &Mutex<History>,
    threshold: &AtomicU64,
    measure: impl FnOnce() -> Option<u64>,
    batch: usize,
) -> bool {
    let limit = threshold.load(Ordering::Acquire);
    if limit == 0 || measure().is_none_or(|bytes| bytes <= limit) {
        return false;
    }
    let Ok(mut history) = owner.try_lock() else {
        return false;
    };
    if threshold.load(Ordering::Acquire) != limit {
        return false;
    }
    let expired = history.trim_desktop(batch);
    // Releasing the last reference can enter the Traffic catalog and body store.
    drop(history);
    !expired.is_empty()
}

fn watch(owner: &Weak<Mutex<History>>, threshold: &AtomicU64) {
    let mut batch = 1;
    loop {
        std::thread::sleep(Duration::from_millis(if batch == 1 { 500 } else { 50 }));
        let Some(window) = owner.upgrade() else {
            return;
        };
        if sample(&window, threshold, resident_bytes, batch) {
            batch = (batch * 2).min(512);
            let mut history = window
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if history.desktop.len() <= 1 {
                history.watching = false;
                return;
            }
        } else {
            batch = 1;
        }
    }
}
