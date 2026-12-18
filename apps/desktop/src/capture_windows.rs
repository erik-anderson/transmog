//! A detached capture reads its owner's live evidence. Never accept a destination
//! window label or a Traffic exchange ID from a child.
use super::{AppError, Application, DesktopState, unavailable_workbench};
use std::{
    cell::LazyCell,
    collections::{HashMap, HashSet},
    sync::{Mutex, atomic::Ordering},
};
use tauri::{
    Emitter, Manager, WebviewWindow, WebviewWindowBuilder, ipc::Channel, utils::config::WebviewUrl,
};

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum CaptureChange {
    Removed,
    DiagnosticsCleared,
    EventsSuspended,
    EventsRestored,
    RequestLinksChanged,
}

#[derive(Default)]
pub(super) struct CaptureWindows(Mutex<HashMap<String, Entry>>);

#[derive(Clone)]
struct Binding {
    owner: String,
    workspace: Option<String>,
    trace: String,
}

struct Entry {
    binding: Binding,
    view: serde_json::Value,
    ready: Option<tokio::sync::oneshot::Sender<()>>,
    changes: Option<Channel<CaptureChange>>,
}

impl CaptureWindows {
    // Send only the state transition, scoped by both owner and capture. Never
    // call into a WebView while the window registry is locked.
    fn notify(
        &self,
        owner: &str,
        affected: impl FnOnce() -> HashSet<String>,
        change: impl Fn(&String) -> Option<CaptureChange>,
    ) {
        let subscribers = self
            .0
            .lock()
            .unwrap()
            .values()
            .filter(|entry| entry.binding.owner == owner)
            .filter_map(|entry| Some((entry.changes.clone()?, entry.binding.trace.clone())))
            .collect::<Vec<_>>();
        // Saved summaries can have live request links without original events
        // to suspend. Resolve affected sources only if a subscriber needs them.
        let linked = LazyCell::new(affected);
        for (channel, trace) in subscribers {
            let update = change(&trace).or_else(|| {
                linked
                    .contains(&trace)
                    .then_some(CaptureChange::RequestLinksChanged)
            });
            if let Some(update) = update {
                let _ = channel.send(update);
            }
        }
    }

    pub(super) fn cleared(
        &self,
        owner: &str,
        app: &Application,
        result: &transmog_app::TrafficClearResult,
    ) {
        self.notify(
            owner,
            || app.affected_capture_ids(&result.ids),
            |id| {
                if result.removed_netlogs.contains(id) {
                    Some(CaptureChange::Removed)
                } else if result.cleared_netlogs.contains(id) {
                    Some(CaptureChange::DiagnosticsCleared)
                } else {
                    result
                        .suspended_netlogs
                        .contains(id)
                        .then_some(CaptureChange::EventsSuspended)
                }
            },
        );
    }

    pub(super) fn changed(
        &self,
        owner: &str,
        result: &transmog_app::TrafficRemovalResult,
        affected: impl FnOnce() -> HashSet<String>,
    ) {
        self.notify(owner, affected, |id| {
            if result.restored_netlogs.contains(id) {
                Some(CaptureChange::EventsRestored)
            } else {
                result
                    .suspended_netlogs
                    .contains(id)
                    .then_some(CaptureChange::EventsSuspended)
            }
        });
    }

    pub(super) fn request_links_changed(&self, owner: &str, app: &Application, ids: &[String]) {
        self.notify(owner, || app.affected_capture_ids(ids), |_| None);
    }

    pub(super) fn contains(&self, label: &str) -> bool {
        self.0.lock().unwrap().contains_key(label)
    }

    fn binding(&self, label: &str) -> Option<Binding> {
        self.0.lock().unwrap().get(label).map(|e| e.binding.clone())
    }

    pub(super) fn owner(&self, label: &str) -> Option<String> {
        self.binding(label).map(|binding| binding.owner)
    }

    pub(super) fn release(&self, label: &str, app: &tauri::AppHandle) {
        let children = {
            let mut entries = self.0.lock().unwrap();
            entries.remove(label);
            entries
                .iter()
                .filter(|(_, entry)| entry.binding.owner == label)
                .map(|(key, _)| key.clone())
                .collect::<Vec<_>>()
        };
        for key in children {
            if let Some(child) = app.get_webview_window(&key) {
                let _ = child.destroy();
            }
        }
    }
}

pub(super) fn command_allowed(command: &str) -> bool {
    matches!(
        command,
        "capture_window_data"
            | "capture_window_ready"
            | "capture_window_request"
            | "netlog_available_requests"
            | "netlog_events"
            | "netlog_raw_event"
            | "netlog_cancel_search"
            | "capture_text_page"
    )
}

impl Binding {
    fn application(&self, state: &DesktopState) -> Result<Application, AppError> {
        if state.workspace_id_for_label(&self.owner) != self.workspace {
            return Err(unavailable_workbench(
                "The original workspace is no longer open.",
            ));
        }
        state.application_for_label(&self.owner)
    }
}

pub(super) fn application(
    state: &DesktopState,
    window: &WebviewWindow,
    trace: &str,
) -> Result<Application, AppError> {
    if let Some(binding) = window.state::<CaptureWindows>().binding(window.label()) {
        if trace != binding.trace {
            return Err(unavailable_workbench(
                "This capture belongs to another window.",
            ));
        }
        return binding.application(state);
    }
    state.window_application(window)
}

#[tauri::command]
pub(super) async fn open_capture_window(
    window: WebviewWindow,
    trace_id: String,
    view: serde_json::Value,
) -> Result<(), String> {
    let app = window.app_handle().clone();
    let state = app.state::<DesktopState>();
    state
        .window_application(&window)
        .and_then(|app| app.trace_metadata_preview(&trace_id))
        .map_err(|e| e.message)?;
    let binding = Binding {
        owner: window.label().into(),
        workspace: state.workspace_id_for_label(window.label()),
        trace: trace_id,
    };
    let sequence = super::ARTIFACT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let label = format!("capture-{sequence}");
    let (ready, received) = tokio::sync::oneshot::channel();
    let windows = app.state::<CaptureWindows>();
    windows.0.lock().unwrap().insert(
        label.clone(),
        Entry {
            binding,
            view,
            ready: Some(ready),
            changes: None,
        },
    );
    let create_app = app.clone();
    let child_label = label.clone();
    let opened = tauri::async_runtime::spawn_blocking(move || {
        let state = create_app.state::<DesktopState>();
        if state.closing.load(Ordering::Acquire) {
            return Err("Transmog is closing.".to_owned());
        }
        WebviewWindowBuilder::new(
            &create_app,
            &child_label,
            WebviewUrl::CustomProtocol(
                tauri::Url::parse("transmog-ui://localhost/").expect("fixed URL"),
            ),
        )
        .title("Capture details — Transmog")
        .inner_size(1100.0, 780.0)
        .min_inner_size(440.0, 360.0)
        .visible(false)
        .data_directory(state.webview_data_path.clone())
        .on_navigation(super::is_allowed_navigation)
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        .build()
        .map(|_| ())
        .map_err(|_| "Capture details could not be opened.".to_owned())
    })
    .await
    .map_err(|_| "The capture window worker stopped.".to_owned())
    .and_then(|result| result);
    let result = match opened {
        Ok(()) => tokio::time::timeout(std::time::Duration::from_secs(30), received)
            .await
            .map_err(|_| "The capture window did not finish opening.".to_owned())
            .and_then(|v| {
                v.map_err(|_| "The capture window closed before it was ready.".to_owned())
            }),
        Err(error) => Err(error),
    };
    if result.is_err() {
        windows.release(&label, &app);
        if let Some(child) = app.get_webview_window(&label) {
            let _ = child.destroy();
        }
    }
    result
}

#[tauri::command]
pub(super) fn capture_window_data(
    window: WebviewWindow,
    changes: Channel<CaptureChange>,
) -> Result<(transmog_app::TraceMetadataView, serde_json::Value), String> {
    let windows = window.state::<CaptureWindows>();
    let (binding, view) = {
        let mut entries = windows.0.lock().unwrap();
        let entry = entries
            .get_mut(window.label())
            .ok_or("This capture is no longer open.")?;
        // Subscribe before taking the snapshot so a concurrent clear cannot be missed.
        entry.changes = Some(changes);
        (entry.binding.clone(), entry.view.take())
    };
    let trace = binding
        .application(&window.state::<DesktopState>())
        .and_then(|app| app.trace_metadata_preview(&binding.trace))
        .map_err(|e| e.message)?;
    Ok((trace, view))
}

#[tauri::command]
pub(super) fn capture_window_ready(window: WebviewWindow) -> Result<(), String> {
    let ready = window
        .state::<CaptureWindows>()
        .0
        .lock()
        .unwrap()
        .get_mut(window.label())
        .and_then(|entry| entry.ready.take())
        .ok_or("This capture is no longer opening.")?;
    window
        .show()
        .and_then(|()| window.set_focus())
        .map_err(|e| e.to_string())?;
    ready
        .send(())
        .map_err(|()| "The original window closed.".into())
}

#[tauri::command]
pub(super) fn capture_window_request(
    window: WebviewWindow,
    original_id: String,
    reveal: bool,
    utc: bool,
) -> Result<(), String> {
    let binding = window
        .state::<CaptureWindows>()
        .binding(window.label())
        .ok_or("This capture is no longer open.")?;
    let app = binding
        .application(&window.state::<DesktopState>())
        .map_err(|e| e.message)?;
    let id = app
        .netlog_request_link(&binding.trace, &original_id)
        .ok_or("The related request is no longer retained in Traffic.")?;
    let owner = window
        .get_webview_window(&binding.owner)
        .ok_or("The Traffic window has closed.")?;
    owner
        .unminimize()
        .and_then(|()| owner.show())
        .and_then(|()| owner.set_focus())
        .and_then(|()| owner.emit_to(owner.label(), "capture-request", (id, reveal, utc)))
        .map_err(|_| "The Traffic window could not be focused.".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn undo_only_notifies_children_showing_the_affected_capture_in_that_window() {
        use super::{Binding, CaptureWindows, Channel, Entry};
        let windows = CaptureWindows::default();
        let (sent, received) = std::sync::mpsc::channel();
        for (label, owner, trace) in [
            ("first", "main", "log"),
            ("second", "main", "log"),
            ("saved", "main", "saved-log"),
            ("unrelated", "main", "other"),
            ("different-owner", "workspace-2", "log"),
        ] {
            let sent = sent.clone();
            windows.0.lock().unwrap().insert(
                label.into(),
                Entry {
                    binding: Binding {
                        owner: owner.into(),
                        workspace: None,
                        trace: trace.into(),
                    },
                    view: serde_json::Value::Null,
                    ready: None,
                    changes: Some(Channel::new(move |_| {
                        sent.send(label).unwrap();
                        Ok(())
                    })),
                },
            );
        }
        windows.changed(
            "main",
            &transmog_app::TrafficRemovalResult {
                restored_netlogs: vec!["log".into()],
                suspended_netlogs: vec![],
                ids: vec![],
                undo_expires_at: None,
            },
            || ["log".into(), "saved-log".into()].into(),
        );
        let mut notified = received.try_iter().collect::<Vec<_>>();
        notified.sort_unstable();
        assert_eq!(notified, ["first", "saved", "second"]);
    }

    #[test]
    fn detached_capture_only_reads_evidence_and_follows_request_links() {
        for command in [
            "netlog_available_requests",
            "netlog_events",
            "capture_text_page",
            "capture_window_request",
        ] {
            assert!(super::command_allowed(command));
        }
        for command in [
            "open_capture_window",
            "import_trace",
            "clear_traffic",
            "trace_metadata_list",
            "start_proxy",
        ] {
            assert!(!super::command_allowed(command));
        }
    }
}
