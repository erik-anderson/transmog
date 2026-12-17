//! Saved-capture windows own independent catalogs. Window roles are checked at
//! the IPC boundary, so hidden buttons are not a proxy-control permission.
use super::{ARTIFACT_SEQUENCE, DesktopState, create_main_window, is_allowed_navigation};
use std::sync::atomic::Ordering;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tauri::{Emitter, Manager, WebviewWindow, WebviewWindowBuilder, utils::config::WebviewUrl};
use transmog_app::{
    AppConfig, AppError, Application, BodyStoreConfig, ErrorCategory, ProxyRoute,
    SystemReplayExecutor,
};

pub(super) struct Viewer {
    pub application: Application,
    workspace_id: String,
    _root: Option<tempfile::TempDir>,
    pub review: Option<Arc<transmog_mcp::SessionReview>>,
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OpenedTrace {
    path: PathBuf,
    share_as_case: bool,
}
#[derive(Default)]
pub(super) struct WindowWorkspaces {
    pub viewers: Mutex<HashMap<String, Viewer>>,
    pending: Mutex<HashMap<String, Vec<OpenedTrace>>>,
}
impl WindowWorkspaces {
    pub fn review(&self, label: &str) -> Option<Arc<transmog_mcp::SessionReview>> {
        self.viewers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(label)
            .and_then(|viewer| viewer.review.clone())
    }
    pub fn prepare_network_profile(
        &self,
        workspace_id: &str,
        profile: transmog_app::NetworkProfileSnapshot,
    ) -> Result<Vec<Box<dyn FnOnce() + Send>>, AppError> {
        self.viewers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|viewer| viewer.workspace_id == workspace_id)
            .map(|viewer| {
                viewer
                    .application
                    .prepare_replay_network_profile(profile.clone())
            })
            .collect()
    }
    pub(super) fn workspace_id(&self, label: &str) -> Option<String> {
        self.viewers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(label)
            .map(|viewer| viewer.workspace_id.clone())
    }
    pub fn application(&self, label: &str) -> Result<Application, AppError> {
        self.viewers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(label)
            .map(|viewer| viewer.application.clone())
            .ok_or_else(|| error("This capture window is no longer available"))
    }
    pub fn queue(&self, label: &str, paths: Vec<PathBuf>, share_as_case: bool) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let queue = pending.entry(label.into()).or_default();
        queue.extend(paths.into_iter().map(|path| OpenedTrace {
            path,
            share_as_case,
        }));
    }
    pub fn take(&self, label: &str) -> Vec<OpenedTrace> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(label)
            .unwrap_or_default()
    }
}

#[allow(clippy::too_many_lines)] // Keep the viewer's complete command allowlist explicit for authorization review.
pub(super) fn viewer_command_allowed(command: &str) -> bool {
    matches!(
        command,
        "app_status"
            | "converter_header_value"
            | "converter_header_input"
            | "copy_header_field"
            | "client_certificate_status"
            | "product_state"
            | "save_workspace_preferences"
            | "desktop_bootstrap"
            | "record_frontend_diagnostic"
            | "query_sessions"
            | "session_summaries"
            | "query_traffic_view"
            | "traffic_view_ids"
            | "traffic_facets"
            | "traffic_favorites"
            | "change_traffic_favorites"
            | "traffic_view_rows"
            | "extension_traffic_columns"
            | "extension_traffic_facets"
            | "classify_traffic_rows"
            | "traffic_timeline_rows"
            | "release_traffic_view"
            | "session_detail"
            | "incident_intake"
            | "trace_marker_reviews"
            | "change_trace_marker"
            | "add_trace_marker"
            | "discard_marker_changes"
            | "set_marker_draft_dirty"
            | "close_trace_window"
            | "review_traffic_export"
            | "case_export_choices"
            | "prepare_case_export"
            | "save_case_export"
            | "save_open_case"
            | "choose_case"
            | "open_case"
            | "saved_file_is_case"
            | "inspect_case_source"
            | "read_case_context"
            | "save_case_working_copy"
            | "cancel_case_operation"
            | "close_case"
            | "compare_evidence"
            | "close_comparison"
            | "cancel_comparison"
            | "comparison_page"
            | "comparison_stale"
            | "comparison_bytes"
            | "comparison_fields"
            | "compare_captures"
            | "capture_comparison_page"
            | "capture_comparison_entries"
            | "close_capture_comparison"
            | "stream_page"
            | "stream_message"
            | "save_stream_message"
            | "inspect_certificates"
            | "inspect_headers"
            | "copy_message_headers"
            | "copy_message_url"
            | "request_command"
            | "copy_all_headers"
            | "composer_source"
            | "save_request_body"
            | "inspect_body"
            | "inspect_auth"
            | "auth_value"
            | "auth_converter_input"
            | "auth_values"
            | "auth_source"
            | "related_auth"
            | "cancel_auth"
            | "visualizer_page"
            | "visualizer_choices"
            | "activate_visualizer"
            | "reload_visualizer"
            | "visualizer_reload_status"
            | "expand_visualizer"
            | "poll_visualizer_live"
            | "stop_visualizer_live"
            | "visualizer_source"
            | "visualizer_active"
            | "deactivate_visualizer"
            | "read_body_range"
            | "save_response_body"
            | "save_traffic_trace"
            | "open_captured_page"
            | "captured_page_report"
            | "captured_page_choices"
            | "cancel_captured_page"
            | "watch_sessions"
            | "execute_composer"
            | "cancel_composer"
            | "composer_history_request"
            | "composer_history_result"
            | "composer_history"
            | "remove_traffic_entries"
            | "undo_traffic_removal"
            | "redo_traffic_clear"
            | "clear_traffic"
            | "remove_unselected_traffic_entries"
            | "search_traffic"
            | "traffic_search_entry"
            | "matching_traffic_ids"
            | "cancel_traffic_search"
            | "buffer_status"
            | "import_trace"
            | "netlog_archive_members"
            | "open_capture_window"
            | "netlog_available_requests"
            | "netlog_events"
            | "netlog_raw_event"
            | "capture_text_page"
            | "capture_body_page"
            | "netlog_request_link"
            | "netlog_cancel_search"
            | "netlog_request_context"
            | "netlog_saved_observation"
            | "cancel_trace_import"
            | "trace_metadata_list"
            | "trace_metadata"
            | "inspect_trace_metadata"
            | "pick_trace_path"
            | "open_trace_viewer"
            | "open_main_window"
            | "take_opened_traces"
            | "mcp_review_state"
    )
}
pub(super) fn opened_files(arguments: &[String], cwd: &Path) -> Vec<PathBuf> {
    arguments
        .iter()
        .skip(1)
        .filter_map(|argument| {
            let path = PathBuf::from(argument);
            let path = if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            };
            transmog_app::detect_trace_format(&path)
                .is_some()
                .then_some(path)
        })
        .collect()
}

fn inherit_viewer_settings(viewer: &Application, source: &Application) -> Result<(), AppError> {
    // Initial inheritance explicitly copies these choices; later geometry writes
    // preserve independently edited fields through the narrow settings boundary.
    let initial = viewer.product_state().preferences;
    viewer.save_product_settings(
        source.product_state(),
        Some(&initial.process_inspection),
        Some(initial.decrypt_https),
    )?;
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep the viewer’s native registration and rollback in one lifecycle."
)]
pub(super) fn create_viewer(
    app: &tauri::AppHandle,
    paths: Vec<PathBuf>,
    source_window: Option<&str>,
    share_as_case: bool,
) -> Result<String, AppError> {
    let state = app.state::<DesktopState>();
    // Creation runs on the setup thread or an owned blocking worker. Serialize
    // with profile activation so no new viewer starts with a retired recipe.
    let _profile_operation = state.certificate_operation.blocking_lock();
    let source_label = source_window
        .map(str::to_owned)
        .or_else(|| state.named.active_window());
    let (source, workspace_id) = if let Some(label) = source_label {
        (
            state.application_for_label(&label)?,
            state
                .workspace_id_for_label(&label)
                .ok_or_else(|| error("The source window is no longer available."))?,
        )
    } else {
        (state.application.clone(), "unnamed".into())
    };
    let owner = state
        .named
        .loaded_application(&workspace_id)
        .ok_or_else(|| error("The owning workbench is no longer available."))?;
    let mut viewers = state
        .workspaces
        .viewers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.closing.load(Ordering::Acquire) {
        return Err(error(
            "Transmog is closing. Open the viewer after the update.",
        ));
    }
    if viewers.len() >= 8 {
        return Err(error(
            "Close a capture viewer before opening another (maximum 8)",
        ));
    }
    let root = tempfile::Builder::new()
        .prefix("transmog-viewer-")
        .tempdir()
        .map_err(|_| error("Viewer storage could not be created"))?;
    let label = format!(
        "viewer-{}",
        ARTIFACT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    #[cfg(feature = "desktop-test-fixtures")]
    let replay = match &state.certificate_test_fixture {
        Some(fixture) => {
            SystemReplayExecutor::with_tls_factory(ProxyRoute::Auto, fixture.factory())
        }
        None => SystemReplayExecutor::new(ProxyRoute::Auto),
    };
    #[cfg(not(feature = "desktop-test-fixtures"))]
    let replay = SystemReplayExecutor::new(ProxyRoute::Auto);
    let replay = replay
        .map_err(|_| error("Composer trust could not be initialized"))?
        .with_client_certificate_resolver(
            source
                .client_certificates()
                .or_else(|| owner.client_certificates())
                .expect("desktop certificate controller")
                .resolver(),
            format!("composer:{label}"),
        )
        .map_err(|_| error("Composer certificate transport could not be initialized"))?;
    let application = Application::new(AppConfig {
        replay_executor: Some(Arc::new(replay)),
        body_store: Some(BodyStoreConfig::product_default(root.path().join("bodies"))),
        preview_worker_executable: super::packaged_preview_worker(),
        extensions: Some(source.extensions()),
        ..AppConfig::default()
    })?;
    application.inherit_debugger_preferences(&source)?;
    inherit_viewer_settings(&application, &source)?;
    application.prepare_replay_network_profile(
        source
            .product_state()
            .preferences
            .network_profiles
            .active_profile,
    )?();
    // These windows all render the trusted application shell. Sharing its
    // browser profile avoids a browser process per viewer; evidence and IPC
    // permissions remain isolated by the window's Rust application instance.
    let profile = state.webview_data_path.clone();
    viewers.insert(
        label.clone(),
        Viewer {
            application,
            workspace_id,
            _root: Some(root),
            review: None,
        },
    );
    drop(viewers);
    state.workspaces.queue(&label, paths, share_as_case);
    let result = WebviewWindowBuilder::new(
        app,
        &label,
        WebviewUrl::CustomProtocol(
            tauri::Url::parse("transmog-ui://localhost/").expect("fixed URL"),
        ),
    )
    .title("Transmog — Capture viewer")
    .inner_size(1200.0, 820.0)
    .min_inner_size(760.0, 520.0)
    .data_directory(profile)
    .on_navigation(is_allowed_navigation)
    .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
    .build()
    .inspect(super::debugger_workspace::install_shortcut);
    if result.is_err() {
        state
            .workspaces
            .viewers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&label);
        state.workspaces.take(&label);
        return Err(error("Capture viewer could not be opened"));
    }
    Ok(label)
}

pub(super) fn review_agent_session(
    app: &tauri::AppHandle,
    review: transmog_mcp::SessionReview,
) -> Result<String, AppError> {
    let state = app.state::<DesktopState>();
    let mut viewers = state
        .workspaces
        .viewers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((label, _)) = viewers.iter().find(|(_, viewer)| {
        viewer
            .review
            .as_ref()
            .is_some_and(|existing| existing.id() == review.id())
    }) {
        let label = label.clone();
        drop(viewers);
        if let Some(window) = app.get_webview_window(&label) {
            focus(&window);
        }
        return Ok(label);
    }
    if viewers.len() >= 8 || state.closing.load(Ordering::Acquire) {
        return Err(error("Close a capture viewer before opening this review"));
    }
    let label = format!(
        "viewer-{}",
        ARTIFACT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let title = format!("Transmog — {}", review.name());
    viewers.insert(
        label.clone(),
        Viewer {
            application: review.application(),
            workspace_id: review.workspace_id().unwrap_or_else(|| "unnamed".into()),
            _root: None,
            review: Some(Arc::new(review)),
        },
    );
    drop(viewers);
    let result = WebviewWindowBuilder::new(
        app,
        &label,
        WebviewUrl::CustomProtocol(
            tauri::Url::parse("transmog-ui://localhost/").expect("fixed URL"),
        ),
    )
    .title(title)
    .inner_size(1200.0, 820.0)
    .min_inner_size(760.0, 520.0)
    .data_directory(state.webview_data_path.clone())
    .on_navigation(is_allowed_navigation)
    .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
    .build();
    if let Ok(window) = &result {
        super::debugger_workspace::install_shortcut(window);
    }
    if result.is_err() {
        state
            .workspaces
            .viewers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&label);
        return Err(error("The session review window could not be opened"));
    }
    Ok(label)
}

pub(super) fn agent_review_command_allowed(command: &str) -> bool {
    matches!(
        command,
        "mcp_review_state"
            | "mcp_review_dirty"
            | "mcp_review_publish"
            | "automation_status"
            | "change_header_rule"
            | "test_header_rule"
            | "change_response_transform"
            | "test_response_transform"
    )
}

pub(super) fn activate_files(app: &tauri::AppHandle, paths: Vec<PathBuf>) {
    // Shift-click and middle-click on the taskbar relaunch the executable.
    // Keep proxy ownership in this process and give that launch a fresh viewer.
    let state = app.state::<DesktopState>();
    if let Some(window) = state
        .named
        .active_window()
        .filter(|label| state.named.workbench_id_for_action(label).is_ok())
        .and_then(|label| app.get_webview_window(&label))
        .filter(|_| !paths.is_empty())
    {
        state.workspaces.queue(window.label(), paths, false);
        focus(&window);
        let _ = window.emit_to(window.label(), "trace-open-request", ());
    } else {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(error) = create_viewer(&app, paths, None, false) {
                app.state::<DesktopState>().application.record_diagnostic(
                    transmog_app::DiagnosticLevel::Error,
                    "viewer",
                    "open-failed",
                    &error.message,
                );
            }
        });
    }
}
fn focus(window: &WebviewWindow) {
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
}
#[tauri::command]
pub(super) async fn open_main_window(window: WebviewWindow) -> Result<(), String> {
    open_workbench(window.app_handle().clone(), Some(window.label().to_owned())).await
}

pub(super) async fn open_workbench(
    app: tauri::AppHandle,
    source_window: Option<String>,
) -> Result<(), String> {
    let agent_app = app.clone();
    let named = app.state::<DesktopState>().named.clone();
    let _operation = named.opening.lock().await;
    // WebView2 window creation must not run in a synchronous IPC callback.
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DesktopState>();
        if state.closing.load(Ordering::Acquire) {
            return Err("Transmog is closing for an update.".to_owned());
        }
        let workspace_id = source_window
            .as_deref()
            .map(|label| {
                state
                    .workspace_id_for_label(label)
                    .ok_or("The source window is no longer available.")
            })
            .transpose()?;
        let label = match workspace_id.as_deref() {
            Some(id) => state.named.window_for_workspace(id)?,
            None => state.named.active_window(),
        };
        if let Some(label) = label {
            let window = app
                .get_webview_window(&label)
                .ok_or("That workbench is still changing windows. Try again.")?;
            window
                .show()
                .and_then(|()| window.unminimize())
                .and_then(|()| window.set_focus())
                .map_err(|error| error.to_string())?;
            if !state.named.focused(&label) {
                return Err("That workbench is closing. Try again after it closes.".into());
            }
            return Ok(());
        }
        create_main_window(
            &app,
            &super::named_workspaces::next_window_label(),
            workspace_id,
        )
        .map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| "Main window worker failed".to_owned())??;
    super::mcp::AgentState::start(&agent_app);
    Ok(())
}
#[tauri::command]
pub(super) async fn open_trace_viewer(
    paths: Vec<PathBuf>,
    share_as_case: Option<bool>,
    window: tauri::WebviewWindow,
) -> Result<String, AppError> {
    let share_as_case = share_as_case.unwrap_or_default();
    if (share_as_case && paths.len() != 1)
        || paths
            .iter()
            .any(|path| !path.is_absolute() || !path.is_file())
    {
        return Err(error("Choose existing capture files"));
    }
    tauri::async_runtime::spawn_blocking(move || {
        create_viewer(
            window.app_handle(),
            paths,
            Some(window.label()),
            share_as_case,
        )
    })
    .await
    .map_err(|_| error("Capture viewer worker failed"))?
}
#[tauri::command]
pub(super) fn take_opened_traces(
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Vec<OpenedTrace> {
    state.workspaces.take(window.label())
}
#[tauri::command]
pub(super) async fn pick_trace_path(window: WebviewWindow) -> Option<String> {
    rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_title("Open saved traffic")
        .add_filter(
            "Traffic captures",
            &[
                "saz", "tmcap", "har", "netlog", "json", "jsonl", "gz", "gzip", "zip",
            ],
        )
        .pick_file()
        .await
        .map(|file| file.path().to_string_lossy().into_owned())
}
fn error(message: &str) -> AppError {
    AppError {
        exception: None,
        logs: Vec::new(),
        category: ErrorCategory::Unavailable,
        message: message.into(),
        retryable: true,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn launch_and_pending_queue_keep_every_file_in_order() {
        let root = tempfile::tempdir().unwrap();
        let mut arguments = vec!["transmog".to_owned()];
        for index in 0..20 {
            let name = format!("input-{index}.saz");
            std::fs::write(root.path().join(&name), b"PK\x03\x04fixture").unwrap();
            arguments.push(name);
        }
        let paths = super::opened_files(&arguments, root.path());
        assert_eq!(paths.len(), 20);
        let windows = super::WindowWorkspaces::default();
        windows.queue("main", paths[..10].to_vec(), false);
        windows.queue("main", paths[10..].to_vec(), false);
        let pending = windows.take("main");
        assert!(pending.iter().map(|file| &file.path).eq(&paths));
        assert!(windows.take("main").is_empty());
    }

    #[test]
    fn file_launch_keeps_saz_and_native_inputs_and_ignores_bare_case_zips() {
        let root = tempfile::tempdir().unwrap();
        for name in [
            "traffic.saz",
            "traffic.SAZ",
            "old.tmcase.zip",
            "old.tmrules.zip",
        ] {
            std::fs::write(root.path().join(name), b"PK\x03\x04fixture").unwrap();
        }
        std::fs::write(root.path().join("case.tmcase.tmcap"), b"TMCAP001\0").unwrap();
        let arguments: Vec<_> = [
            "transmog",
            "traffic.saz",
            "traffic.SAZ",
            "case.tmcase.tmcap",
            "old.tmcase.zip",
            "old.tmrules.zip",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            super::opened_files(&arguments, root.path()),
            ["traffic.saz", "traffic.SAZ", "case.tmcase.tmcap"].map(|name| root.path().join(name))
        );
    }
    use super::*;
    #[tokio::test]
    async fn capture_viewer_shared_commands_resolve_its_owning_workbench() {
        let profile = tempfile::tempdir().unwrap();
        let state = super::super::tests::isolated_proxy_desktop(profile.path()).await;
        let workspace_id = state.named.create("Billing".into()).unwrap();
        state
            .named
            .get_or_load(&workspace_id, &state)
            .await
            .unwrap();
        state
            .named
            .bind(&workspace_id, "workspace-billing")
            .unwrap();
        state.named.focused("workspace-billing");
        state.named.bind("unnamed", "main").unwrap();
        state.named.focused("main");
        let viewer = "viewer-billing";
        state.workspaces.viewers.lock().unwrap().insert(
            viewer.into(),
            Viewer {
                application: Application::new(AppConfig::default()).unwrap(),
                workspace_id,
                _root: None,
                review: None,
            },
        );
        assert!(state.application.client_certificates().is_none());
        assert!(
            state
                .application_for_label(viewer)
                .unwrap()
                .client_certificates()
                .is_none()
        );
        assert!(
            state
                .workbench_application_for_label(viewer)
                .unwrap()
                .client_certificates()
                .is_some()
        );
        assert_eq!(
            state.related_workbench_label(viewer).as_deref(),
            Some("workspace-billing")
        );
        assert_eq!(
            state
                .related_workbench_label("workspace-billing")
                .as_deref(),
            Some("workspace-billing")
        );
        assert!(state.named.begin_close("workspace-billing"));
        assert_eq!(state.related_workbench_label(viewer), None);
    }

    #[tokio::test]
    async fn profile_updates_reach_open_viewers_without_replacing_their_workspace() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        use transmog_app::{AllowedHttpProtocols, ComposerRequest};
        let workspaces = WindowWorkspaces::default();
        let mut applications = Vec::new();
        for index in 0..3 {
            let application = Application::new(AppConfig {
                replay_executor: Some(Arc::new(
                    SystemReplayExecutor::new(ProxyRoute::Http1).unwrap(),
                )),
                ..AppConfig::default()
            })
            .unwrap();
            workspaces.viewers.lock().unwrap().insert(
                format!("viewer-{index}"),
                Viewer {
                    application: application.clone(),
                    workspace_id: if index < 2 { "checkout" } else { "billing" }.into(),
                    _root: Some(tempfile::tempdir().unwrap()),
                    review: None,
                },
            );
            if index < 2 {
                applications.push((application.clone(), application.product_state()));
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let input = ComposerRequest {
            method: "GET".into(),
            url: format!("http://{}/", listener.local_addr().unwrap()),
            headers: vec![],
            body: String::new(),
            body_is_hex: false,
            body_source: None,
            source_entry_id: None,
            acknowledge_non_idempotent: false,
            acknowledge_credentials: false,
        };
        let mut blocked = transmog_app::NetworkProfileSnapshot::default();
        blocked.settings.protocols = AllowedHttpProtocols {
            http1: false,
            http2: false,
            http3: false,
        };
        let updates = workspaces
            .prepare_network_profile("checkout", blocked)
            .unwrap();
        assert_eq!(updates.len(), 2);
        for update in updates {
            update();
        }
        for (application, original) in &applications {
            assert!(application.execute_composer(input.clone()).await.is_err());
            assert_eq!(&application.product_state(), original);
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(socket.read_u8().await.unwrap());
                }
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await
                    .unwrap();
            }
        });
        for update in workspaces
            .prepare_network_profile("checkout", transmog_app::NetworkProfileSnapshot::default())
            .unwrap()
        {
            update();
        }
        for (application, original) in applications {
            assert_eq!(
                application
                    .execute_composer(input.clone())
                    .await
                    .unwrap()
                    .body,
                "ok"
            );
            assert_eq!(application.product_state(), original);
        }
        server.await.unwrap();
    }

    #[test]
    fn viewer_permissions_exclude_every_proxy_and_certificate_mutation() {
        for command in [
            "start_proxy",
            "cancel_requests",
            "stop_application",
            "retry_host_restore",
            "recover_windows_proxy",
            "install_certificate",
            "remove_certificate",
            "create_ca",
            "reset_ca",
            "start_capture",
            "reload_extension",
            "package_extension",
            "export_extension",
            "stop_capture",
            "show_recording_file",
            "activate_automation",
            "change_header_rule",
            "change_response_transform",
            "test_response_transform",
            "test_header_rule",
            "change_response_set",
            "response_set_overlaps",
            "enable_breakpoints",
            "save_product_state",
            "save_client_certificate_policy",
            "client_certificate_identities",
            "client_certificate_request",
            "decide_client_certificate",
        ] {
            assert!(!viewer_command_allowed(command), "{command}");
        }
        for command in [
            "import_trace",
            "netlog_archive_members",
            "netlog_available_requests",
            "netlog_events",
            "netlog_raw_event",
            "capture_text_page",
            "netlog_request_link",
            "netlog_cancel_search",
            "netlog_request_context",
            "traffic_favorites",
            "change_traffic_favorites",
            "execute_composer",
            "request_command",
            "read_body_range",
            "inspect_auth",
            "auth_value",
            "auth_converter_input",
            "auth_values",
            "auth_source",
            "related_auth",
            "cancel_auth",
            "visualizer_choices",
            "activate_visualizer",
            "reload_visualizer",
            "visualizer_reload_status",
            "expand_visualizer",
            "poll_visualizer_live",
            "stop_visualizer_live",
            "visualizer_source",
            "visualizer_active",
            "deactivate_visualizer",
            "visualizer_page",
            "inspect_certificates",
            "copy_message_url",
            "open_main_window",
        ] {
            assert!(viewer_command_allowed(command));
        }
    }
}
