use crate::{AppError, Application};
use serde::Serialize;
use std::time::{Duration, SystemTime};
use transmog_core::intercept::ExchangeId;

pub(crate) const UNDO_DURATION: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(crate) struct UndoExpirations {
    tasks: Vec<(u64, tokio::task::JoinHandle<()>)>,
    pub(crate) completed: tokio::sync::watch::Sender<()>,
}

impl Drop for UndoExpirations {
    fn drop(&mut self) {
        for (_, task) in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
impl UndoExpirations {
    pub(crate) fn len(&self) -> usize {
        self.tasks.len()
    }
}

/// Result of clearing every retained traffic entry, independent of filters.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficClearResult {
    /// Open or connecting live `WebSockets` kept visible rather than removed.
    pub preserved_web_sockets: usize,
    /// Removed entry identifiers.
    pub ids: Vec<String>,
    /// Browser logs with no request entries whose diagnostics were cleared.
    pub cleared_browser_logs: usize,
    /// Captures whose original-event access was suspended.
    pub suspended_netlogs: Vec<String>,
    /// Requestless captures whose browser diagnostics were cleared.
    pub cleared_netlogs: Vec<String>,
    /// Browser capture sources whose metadata was removed from the inventory.
    pub removed_netlogs: Vec<String>,
    /// Retained body, header and source-index bytes associated with the removed entries.
    pub bytes: u64,
    /// Whether the removed data can be restored.
    pub undoable: bool,
    /// Undo lifetime in seconds, when data is at least 100 MB.
    pub undo_seconds: Option<u64>,
    /// Time at which timed Undo expires, in Unix milliseconds.
    pub undo_expires_at: Option<u64>,
}

/// Changes to Traffic and original-event access when undoing or reapplying a removal.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficRemovalResult {
    /// Restored or removed entry identifiers.
    pub ids: Vec<String>,
    /// Captures whose original-event access was suspended.
    pub suspended_netlogs: Vec<String>,
    /// Captures whose original-event access was restored.
    pub restored_netlogs: Vec<String>,
    /// Time at which timed Undo expires after reapplying Clear, in Unix milliseconds.
    pub undo_expires_at: Option<u64>,
}

fn policy(bytes: u64) -> (bool, Option<u64>) {
    if bytes >= 1_000_000_000 {
        (false, None)
    } else if bytes >= 100_000_000 {
        (true, Some(UNDO_DURATION.as_secs()))
    } else {
        (true, None)
    }
}
pub(crate) fn clear(
    application: &Application,
    terminated: &[ExchangeId],
    superseded: &[ExchangeId],
) -> Result<TrafficClearResult, AppError> {
    if let Some(store) = &application.body_store {
        store.flush().map_err(|_| {
            AppError::new(
                crate::ErrorCategory::Unavailable,
                "Traffic cache could not be synchronized for Clear",
                true,
            )
        })?;
    }
    let _publication = application.traces.lock_publication();
    let netlog_sources = application.traces.netlog_metadata_ids();
    if !superseded.is_empty() {
        release(application, superseded)?;
    }
    let (ids, version) = application
        .service
        .catalog()
        .dismiss_all_with_version(terminated);
    let bytes = ids.iter().fold(
        application
            .service
            .catalog()
            .retained_header_bytes(&ids)
            .saturating_add(application.traces.retained_index_bytes())
            .saturating_add(application.traces.netlog_retained_bytes()),
        |sum, id| {
            sum.saturating_add(application.body_store.as_ref().map_or(0, |store| {
                store
                    .metadata(*id)
                    .iter()
                    .map(|body| body.retained_bytes)
                    .fold(0_u64, u64::saturating_add)
            }))
        },
    );
    let suspended_netlogs = application.traces.suspend_netlog_access();
    let cleared_netlogs = application.traces.clear_requestless_netlogs();
    let (undoable, undo_seconds) = if ids.is_empty() {
        // Empty imported archives still own source metadata. There is no row
        // to restore, so release that context immediately as part of Clear.
        application.traces.forget_entries(&[]);
        (false, None)
    } else {
        policy(bytes)
    };
    if !undoable {
        release(application, &ids)?;
    }
    let removed_netlogs = application.traces.removed_netlog_metadata(netlog_sources);
    let undo_expires_at = update_undo_expirations(
        application,
        version.zip(undo_seconds.map(Duration::from_secs)),
    );
    Ok(TrafficClearResult {
        preserved_web_sockets: application.service.catalog().live_websocket_count(),
        ids: ids.iter().map(|id| format!("{:032x}", id.0)).collect(),
        cleared_browser_logs: cleared_netlogs.len(),
        suspended_netlogs,
        cleared_netlogs,
        removed_netlogs,
        bytes,
        undoable,
        undo_seconds,
        undo_expires_at,
    })
}

pub(crate) fn update_undo_expirations(
    application: &Application,
    expiration: Option<(u64, Duration)>,
) -> Option<u64> {
    let catalog = application.service.catalog();
    let mut expirations = application
        .traffic_clear_expirations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    expirations.tasks.retain(|(previous, task)| {
        if task.is_finished() || !catalog.has_dismissal_version(*previous) {
            task.abort();
            return false;
        }
        true
    });
    let (version, duration) = expiration?;

    // The timer owns a version only. The catalog tracks the entries still
    // dismissed in that batch, and weak storage handles let the viewer close.
    let catalog = catalog.clone();
    let forget_bodies = application
        .body_store
        .as_ref()
        .map(crate::BodyStore::deferred_forget_entries);
    let release = application.traces.deferred_release_entries(move || {
        let removed = catalog.forget_dismissal_version(version);
        if let Some(forget_bodies) = forget_bodies {
            forget_bodies(&removed);
        }
        removed
    });
    let completed = expirations.completed.clone();
    let deadline = tokio::time::Instant::now() + duration;
    let expires_at = (SystemTime::now() + duration)
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let task = tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        let _ = tokio::task::spawn_blocking(move || {
            release();
            completed.send_replace(());
        })
        .await;
    });
    expirations.tasks.push((version, task));
    Some(u64::try_from(expires_at.as_millis()).unwrap_or(u64::MAX))
}
fn release(application: &Application, ids: &[ExchangeId]) -> Result<(), AppError> {
    let removed = application.service.catalog().forget_dismissed(ids);
    let bodies = application
        .body_store
        .as_ref()
        .map_or(Ok(()), |store| store.forget_entries(&removed));
    application.traces.forget_entries(&removed);
    bodies.map_err(|_| {
        AppError::new(
            crate::ErrorCategory::Unavailable,
            "Cleared body data could not be released",
            true,
        )
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clear_undo_thresholds_include_exact_boundaries() {
        assert_eq!(policy(99_999_999), (true, None));
        assert_eq!(policy(100_000_000), (true, Some(300)));
        assert_eq!(policy(999_999_999), (true, Some(300)));
        assert_eq!(policy(1_000_000_000), (false, None));
    }
}
