#![allow(clippy::needless_pass_by_value)] // Tauri commands deserialize owned IPC arguments.

#[path = "auth.rs"]
mod auth;
#[path = "breakpoint_rules.rs"]
mod breakpoint_rules;
#[path = "capture_windows.rs"]
mod capture_windows;
#[path = "captured_preview.rs"]
mod captured_preview;
#[path = "comparison.rs"]
mod comparison;
#[path = "debugger_workspace.rs"]
mod debugger_workspace;
#[path = "extension_management.rs"]
mod extension_management;
#[path = "format_converter.rs"]
mod format_converter;
#[path = "incidents.rs"]
mod incidents;
#[path = "mcp.rs"]
mod mcp;
#[path = "named_workspaces.rs"]
mod named_workspaces;
#[path = "portable_cases.rs"]
mod portable_cases;
#[path = "saved_demos.rs"]
mod saved_demos;
#[path = "visualizers.rs"]
mod visualizers;
#[path = "window_workspaces.rs"]
mod workspaces;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use percent_encoding::percent_decode_str;
use serde::Serialize;
use tauri::{
    Emitter, Manager, State, WebviewWindowBuilder,
    http::{Request, Response, StatusCode, header},
    ipc::Channel,
    utils::config::WebviewUrl,
};
use transmog_app::{
    AppConfig, AppError, AppLifecycle, AppStatus, Application, ArtifactKind, AuthoredResponseAsset,
    AutoResponseBatchInput, AutoResponseBatchResult, AutoResponseTestInput, AutoResponseTestResult,
    AutomationCandidate, AutomationRuleSet, AutomationStatus, BodyInspection,
    BodyInspectionRequest, BreakpointAction, BreakpointCorrelation, BreakpointDecision,
    BreakpointDetail, BreakpointQueueStatus, BreakpointSettings, BreakpointStatus, CaCreateRequest,
    CaIdentity, CaptureReadModel, CaptureStartRequest, CaptureSummaryView, ComposerHistoryRequest,
    ComposerRequest, ComposerResult, ComposerSnapshot, ComposerSource, DiagnosticLevel,
    DiagnosticsReport, ExportFormat, ExportRequest, ExportResult, ImportRequest,
    ImportResponseAsset, ProductSettingsSection, ProductState, ProxyRoute, ProxyStartRequest,
    RequestCommand, RequestCommandFormat, ResponseAsset, ResponseAssetEdit,
    ResponseAssetInspection, ResponseFileResult, RuntimeDiagnostics, ScriptCandidate, ScriptDraft,
    ScriptInvocation, ScriptResult, ScriptStatus, SessionDetail, SessionHint, SessionPage,
    SessionQueryInput, SessionResponseAsset, SessionSummary, SupportBundleRequest,
    SupportBundleResult, SystemReplayExecutor, TraceSaveOptions, TraceSaveResult,
    TrafficTimelineRow, TrafficView, WindowState, WorkspacePreferences,
};
use transmog_app_webui::{AppRenderer, ShellView, UiError, UiResponse};
use transmog_host_windows::{
    CurrentUserCertificateStore, CurrentUserKeyProtection, OwnedCertificateRegistry,
    WindowsProxyIntegration,
};

const UI_HOST: &str = "transmog-ui.localhost";
static ARTIFACT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

// Large imports and searches must not enqueue one WebView message per entry.
// Always report the first update and completion; intermediate feedback is bounded.
fn progress_due(
    last: &std::sync::Mutex<Option<std::time::Instant>>,
    completed: u64,
    total: u64,
) -> bool {
    let now = std::time::Instant::now();
    let mut last = last
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_none_or(|previous| {
        now.duration_since(previous) >= std::time::Duration::from_millis(100)
    }) || completed >= total
    {
        *last = Some(now);
        true
    } else {
        false
    }
}

#[derive(Clone)]
struct DesktopState {
    #[cfg(feature = "desktop-test-fixtures")]
    certificate_test_fixture: Option<Arc<crate::certificate_test_fixture::Fixture>>,
    _client_certificate_controller:
        Arc<transmog_tls::windows_client_certificates::WindowsClientCertificateController>,
    workspaces: Arc<workspaces::WindowWorkspaces>,
    named: Arc<named_workspaces::NamedWorkspaces>,
    webview_data_path: PathBuf,
    application: Application,
    host: Arc<WindowsProxyIntegration>,
    owned_certificate: OwnedCertificateRegistry,
    certificate_operation: Arc<tokio::sync::Mutex<()>>,
    loopback_operation: Arc<tokio::sync::Mutex<()>>,
    ca_certificate_path: PathBuf,
    ca_private_key_path: PathBuf,
    diagnostics_path: PathBuf,
    export_root: PathBuf,
    closing: Arc<AtomicBool>,
}

#[tauri::command]
fn open_product_website() -> Result<(), String> {
    open_default_browser("https://transmog.net")
}

fn open_default_browser(url: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt as _;
    let system =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    std::process::Command::new(system.join("System32/rundll32.exe"))
        .args(["url.dll,FileProtocolHandler", url])
        .creation_flags(0x0800_0000)
        .spawn()
        .map(|_| ())
        .map_err(|_| "Windows could not open the default browser.".to_owned())
}

#[tauri::command]
fn open_response_set_live_page(
    id: String,
    incarnation: String,
    url: String,
    state: WorkspaceState,
) -> Result<(), String> {
    let status = state.application.automation_status();
    let set = status
        .response_sets
        .iter()
        .find(|set| set.id == id && set.incarnation == incarnation)
        .ok_or("This response set is no longer available.")?;
    let page = set
        .preview_page
        .as_ref()
        .ok_or("Choose a captured page first.")?;
    if page.url != url {
        return Err("The selected page changed. Review the current page before opening it.".into());
    }
    let target = tauri::Url::parse(&page.url).map_err(|_| "The saved page URL is invalid.")?;
    if !matches!(target.scheme(), "http" | "https") || target.host_str().is_none() {
        return Err("Only HTTP or HTTPS pages can open in the default browser.".into());
    }
    open_default_browser(target.as_str())
}

#[tauri::command]
async fn app_containers() -> Result<Vec<crate::loopback::AppContainer>, String> {
    tauri::async_runtime::spawn_blocking(crate::loopback::enumerate)
        .await
        .map_err(|_| "AppContainer enumeration could not complete.".to_owned())?
}

#[tauri::command]
async fn set_loopback_exemptions(
    change: crate::loopback::ExemptionChange,
    state: WorkspaceState,
) -> Result<Vec<crate::loopback::AppContainer>, String> {
    let _operation = state
        .loopback_operation
        .try_lock()
        .map_err(|_| "Another loopback exemption change is in progress.".to_owned())?;
    tauri::async_runtime::spawn_blocking(move || crate::loopback::request_change(&change))
        .await
        .map_err(|_| {
            "The exemption change could not complete. Refresh to inspect the current state."
                .to_owned()
        })?
}

#[tauri::command]
fn update_status(
    updates: State<'_, Arc<crate::updates::UpdateCoordinator>>,
) -> crate::updates::UpdateStatus {
    updates.status()
}

#[tauri::command]
fn set_automatic_update_checks(
    enabled: bool,
    updates: State<'_, Arc<crate::updates::UpdateCoordinator>>,
) -> Result<crate::updates::UpdateStatus, String> {
    updates.set_automatic_checks(enabled)
}

#[tauri::command]
async fn check_updates(
    app: tauri::AppHandle,
    manual: bool,
    state: WorkspaceState,
    updates: State<'_, Arc<crate::updates::UpdateCoordinator>>,
) -> Result<crate::updates::UpdateStatus, String> {
    let application = state
        .named
        .system_owner()
        .map_or_else(|| state.application.clone(), |(_, app)| app);
    updates
        .check(&app, &application, &state.ca_certificate_path, manual)
        .await
}

#[tauri::command]
async fn download_update(
    after_session: bool,
    progress: Channel<crate::updates::UpdateStatus>,
    updates: State<'_, Arc<crate::updates::UpdateCoordinator>>,
) -> Result<crate::updates::UpdateStatus, String> {
    updates.inner().stage(after_session, progress).await
}

#[tauri::command]
fn cancel_update(
    updates: State<'_, Arc<crate::updates::UpdateCoordinator>>,
) -> crate::updates::UpdateStatus {
    updates.cancel()
}

#[tauri::command]
fn remind_update(
    updates: State<'_, Arc<crate::updates::UpdateCoordinator>>,
) -> Result<crate::updates::UpdateStatus, String> {
    updates.remind()
}

#[tauri::command]
fn watch_update_close(
    channel: Channel<()>,
    window: tauri::WebviewWindow,
    updates: State<'_, Arc<crate::updates::UpdateCoordinator>>,
) {
    if is_workbench(window.label()) {
        updates.watch_close(window.label(), channel);
    }
}

#[tauri::command]
async fn install_update(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    reopen: bool,
    state: WorkspaceState,
    agents: State<'_, mcp::AgentState>,
    updates: State<'_, Arc<crate::updates::UpdateCoordinator>>,
) -> Result<bool, String> {
    let opening = state.named.opening.lock().await;
    if state.closing.swap(true, Ordering::AcqRel) {
        return Err("Transmog is already closing.".to_owned());
    }
    let result: Result<bool, String> = async {
        state.named.workbench_id_for_action(window.label())?;
        updates.ensure_ready()?;
        ensure_update_workspace_ready(&state, window.label())?;
        let Some(captures) =
            named_workspaces::confirm_close_captures(&window.as_ref().window(), &state, opening)
                .await
        else {
            return Ok(false);
        };
        ensure_update_workspace_ready(&state, window.label())?;
        persist_window_state(&state.application, &window.as_ref().window());
        agents.shutdown().await.map_err(|error| error.to_string())?;
        let _lifecycle = state.certificate_operation.lock().await;
        for application in state.named.applications() {
            application
                .stop_proxy_now()
                .await
                .map_err(|error| error.to_string())?;
        }
        state.named.flush_retained_traffic(None).await?;
        captures.save_after_stop().await?;
        updates.install(reopen)?;
        Ok(true)
    }
    .await;
    if let Err(message) = &result {
        state.closing.store(false, Ordering::Release);
        mcp::AgentState::start(&app);
        updates.fail(message);
    } else if result == Ok(false) {
        updates.keep_staged();
        state.closing.store(false, Ordering::Release);
    }
    result
}

fn ensure_update_workspace_ready(state: &DesktopState, label: &str) -> Result<(), String> {
    if !state
        .workspaces
        .viewers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_empty()
    {
        return Err("Close saved traffic viewer windows before installing the update.".into());
    }
    if let Some(name) = state.named.other_workbench_name(label) {
        return Err(format!(
            "Close {name} before installing. For a background workspace, choose Open in new window from its workspace actions, then close it."
        ));
    }
    if state.application.has_marker_changes() {
        return Err("Save or discard your marker changes before installing the update.".into());
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)] // Independent file, trust, and recovery observations for IPC.
struct DesktopBootstrap {
    viewer_mode: bool,
    windows: bool,
    ca_certificate_path: PathBuf,
    ca_private_key_path: PathBuf,
    ca_files_present: bool,
    ca_files_exist: bool,
    ca_key_error: Option<String>,
    ca_key_checked: bool,
    ca_status_error: Option<String>,
    owned_ca_sha256: Option<String>,
    owned_ca_trusted: bool,
    host_restore_pending: bool,
    diagnostics_path: PathBuf,
}

impl DesktopState {
    fn window_application(&self, window: &tauri::WebviewWindow) -> Result<Application, AppError> {
        self.application_for_label(window.label())
    }

    fn application_for_label(&self, label: &str) -> Result<Application, AppError> {
        self.named
            .application(label)
            .map_or_else(|| self.workspaces.application(label), Ok)
    }

    fn workspace_id_for_label(&self, label: &str) -> Option<String> {
        self.named
            .workspace_id(label)
            .or_else(|| self.workspaces.workspace_id(label))
    }

    fn related_workbench_label(&self, label: &str) -> Option<String> {
        self.named
            .window_for_workspace(&self.workspace_id_for_label(label)?)
            .ok()
            .flatten()
    }

    fn workbench_application_for_label(&self, label: &str) -> Result<Application, AppError> {
        self.named
            .application(label)
            .or_else(|| {
                self.named
                    .loaded_application(&self.workspaces.workspace_id(label)?)
            })
            .ok_or_else(|| unavailable_workbench("The owning workbench is no longer available."))
    }

    fn for_application(&self, application: Application) -> Self {
        Self {
            application,
            ..self.clone()
        }
    }

    fn with_proxy_recovery(&self, status: AppStatus) -> AppStatus {
        with_host_recovery_status(status, || self.host.recovery_pending())
    }
}

fn unavailable_workbench(message: &str) -> AppError {
    AppError {
        category: transmog_app::ErrorCategory::Unavailable,
        message: message.into(),
        retryable: true,
        exception: None,
        logs: Vec::new(),
    }
}

/// Resolve the workbench when the command starts, before it can await other work.
struct WorkspaceState {
    desktop: DesktopState,
    label: String,
}

impl WorkspaceState {
    fn resolve(desktop: &DesktopState, label: &str) -> Result<Self, AppError> {
        let application = desktop.workbench_application_for_label(label)?;
        Ok(Self {
            desktop: desktop.for_application(application),
            label: label.into(),
        })
    }

    /// Recheck commands that can start a listener after acquiring the host lock.
    fn require_open_workbench(&self) -> Result<String, AppError> {
        if self.closing.load(Ordering::Acquire) {
            return Err(unavailable_workbench("Transmog is closing for an update."));
        }
        self.named
            .workbench_id_for_action(&self.label)
            .map_err(unavailable_workbench)
    }
}

impl std::ops::Deref for WorkspaceState {
    type Target = DesktopState;

    fn deref(&self) -> &Self::Target {
        &self.desktop
    }
}

impl<'de> tauri::ipc::CommandArg<'de, tauri::Wry> for WorkspaceState {
    fn from_command(
        command: tauri::ipc::CommandItem<'de, tauri::Wry>,
    ) -> Result<Self, tauri::ipc::InvokeError> {
        let webview = command.message.webview_ref();
        let state = webview.state::<DesktopState>();
        let owner = webview
            .state::<capture_windows::CaptureWindows>()
            .owner(webview.label());
        Self::resolve(&state, owner.as_deref().unwrap_or(webview.label()))
            .map_err(tauri::ipc::InvokeError::from)
    }
}

fn is_workbench(label: &str) -> bool {
    label == "main" || label.starts_with("workspace-")
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn app_status(window: tauri::WebviewWindow, state: WorkspaceState) -> Result<AppStatus, AppError> {
    let application = state.window_application(&window)?;
    let status = application.status();
    Ok(if is_workbench(window.label()) {
        state.with_proxy_recovery(status)
    } else {
        status
    })
}

fn with_host_recovery_status(
    mut status: AppStatus,
    journal_pending: impl FnOnce() -> bool,
) -> AppStatus {
    if matches!(
        status.lifecycle,
        AppLifecycle::Stopped | AppLifecycle::Failed
    ) || status.routing_mode == Some(transmog_app::ProxyRoutingMode::Manual)
    {
        status.host_restore_pending = status.host_restore_pending || journal_pending();
    }
    status
}

#[tauri::command]
fn buffer_status(
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Option<transmog_app::BufferStatus>, AppError> {
    Ok(state
        .window_application(&window)?
        .body_store()
        .map(transmog_app::BodyStore::buffer_status))
}

#[tauri::command]
fn product_state(
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<ProductState, AppError> {
    let application = state.window_application(&window)?;
    Ok(application.product_state())
}

#[tauri::command]
fn client_certificate_status(
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::ClientCertificateStatus, AppError> {
    state.window_application(&window)?;
    let caller = (!is_workbench(window.label())).then(|| format!("composer:{}", window.label()));
    Ok(state
        .application
        .client_certificates()
        .expect("desktop certificate controller")
        .status(caller.as_deref()))
}

#[tauri::command]
fn client_certificate_request(
    id: String,
    state: WorkspaceState,
) -> Result<transmog_app::ClientCertificateRequestDetail, AppError> {
    state
        .application
        .client_certificates()
        .expect("desktop certificate controller")
        .request(&id)
}

#[tauri::command]
async fn client_certificate_identities(
    state: WorkspaceState,
) -> Result<Vec<transmog_app::ClientCertificateIdentity>, AppError> {
    state
        .application
        .client_certificates()
        .expect("desktop certificate controller")
        .identities()
        .await
}

#[tauri::command]
fn decide_client_certificate(
    id: String,
    decision: transmog_app::ClientCertificateDecision,
    state: WorkspaceState,
) -> Result<transmog_app::ClientCertificateStatus, AppError> {
    let manager = state
        .application
        .client_certificates()
        .expect("desktop certificate controller");
    manager.answer(&id, decision)?;
    Ok(manager.status(None))
}

#[tauri::command]
fn save_client_certificate_policy(
    policy: transmog_app::ClientCertificatePolicy,
    state: WorkspaceState,
) -> Result<transmog_app::ClientCertificatePolicy, AppError> {
    state.application.save_client_certificate_policy(policy)
}

#[cfg(feature = "desktop-test-fixtures")]
#[tauri::command]
fn certificate_test_info(
    state: WorkspaceState,
) -> Result<crate::certificate_test_fixture::Info, String> {
    let mut info = state
        .certificate_test_fixture
        .as_ref()
        .ok_or("Certificate acceptance fixture is not enabled")?
        .info
        .clone();
    info.authorization_generation =
        transmog_tls::client_authentication::ClientAuthenticationResolver::generation(
            state
                .application
                .client_certificates()
                .expect("desktop certificate controller")
                .resolver()
                .as_ref(),
        )
        .to_string();
    Ok(info)
}
#[cfg(feature = "desktop-test-fixtures")]
#[tauri::command]
async fn delete_certificate_test_key(state: WorkspaceState) -> Result<(), String> {
    let fixture = state
        .certificate_test_fixture
        .clone()
        .ok_or("Certificate acceptance fixture is not enabled")?;
    tokio::task::spawn_blocking(move || fixture.delete_key())
        .await
        .map_err(|_| "Owned certificate fixture deletion failed".to_owned())
}

#[cfg(feature = "desktop-test-fixtures")]
#[tauri::command]
fn close_certificate_test_main(app: tauri::AppHandle, state: WorkspaceState) -> Result<(), String> {
    if state.certificate_test_fixture.is_none() {
        return Err("Certificate acceptance fixture is not enabled".into());
    }
    app.get_webview_window(&state.label)
        .ok_or("Owned main window is unavailable")?
        .close()
        .map_err(|_| "Owned main window could not close".into())
}

#[cfg(feature = "desktop-test-fixtures")]
#[tauri::command]
fn close_certificate_test_viewer(
    label: String,
    app: tauri::AppHandle,
    state: WorkspaceState,
) -> Result<(), String> {
    if state.certificate_test_fixture.is_none()
        || !state
            .workspaces
            .viewers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&label)
    {
        return Err("Owned certificate acceptance viewer is unavailable".into());
    }
    app.get_webview_window(&label)
        .ok_or("Owned viewer is unavailable")?
        .destroy()
        .map_err(|_| "Owned viewer could not close".into())
}

#[tauri::command]
async fn save_network_profiles(
    expected_revision: u64,
    profiles: Vec<transmog_app::NetworkProfileSnapshot>,
    use_profile: Option<String>,
    state: WorkspaceState,
) -> Result<transmog_app::NetworkProfiles, AppError> {
    let _operation = state.certificate_operation.lock().await;
    let workspace_id = state.require_open_workbench()?;
    let next = state.application.preview_network_profiles(
        expected_revision,
        profiles.clone(),
        use_profile.as_deref(),
    )?;
    let viewer_updates = if next.active_profile
        == state
            .application
            .product_state()
            .preferences
            .network_profiles
            .active_profile
    {
        Vec::new()
    } else {
        state
            .workspaces
            .prepare_network_profile(&workspace_id, next.active_profile)?
    };
    let saved = state
        .application
        .save_network_profiles(expected_revision, profiles, use_profile)
        .await?;
    for update in viewer_updates {
        update();
    }
    Ok(saved)
}

#[tauri::command]
async fn save_product_state(
    mut product_state: ProductState,
    section: Option<ProductSettingsSection>,
    expected_process_inspection: Option<transmog_app::ProcessInspectionPolicy>,
    expected_decrypt_https: Option<bool>,
    preserve_proxy_routing: Option<bool>,
    state: WorkspaceState,
) -> Result<ProductState, AppError> {
    let _certificate_operation = state.certificate_operation.lock().await;
    let application = state.application.clone();
    if section.is_none() && preserve_proxy_routing == Some(true) {
        product_state.preferences.configure_system_proxy = application
            .product_state()
            .preferences
            .configure_system_proxy;
    }
    let certificate_request = ProxyStartRequest {
        ca_certificate_path: state.ca_certificate_path.clone(),
        ca_private_key_path: state.ca_private_key_path.clone(),
        ..Default::default()
    };
    let ownership = state.owned_certificate.clone();
    tauri::async_runtime::spawn_blocking(move || {
        application.save_product_settings_in_section(
            section,
            product_state,
            expected_process_inspection.as_ref(),
            expected_decrypt_https,
            &certificate_request,
            |sha256, configure_system_proxy, request| {
                validate_recorded_ca(sha256, &required_ca_thumbprint(&ownership)?)?;
                validate_proxy_trust(sha256, configure_system_proxy)?;
                transmog_app::protect_ca_private_key(
                    &request.ca_certificate_path,
                    &request.ca_private_key_path,
                )
                .map_err(|error| error.to_string())
            },
        )
    })
    .await
    .map_err(|_| AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::Internal,
        message: "Settings save could not be completed. Try saving again.".into(),
        retryable: true,
    })?
}

#[tauri::command]
async fn save_proxy_routing(
    configure_system_proxy: bool,
    state: WorkspaceState,
) -> Result<(), AppError> {
    let _operation = state.certificate_operation.lock().await;
    state.application.save_proxy_routing(configure_system_proxy)
}

#[tauri::command]
async fn list_running_processes() -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(transmog_client_identity::running_process_names)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("Running processes are unavailable: {error}"))
}

#[tauri::command]
fn save_workspace_preferences(
    preferences: WorkspacePreferences,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<WorkspacePreferences, AppError> {
    let application = state.window_application(&window)?;
    application.save_workspace_preferences(preferences)
}

#[tauri::command]
fn update_response_set_guide(
    action: transmog_app::ResponseSetGuideAction,
    state: WorkspaceState,
) -> Result<transmog_app::ResponseSetGuideUpdate, AppError> {
    state.application.update_response_set_guide(action)
}

#[tauri::command]
fn desktop_bootstrap(
    inspect_ca_key: Option<bool>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<DesktopBootstrap, String> {
    let decrypt_https = state.application.product_state().preferences.decrypt_https;
    let inspect_key = inspect_ca_key.unwrap_or(decrypt_https);
    let certificate = bootstrap_certificate_state(
        &state.owned_certificate,
        decrypt_https || inspect_ca_key == Some(true),
        |sha256| {
            managed_ca_key_error(
                &state.ca_certificate_path,
                &state.ca_private_key_path,
                inspect_key,
                sha256,
            )
        },
        |sha256| {
            CurrentUserCertificateStore
                .contains(sha256)
                .map_err(|error| error.to_string())
        },
    )?;
    if let Some(error) = &certificate.error {
        state.application.record_diagnostic(
            DiagnosticLevel::Warning,
            "certificate",
            "certificate-status-unavailable",
            error,
        );
    }
    Ok(DesktopBootstrap {
        viewer_mode: !is_workbench(window.label()),
        windows: true,
        ca_certificate_path: state.ca_certificate_path.clone(),
        ca_private_key_path: state.ca_private_key_path.clone(),
        ca_files_present: state.ca_certificate_path.is_file()
            && state.ca_private_key_path.is_file(),
        ca_files_exist: state.ca_certificate_path.exists() || state.ca_private_key_path.exists(),
        ca_key_error: certificate.material_error,
        ca_key_checked: inspect_key
            && state.ca_certificate_path.is_file()
            && state.ca_private_key_path.is_file(),
        ca_status_error: certificate.error,
        owned_ca_sha256: certificate.sha256,
        owned_ca_trusted: certificate.trusted,
        host_restore_pending: is_workbench(window.label())
            && state
                .with_proxy_recovery(state.application.status())
                .host_restore_pending,
        diagnostics_path: state.diagnostics_path.clone(),
    })
}

struct BootstrapCertificateState {
    sha256: Option<String>,
    trusted: bool,
    error: Option<String>,
    material_error: Option<String>,
}

fn bootstrap_certificate_state(
    ownership: &OwnedCertificateRegistry,
    require_ownership: bool,
    inspect_material: impl FnOnce(Option<&str>) -> Option<String>,
    trust: impl FnOnce(&str) -> Result<bool, String>,
) -> Result<BootstrapCertificateState, String> {
    let sha256 = match ownership.owned_thumbprint() {
        Ok(thumbprint) => thumbprint,
        Err(error) if !require_ownership => {
            return Ok(BootstrapCertificateState {
                sha256: None,
                trusted: false,
                error: Some(error.to_string()),
                material_error: None,
            });
        }
        Err(error) => return Err(error.to_string()),
    };
    let material_error = inspect_material(sha256.as_deref());
    // A failed material check takes precedence over the recorded root's trust status.
    let verified_sha256 = sha256.as_deref().filter(|_| material_error.is_none());
    let (trusted, error) = match verified_sha256.map(trust).transpose() {
        Ok(trusted) => (trusted.unwrap_or(false), None),
        Err(error) => (false, Some(error)),
    };
    Ok(BootstrapCertificateState {
        sha256,
        trusted,
        error,
        material_error,
    })
}

#[tauri::command]
fn record_frontend_diagnostic(code: String, message: String, state: WorkspaceState) {
    let code = if code.len() <= 64
        && !code.is_empty()
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        code
    } else {
        "invalid-frontend-code".to_owned()
    };
    state
        .application
        .record_diagnostic(DiagnosticLevel::Error, "desktop-webview", &code, &message);
}

#[tauri::command]
fn automation_status(
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<AutomationStatus, AppError> {
    Ok(state.window_application(&window)?.automation_status())
}

#[tauri::command]
fn change_response_transform(
    generation: u64,
    change: transmog_app::HeaderRuleChange,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<AutomationStatus, AppError> {
    validate_review_change(&window, &state, &change)?;
    state
        .window_application(&window)?
        .change_response_transform(generation, change)
}
#[tauri::command]
fn test_response_transform(
    input: transmog_app::TextTransformTestInput,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::TextTransformTest, AppError> {
    state
        .window_application(&window)?
        .test_response_transform(&input)
}

#[tauri::command]
fn change_header_rule(
    generation: u64,
    change: transmog_app::HeaderRuleChange,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<AutomationStatus, AppError> {
    validate_review_change(&window, &state, &change)?;
    state
        .window_application(&window)?
        .change_header_rule(generation, change)
}

#[tauri::command]
fn test_header_rule(
    input: transmog_app::HeaderRuleTestInput,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::HeaderRuleTest, AppError> {
    state.window_application(&window)?.test_header_rule(&input)
}

fn validate_review_change(
    window: &tauri::WebviewWindow,
    state: &DesktopState,
    change: &transmog_app::HeaderRuleChange,
) -> Result<(), AppError> {
    if state.workspaces.review(window.label()).is_some()
        && matches!(change,transmog_app::HeaderRuleChange::Save{rule,..}|transmog_app::HeaderRuleChange::Restore{rule} if rule.enabled)
    {
        return Err(AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::InvalidInput,
            message:
                "Private drafts stay disabled. Publish the saved rule to use it in live traffic."
                    .into(),
            retryable: false,
        });
    }
    Ok(())
}

#[tauri::command]
fn change_response_set(
    generation: u64,
    change: transmog_app::ResponseSetChange,
    state: WorkspaceState,
) -> Result<AutomationStatus, AppError> {
    state.application.change_response_set(generation, change)
}

#[tauri::command]
fn response_set_overlaps(
    id: String,
    revision: u64,
    state: WorkspaceState,
) -> Result<Vec<String>, AppError> {
    state.application.response_set_overlaps(&id, revision)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClearTrafficResult {
    #[serde(flatten)]
    cleared: transmog_app::TrafficClearResult,
    cleared_count: usize,
    retention_error: Option<String>,
}

#[tauri::command]
async fn clear_traffic(
    superseded_undo: Option<Vec<String>>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<ClearTrafficResult, AppError> {
    let app = state.window_application(&window)?;
    let mut cleared = app
        .clear_traffic_replacing_undo(superseded_undo.as_deref().unwrap_or_default())
        .await?;
    window
        .state::<capture_windows::CaptureWindows>()
        .cleared(window.label(), &app, &cleared);
    let cleared_count = cleared.ids.len();
    // Irreversible clears need no per-entry undo history. A large list of IDs
    // can exceed the WebView's JSON string length after the clear commits.
    if !cleared.undoable && cleared_count > 65_536 {
        cleared.ids = Vec::new();
    }
    let retention_error = state
        .named
        .checkpoint_after_clear(window.label(), &app)
        .await
        .err();
    Ok(ClearTrafficResult {
        cleared,
        cleared_count,
        retention_error,
    })
}

#[tauri::command]
async fn remove_traffic_entries(
    ids: Vec<String>,
    restore: bool,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<String>, AppError> {
    let app = state.window_application(&window)?;
    let changed = app.remove_traffic_entries(&ids, restore).await?;
    window
        .state::<capture_windows::CaptureWindows>()
        .request_links_changed(window.label(), &app, &changed);
    Ok(changed)
}

#[tauri::command]
async fn undo_traffic_removal(
    ids: Vec<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::TrafficRemovalResult, AppError> {
    let app = state.window_application(&window)?;
    let result = app.undo_traffic_removal(&ids).await?;
    window
        .state::<capture_windows::CaptureWindows>()
        .changed(window.label(), &result, || {
            app.affected_capture_ids(&result.ids)
        });
    Ok(result)
}

#[tauri::command]
async fn redo_traffic_clear(
    ids: Vec<String>,
    timed: bool,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::TrafficRemovalResult, AppError> {
    let app = state.window_application(&window)?;
    let result = app.redo_traffic_clear_with_sources(&ids, timed).await?;
    window
        .state::<capture_windows::CaptureWindows>()
        .changed(window.label(), &result, || {
            app.affected_capture_ids(&result.ids)
        });
    Ok(result)
}

#[tauri::command]
async fn remove_unselected_traffic_entries(
    ids: Vec<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<String>, AppError> {
    let app = state.window_application(&window)?;
    let changed = app.remove_unselected_traffic_entries(&ids).await?;
    window
        .state::<capture_windows::CaptureWindows>()
        .request_links_changed(window.label(), &app, &changed);
    Ok(changed)
}

#[tauri::command]
async fn cancel_requests(
    ids: Vec<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<String>, AppError> {
    state
        .window_application(&window)?
        .cancel_requests(&ids)
        .await
}

#[tauri::command]
async fn search_traffic(
    request: transmog_app::TrafficSearchRequest,
    on_progress: Channel<transmog_app::TrafficSearchProgress>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::TrafficSearchResult, AppError> {
    let application = state.window_application(&window)?;
    let cancel = application.clone();
    let last_progress = std::sync::Mutex::new(None);
    application
        .search_traffic(
            request,
            Arc::new(move |progress| {
                if !progress_due(
                    &last_progress,
                    progress.completed as u64,
                    progress.total as u64,
                ) {
                    return;
                }
                let operation = progress.operation_id.clone();
                if on_progress.send(progress).is_err() {
                    cancel.cancel_traffic_search(&operation);
                }
            }),
        )
        .await
}

#[tauri::command]
async fn traffic_search_entry(
    search_id: String,
    id: String,
    offset: Option<usize>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::TrafficSearchEntry, AppError> {
    state
        .window_application(&window)?
        .traffic_search_entry_page(&search_id, &id, offset.unwrap_or_default())
        .await
}

#[tauri::command]
async fn matching_traffic_ids(
    query: SessionQueryInput,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<String>, AppError> {
    let application = state.window_application(&window)?;
    tauri::async_runtime::spawn_blocking(move || application.matching_traffic_ids(&query))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Internal,
            message: "Traffic matching worker failed".into(),
            retryable: true,
        })?
}

#[tauri::command]
fn cancel_traffic_search(
    operation_id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<(), AppError> {
    state
        .window_application(&window)?
        .cancel_traffic_search(&operation_id);
    Ok(())
}

#[tauri::command]
fn set_autoresponses_enabled(
    enabled: bool,
    generation: u64,
    state: WorkspaceState,
) -> Result<AutomationStatus, AppError> {
    state
        .application
        .set_autoresponses_enabled(enabled, generation)
}

#[tauri::command]
fn test_autoresponse_match(
    input: AutoResponseTestInput,
    state: WorkspaceState,
) -> Result<AutoResponseTestResult, AppError> {
    state.application.test_autoresponse_match(&input)
}

#[tauri::command]
fn validate_automation(
    document: AutomationRuleSet,
    state: WorkspaceState,
) -> Result<AutomationCandidate, AppError> {
    state.application.validate_automation(document)
}

#[tauri::command]
fn activate_automation(
    candidate_id: String,
    state: WorkspaceState,
) -> Result<AutomationStatus, AppError> {
    state.application.activate_automation(&candidate_id)
}

#[tauri::command]
fn script_status(state: WorkspaceState) -> ScriptStatus {
    state.application.script_status()
}

/// Authored exception details are serialized only on local authoring commands.
#[derive(serde::Serialize)]
pub(super) struct ScriptCommandError {
    #[serde(flatten)]
    error: AppError,
    #[serde(skip_serializing_if = "Option::is_none")]
    exception: Option<Box<transmog_app::ExceptionDiagnostic>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    logs: Vec<transmog_app::LogRun>,
}

impl From<AppError> for ScriptCommandError {
    fn from(mut error: AppError) -> Self {
        let exception = error.exception.take();
        let logs = std::mem::take(&mut error.logs);
        Self {
            error,
            exception,
            logs,
        }
    }
}

#[tauri::command]
fn script_help(state: WorkspaceState) -> serde_json::Value {
    state.application.script_help()
}

#[tauri::command]
fn script_declarations(state: WorkspaceState) -> String {
    state.application.script_declarations().to_owned()
}

#[tauri::command]
fn save_script(
    draft: ScriptDraft,
    expected_generation: Option<u64>,
    state: WorkspaceState,
) -> Result<ScriptStatus, AppError> {
    state
        .application
        .save_script_checked(draft, expected_generation)
}

#[tauri::command]
fn validate_script(
    draft: ScriptDraft,
    expected_generation: Option<u64>,
    state: WorkspaceState,
) -> Result<ScriptCandidate, AppError> {
    state
        .application
        .validate_script_checked(draft, expected_generation)
}

#[tauri::command]
async fn test_script(
    candidate_id: String,
    invocation: ScriptInvocation,
    state: WorkspaceState,
) -> Result<ScriptResult, ScriptCommandError> {
    state
        .application
        .test_script(&candidate_id, invocation)
        .await
        .map_err(ScriptCommandError::from)
}

#[tauri::command]
fn activate_script(
    candidate_id: String,
    state: WorkspaceState,
) -> Result<ScriptStatus, ScriptCommandError> {
    state
        .application
        .activate_script(&candidate_id)
        .map_err(ScriptCommandError::from)
}

#[tauri::command]
async fn test_script_scenario(
    candidate_id: String,
    scenario: transmog_app::ScriptScenario,
    state: WorkspaceState,
) -> Result<transmog_app::ScriptScenarioResult, ScriptCommandError> {
    state
        .application
        .test_script_scenario(&candidate_id, scenario)
        .await
        .map_err(ScriptCommandError::from)
}

#[tauri::command]
fn disable_script(script_id: String, state: WorkspaceState) -> Result<ScriptStatus, AppError> {
    state.application.disable_script(&script_id)
}

#[tauri::command]
fn resume_script(
    script_id: String,
    expected_generation: u64,
    state: WorkspaceState,
) -> Result<ScriptStatus, ScriptCommandError> {
    state
        .application
        .resume_script(&script_id, expected_generation)
        .map_err(ScriptCommandError::from)
}

#[tauri::command]
fn script_runtime_status(state: WorkspaceState) -> Vec<transmog_app::ScriptRuntimeStatus> {
    state.application.script_runtime_status()
}

/// Explicit local read of an immutable source already registered by a supervisor.
#[tauri::command]
fn script_source(
    artifact: String,
    source: String,
    line: u32,
    column: u32,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::ScriptSourcePage, AppError> {
    state
        .window_application(&window)?
        .script_source(&artifact, &source, line, column)
}

#[tauri::command]
async fn debug_next_script_exchange(
    request: transmog_app::DebugLiveRequest,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::DebugSessionInfo, AppError> {
    state
        .window_application(&window)?
        .debug_next_script_exchange(window.label(), &request)
}
#[tauri::command]
async fn start_debug_test(
    request: transmog_app::DebugTestRequest,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::DebugSessionInfo, AppError> {
    let _ = state;
    debugger_workspace::ensure_ready(&window)
        .await
        .map_err(debugger_workspace::opening_error)?
        .debug_workspace_test(request)
}
#[tauri::command]
fn debug_session(
    session: String,
    after: u64,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::DebugSessionView, AppError> {
    state
        .window_application(&window)?
        .debug_session(window.label(), &session, after)
}
#[tauri::command]
fn debug_command(
    session: String,
    action: transmog_app::DebugAction,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<u64, AppError> {
    state
        .window_application(&window)?
        .debug_command(window.label(), &session, action)
}
#[tauri::command]
fn close_debug_session(
    session: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<(), AppError> {
    state
        .window_application(&window)?
        .close_debug_session(window.label(), &session)
}

#[tauri::command]
async fn retry_script(
    script_id: String,
    expected_generation: u64,
    state: WorkspaceState,
) -> Result<ScriptStatus, ScriptCommandError> {
    let application = state.application.clone();
    tokio::task::spawn_blocking(move || application.retry_script(&script_id, expected_generation))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Unavailable,
            message: "Script retry could not complete. Your draft is preserved.".into(),
            retryable: true,
        })?
        .map_err(ScriptCommandError::from)
}

#[tauri::command]
fn response_assets(state: WorkspaceState) -> Vec<ResponseAsset> {
    state.application.response_assets()
}

#[tauri::command]
async fn inspect_response_asset(
    reference: String,
    state: WorkspaceState,
) -> Result<ResponseAssetInspection, AppError> {
    state.application.inspect_response_asset(&reference).await
}

#[tauri::command]
fn autoresponse_source_headers(
    id: String,
    state: WorkspaceState,
) -> Result<transmog_app::ResponseAssetHeaders, AppError> {
    state.application.autoresponse_source_headers(&id)
}

#[tauri::command]
async fn edit_response_asset(
    input: ResponseAssetEdit,
    state: WorkspaceState,
) -> Result<ResponseAsset, AppError> {
    state.application.edit_response_asset(input).await
}

#[tauri::command]
async fn create_autoresponse_batch(
    input: AutoResponseBatchInput,
    state: WorkspaceState,
) -> Result<AutoResponseBatchResult, AppError> {
    state.application.create_autoresponse_batch(input).await
}

#[tauri::command]
async fn query_response_set_intake_traffic(
    input: transmog_app::ResponseSetIntakeTrafficQuery,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::ResponseSetIntakeTrafficPage, AppError> {
    let application = state.window_application(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        application.query_response_set_intake_traffic(input)
    })
    .await
    .map_err(|_| AppError {
        category: transmog_app::ErrorCategory::Internal,
        message: "Response picker query failed".into(),
        retryable: true,
        exception: None,
        logs: Vec::new(),
    })?
}

#[tauri::command]
fn review_response_set_intake(
    input: transmog_app::ResponseSetIntakeInput,
    state: WorkspaceState,
) -> Result<transmog_app::ResponseSetIntakeReview, AppError> {
    state.application.review_response_set_intake(&input)
}

#[tauri::command]
async fn collect_response_set(
    input: transmog_app::ResponseSetIntakeInput,
    state: WorkspaceState,
) -> Result<transmog_app::ResponseSetIntakeResult, AppError> {
    state.application.collect_response_set(input).await
}

#[tauri::command]
async fn pick_response_body() -> Option<String> {
    rfd::AsyncFileDialog::new()
        .set_title("Serve response body from file")
        .pick_file()
        .await
        .map(|file| file.path().to_string_lossy().into_owned())
}

#[tauri::command]
async fn response_body_file_info(
    path: String,
    reference: Option<String>,
    state: WorkspaceState,
) -> Result<transmog_app::ResponseBodyFileInfo, AppError> {
    let application = state.application.clone();
    tokio::task::spawn_blocking(move || {
        application.response_body_file_info(std::path::Path::new(&path), reference.as_deref())
    })
    .await
    .map_err(|_| AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::Unavailable,
        message: "Response file check could not complete".into(),
        retryable: true,
    })?
}

#[tauri::command]
fn create_response_asset(
    input: AuthoredResponseAsset,
    state: WorkspaceState,
) -> Result<ResponseAsset, AppError> {
    state.application.create_response_asset(input)
}

#[tauri::command]
async fn import_response_asset(
    input: ImportResponseAsset,
    state: WorkspaceState,
) -> Result<ResponseAsset, AppError> {
    let application = state.application.clone();
    tokio::task::spawn_blocking(move || application.import_response_asset(input))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Unavailable,
            message: "Response file import could not complete".into(),
            retryable: true,
        })?
}

#[tauri::command]
async fn create_response_asset_from_session(
    input: SessionResponseAsset,
    state: WorkspaceState,
) -> Result<ResponseAsset, AppError> {
    state
        .application
        .create_response_asset_from_session(input)
        .await
}

#[tauri::command]
fn diagnostics_report(state: WorkspaceState) -> DiagnosticsReport {
    state.application.diagnostics(runtime_diagnostics())
}

#[tauri::command]
async fn create_support_bundle(
    destination: PathBuf,
    include_recent_paths: bool,
    state: WorkspaceState,
) -> Result<SupportBundleResult, AppError> {
    state
        .application
        .create_support_bundle(SupportBundleRequest {
            destination,
            runtime: runtime_diagnostics(),
            include_recent_paths,
        })
        .await
}

#[tauri::command]
async fn prepare_update_handoff(
    state: WorkspaceState,
    agents: State<'_, mcp::AgentState>,
) -> Result<AppStatus, String> {
    let _workspace_operation = state.named.opening.lock().await;
    agents.shutdown().await.map_err(|error| error.to_string())?;
    let _lifecycle = state.certificate_operation.lock().await;
    let applications = state.named.applications();
    for application in &applications {
        application
            .stop_proxy_now()
            .await
            .map_err(|error| error.to_string())?;
    }
    state.named.flush_retained_traffic(None).await?;
    for application in applications {
        application.disable_breakpoints().await;
    }
    Ok(state.with_proxy_recovery(state.application.status()))
}

#[tauri::command]
async fn stop_application(state: WorkspaceState) -> Result<AppStatus, AppError> {
    let status = state.application.stop_proxy().await?;
    Ok(state.with_proxy_recovery(status))
}

#[tauri::command]
async fn resume_application(state: WorkspaceState) -> Result<AppStatus, AppError> {
    let _operation = state.certificate_operation.lock().await;
    state.require_open_workbench()?;
    breakpoint_rules::restore_rules(&state.application);
    let status = state.application.resume_proxy().await?;
    Ok(state.with_proxy_recovery(status))
}

#[tauri::command]
async fn use_workspace_system_proxy(
    expected_owner: Option<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<AppStatus, String> {
    let _operation = state.certificate_operation.lock().await;
    let target = state
        .require_open_workbench()
        .map_err(|error| error.message)?;
    let (prior_id, prior) = state.named.system_owner().unzip();
    if prior_id.as_deref() == Some(&target) {
        return Ok(state.application.status());
    }
    if prior_id != expected_owner {
        return Err("Windows proxy ownership changed. Reopen routing and try again.".into());
    }
    let status = state.application.status();
    if status.https_decryption == Some(true) {
        validate_proxy_start(
            &state,
            &ProxyStartRequest {
                ca_certificate_path: state.ca_certificate_path.clone(),
                ca_private_key_path: state.ca_private_key_path.clone(),
                ..ProxyStartRequest::default()
            },
            true,
            true,
        )?;
    }
    let host = Arc::clone(&state.host) as Arc<dyn transmog_session::HostIntegration>;
    state
        .application
        .session_service()
        .claim_running_host(
            prior.map(|app| app.session_service().clone()),
            transmog_session::HostIntegrationPlan { integration: host },
        )
        .await
        .map_err(|error| error.to_string())?;
    let _ = window.app_handle().emit("workspace-routing-changed", ());
    Ok(state.application.status())
}

#[tauri::command]
async fn start_proxy(
    request: ProxyStartRequest,
    state: WorkspaceState,
) -> Result<AppStatus, String> {
    let _certificate_operation = state.certificate_operation.lock().await;
    state
        .require_open_workbench()
        .map_err(|error| error.message)?;
    breakpoint_rules::restore_rules(&state.application);
    start_proxy_locked(request, &state).await
}

#[tauri::command]
async fn start_https_tunnels(
    request: ProxyStartRequest,
    state: WorkspaceState,
) -> Result<AppStatus, String> {
    let _certificate_operation = state.certificate_operation.lock().await;
    state
        .require_open_workbench()
        .map_err(|error| error.message)?;
    if !matches!(
        state.application.status().lifecycle,
        transmog_app::AppLifecycle::Stopped | transmog_app::AppLifecycle::Failed
    ) {
        return Err(
            "Wait for the current proxy run to finish before starting with HTTPS tunnels."
                .to_owned(),
        );
    }
    breakpoint_rules::restore_rules(&state.application);
    start_proxy_locked_with_mode(request, &state, true).await
}

async fn start_proxy_locked(
    request: ProxyStartRequest,
    state: &DesktopState,
) -> Result<AppStatus, String> {
    if matches!(
        validate_proxy_start_lifecycle(state)?,
        AppLifecycle::Draining | AppLifecycle::Stopping
    ) {
        // The current listener already owns its routing and certificate.
        let status = state
            .application
            .resume_proxy()
            .await
            .map_err(|error| error.to_string())?;
        if status.lifecycle == AppLifecycle::Running {
            return Ok(state.with_proxy_recovery(status));
        }
    }
    start_proxy_locked_with_mode(request, state, false).await
}

async fn start_proxy_locked_with_mode(
    mut request: ProxyStartRequest,
    state: &DesktopState,
    tunnels_only: bool,
) -> Result<AppStatus, String> {
    let preferences = state.application.product_state().preferences;
    request.listen = std::net::SocketAddr::from((
        if preferences.allow_remote_clients {
            [0, 0, 0, 0]
        } else {
            [127, 0, 0, 1]
        },
        preferences.proxy_port.unwrap_or(0),
    ));
    request.allow_remote_clients = preferences.allow_remote_clients;
    let configure_system_proxy = preferences.configure_system_proxy;
    let expected_ca = validate_proxy_start(
        state,
        &request,
        configure_system_proxy,
        !tunnels_only && preferences.decrypt_https,
    )?;
    state.application.record_diagnostic(
        DiagnosticLevel::Info,
        "desktop",
        "proxy-start-requested",
        if configure_system_proxy {
            "proxy start requested with current-user Windows proxy integration"
        } else {
            "proxy start requested with manual client routing"
        },
    );
    let host = configure_system_proxy
        .then(|| Arc::clone(&state.host) as Arc<dyn transmog_session::HostIntegration>);
    if configure_system_proxy
        && state.application.status().routing_mode.is_none()
        && state.host.recovery_pending()
    {
        let recovery = Arc::clone(&state.host);
        tauri::async_runtime::spawn_blocking(move || recovery.recover_pending())
            .await
            .map_err(|_| "Windows proxy recovery could not complete.".to_owned())?
            .map_err(|error| error.to_string())?;
    }
    let status = if tunnels_only {
        state.application.start_https_tunnels(request, host).await
    } else if let Some(expected_ca) = expected_ca {
        state
            .application
            .start_proxy_with_expected_ca(request, host, &expected_ca)
            .await
    } else {
        state.application.start_proxy(request, host).await
    }
    .map_err(|error| error.to_string())?;
    Ok(state.with_proxy_recovery(status))
}

fn validate_proxy_start_lifecycle(state: &DesktopState) -> Result<AppLifecycle, String> {
    if state.closing.load(Ordering::Acquire) {
        return Err("Transmog is closing for an update.".to_owned());
    }
    let status = state.application.status();
    if status.host_restore_pending {
        return Err(
            "Restore the journaled Windows proxy settings before starting a new proxy run."
                .to_owned(),
        );
    }
    Ok(status.lifecycle)
}

fn validate_proxy_start(
    state: &DesktopState,
    request: &ProxyStartRequest,
    configure_system_proxy: bool,
    decrypt_https: bool,
) -> Result<Option<String>, String> {
    validate_proxy_start_lifecycle(state)?;
    if !decrypt_https {
        return Ok(None);
    }
    if !state.ca_certificate_path.is_file() || !state.ca_private_key_path.is_file() {
        return Err(
            "Set up the Transmog interception certificate before starting the proxy.".to_owned(),
        );
    }
    let sha256 = required_ca_thumbprint(&state.owned_certificate)?;
    validate_recorded_ca_file(&state.ca_certificate_path, &sha256)?;
    transmog_app::protect_ca_private_key(&state.ca_certificate_path, &state.ca_private_key_path)
        .map_err(|error| error.to_string())?;
    if request.ca_certificate_path != state.ca_certificate_path {
        validate_recorded_ca_file(&request.ca_certificate_path, &sha256)?;
    }
    if request.ca_certificate_path != state.ca_certificate_path
        || request.ca_private_key_path != state.ca_private_key_path
    {
        transmog_app::protect_ca_private_key(
            &request.ca_certificate_path,
            &request.ca_private_key_path,
        )
        .map_err(|error| error.to_string())?;
    }
    validate_proxy_trust(&sha256, configure_system_proxy)?;
    Ok(Some(sha256))
}

fn required_ca_thumbprint(ownership: &OwnedCertificateRegistry) -> Result<String, String> {
    ownership
        .owned_thumbprint()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            "Set up the Transmog interception certificate in Settings → Connection.".to_owned()
        })
}

fn validate_recorded_ca_file(path: &std::path::Path, expected: &str) -> Result<(), String> {
    let actual = transmog_app::interception_certificate_thumbprint(path)
        .map_err(|error| error.to_string())?;
    validate_recorded_ca(&actual, expected)
}

fn validate_recorded_ca(actual: &str, expected: &str) -> Result<(), String> {
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(
            "The interception certificate does not match the recorded Transmog certificate."
                .to_owned(),
        )
    }
}

fn validate_proxy_trust(sha256: &str, configure_system_proxy: bool) -> Result<(), String> {
    if configure_system_proxy
        && !CurrentUserCertificateStore
            .contains(sha256)
            .map_err(|error| error.to_string())?
    {
        return Err(
            "Trust the Transmog interception certificate to inspect HTTPS traffic.".to_owned(),
        );
    }
    Ok(())
}

fn managed_ca_key_error(
    certificate_path: &std::path::Path,
    key_path: &std::path::Path,
    inspect_key: bool,
    expected: Option<&str>,
) -> Option<String> {
    if inspect_key
        && certificate_path.is_file()
        && key_path.is_file()
        && let Err(error) = transmog_app::validate_ca_private_key(certificate_path, key_path)
    {
        return Some(error.to_string());
    }
    expected
        .filter(|_| certificate_path.is_file())
        .and_then(|expected| validate_recorded_ca_file(certificate_path, expected).err())
}

fn protect_managed_ca_key(
    certificate_path: &std::path::Path,
    key_path: &std::path::Path,
    decrypt_https: bool,
) -> Result<(), AppError> {
    if decrypt_https && key_path.is_file() {
        transmog_app::protect_ca_private_key(certificate_path, key_path)?;
    }
    Ok(())
}

#[tauri::command]
async fn retry_host_restore(state: WorkspaceState) -> Result<AppStatus, AppError> {
    let status = state.application.retry_host_restore().await?;
    Ok(state.with_proxy_recovery(status))
}

#[tauri::command]
async fn recover_windows_proxy(state: WorkspaceState) -> Result<bool, String> {
    let _operation = state.certificate_operation.lock().await;
    let host = Arc::clone(&state.host);
    let application = state.application.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // A failed stop retains its token and lease. Retry through the service
        // that owns it rather than competing for that lease as crash recovery.
        if application.status().host_restore_pending {
            tauri::async_runtime::block_on(application.retry_host_restore())
                .map(|_| true)
                .map_err(|error| error.to_string())
        } else {
            host.recover_pending().map_err(|error| error.to_string())
        }
    })
    .await
    .map_err(|_| "Windows proxy recovery could not complete.".to_owned())?
}

#[tauri::command]
fn certificate_is_trusted(sha256: String) -> Result<bool, String> {
    CurrentUserCertificateStore
        .contains(&sha256)
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn install_certificate(path: PathBuf, sha256: String, state: WorkspaceState) -> Result<(), String> {
    let _certificate_operation = state
        .certificate_operation
        .try_lock()
        .map_err(|_| "Another certificate or proxy operation is in progress.".to_owned())?;
    state.application.record_diagnostic(
        DiagnosticLevel::Info,
        "certificate",
        "trust-requested",
        "current-user interception CA trust requested",
    );
    let newly_claimed = match state.owned_certificate.claim(&sha256) {
        Ok(newly_claimed) => newly_claimed,
        Err(error) => {
            let message = error.to_string();
            state.application.record_diagnostic(
                DiagnosticLevel::Error,
                "certificate",
                "ownership-claim-failed",
                &message,
            );
            return Err(message);
        }
    };
    if let Err(error) = CurrentUserCertificateStore.install(&path, &sha256) {
        if newly_claimed {
            let _ = state.owned_certificate.clear(&sha256);
        }
        let message = error.to_string();
        state.application.record_diagnostic(
            DiagnosticLevel::Error,
            "certificate",
            "trust-failed",
            &message,
        );
        return Err(message);
    }
    state.application.record_diagnostic(
        DiagnosticLevel::Info,
        "certificate",
        "trust-succeeded",
        "current-user interception CA trust succeeded",
    );
    Ok(())
}

#[tauri::command]
fn remove_certificate(sha256: String, state: WorkspaceState) -> Result<(), String> {
    let _certificate_operation = state
        .certificate_operation
        .try_lock()
        .map_err(|_| "Another certificate or proxy operation is in progress.".to_owned())?;
    state.application.record_diagnostic(
        DiagnosticLevel::Info,
        "certificate",
        "remove-requested",
        "current-user interception CA removal requested",
    );
    let result = (|| {
        if state
            .owned_certificate
            .owned_thumbprint()
            .map_err(|error| error.to_string())?
            .is_none_or(|owned| !owned.eq_ignore_ascii_case(&sha256))
        {
            return Err(
                "certificate is not recorded as owned by this Transmog installation".to_owned(),
            );
        }
        CurrentUserCertificateStore
            .remove(&sha256)
            .map_err(|error| error.to_string())?;
        Ok(())
    })();
    match &result {
        Ok(()) => state.application.record_diagnostic(
            DiagnosticLevel::Info,
            "certificate",
            "remove-succeeded",
            "current-user interception CA removal succeeded",
        ),
        Err(error) => state.application.record_diagnostic(
            DiagnosticLevel::Error,
            "certificate",
            "remove-failed",
            error,
        ),
    }
    result
}

#[tauri::command]
async fn create_ca(request: CaCreateRequest, state: WorkspaceState) -> Result<CaIdentity, String> {
    let _certificate_operation = state.certificate_operation.lock().await;
    state.application.record_diagnostic(
        DiagnosticLevel::Info,
        "certificate",
        "create-requested",
        "durable interception CA creation requested",
    );
    let private_key_path = request.private_key_path.clone();
    let identity = match state.application.create_ca(request).await {
        Ok(identity) => identity,
        Err(error) => {
            let message = error.to_string();
            state.application.record_diagnostic(
                DiagnosticLevel::Error,
                "certificate",
                "create-failed",
                &message,
            );
            return Err(message);
        }
    };
    if let Err(error) = CurrentUserKeyProtection.protect(&private_key_path) {
        let message = format!("CA was created but private-key protection failed: {error}");
        state.application.record_diagnostic(
            DiagnosticLevel::Error,
            "certificate",
            "key-protection-failed",
            &message,
        );
        return Err(message);
    }
    if let Err(error) = state.owned_certificate.claim(&identity.sha256) {
        let message =
            format!("CA was created but its durable identity could not be recorded: {error}");
        state.application.record_diagnostic(
            DiagnosticLevel::Error,
            "certificate",
            "ownership-claim-failed",
            &message,
        );
        return Err(message);
    }
    state
        .application
        .remember_artifact(identity.certificate_path.clone(), ArtifactKind::Certificate);
    state.application.record_diagnostic(
        DiagnosticLevel::Info,
        "certificate",
        "create-succeeded",
        "durable interception CA creation and private-key protection succeeded",
    );
    Ok(identity)
}

#[tauri::command]
async fn reset_ca(state: WorkspaceState) -> Result<(), String> {
    let _certificate_operation = state.certificate_operation.lock().await;
    if state.named.applications().iter().any(|app| {
        !matches!(
            app.status().lifecycle,
            AppLifecycle::Stopped | AppLifecycle::Failed
        )
    }) {
        return Err(
            "Stop the running workspaces before resetting the interception certificate.".to_owned(),
        );
    }
    let result = reset_managed_ca(
        &state.owned_certificate,
        &state.ca_certificate_path,
        &state.ca_private_key_path,
        |sha256| {
            CurrentUserCertificateStore
                .remove(sha256)
                .map(|_| ())
                .map_err(|error| error.to_string())
        },
    );
    match &result {
        Ok(()) => state.application.record_diagnostic(
            DiagnosticLevel::Info,
            "certificate",
            "reset-succeeded",
            "app-managed interception CA files and recorded identity were removed",
        ),
        Err(message) => state.application.record_diagnostic(
            DiagnosticLevel::Error,
            "certificate",
            "reset-failed",
            message,
        ),
    }
    result
}

fn reset_managed_ca(
    ownership: &OwnedCertificateRegistry,
    certificate_path: &std::path::Path,
    private_key_path: &std::path::Path,
    remove_trusted: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    let sha256 = ownership
        .owned_thumbprint()
        .map_err(|error| error.to_string())?;
    if let Some(sha256) = &sha256 {
        remove_trusted(sha256)?;
    }
    remove_managed_ca_files(certificate_path, private_key_path)?;
    if let Some(sha256) = sha256 {
        ownership
            .clear(&sha256)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn remove_managed_ca_files(
    certificate_path: &std::path::Path,
    private_key_path: &std::path::Path,
) -> Result<(), String> {
    // Validate both destinations before deleting either; never follow links or
    // remove a directory in place of an app-managed certificate file.
    for path in [private_key_path, certificate_path] {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => {}
            Ok(_) => return Err("An interception CA path is not a regular file.".to_owned()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Could not inspect interception CA files: {error}")),
        }
    }
    // Retain the ownership record until both files are gone so cleanup can be
    // retried after a permission or I/O failure.
    for path in [private_key_path, certificate_path] {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Could not remove interception CA files: {error}")),
        }
    }
    Ok(())
}

#[tauri::command]
fn query_sessions(
    query: SessionQueryInput,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<SessionPage, AppError> {
    let application = state.window_application(&window)?;
    let mut page = application.query_sessions(query)?;
    SessionSummary::prepare_desktop_rows(&mut page.sessions);
    Ok(page)
}

#[tauri::command]
fn session_summaries(
    ids: Vec<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<transmog_app::SessionSummary>, AppError> {
    let mut rows = state.window_application(&window)?.session_summaries(&ids)?;
    SessionSummary::prepare_desktop_rows(&mut rows);
    Ok(rows)
}

#[tauri::command]
fn traffic_favorites(
    dimension: transmog_app::TrafficDimension,
    offset: usize,
    limit: usize,
    state: WorkspaceState,
) -> Result<transmog_app::TrafficFavoritesPage, AppError> {
    state
        .application
        .traffic_favorites(dimension, offset, limit)
}

#[tauri::command]
fn change_traffic_favorites(
    change: transmog_app::TrafficFavoritesChange,
    app: tauri::AppHandle,
    state: WorkspaceState,
) -> Result<transmog_app::TrafficFavoritesResult, AppError> {
    let result = state.application.change_traffic_favorites(change)?;
    let _ = app.emit("traffic-favorites-changed", result.revision);
    Ok(result)
}

#[tauri::command]
async fn traffic_facets(
    request: transmog_app::TrafficFacetInput,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::TrafficFacetPage, AppError> {
    let application = state.window_application(&window)?;
    tauri::async_runtime::spawn_blocking(move || application.traffic_facets(&request))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Internal,
            message: "Traffic facet worker failed".into(),
            retryable: true,
        })?
}

#[tauri::command]
async fn query_traffic_view(
    query: SessionQueryInput,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<TrafficView, AppError> {
    let application = state.window_application(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut view = application.query_traffic_view(&query)?;
        view.prepare_desktop_page();
        Ok(view)
    })
    .await
    .map_err(|_| AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::Internal,
        message: "Traffic query worker failed".into(),
        retryable: true,
    })?
}

#[tauri::command]
async fn traffic_view_ids(
    view_id: String,
    offset: usize,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<String>, AppError> {
    let application = state.window_application(&window)?;
    tauri::async_runtime::spawn_blocking(move || application.traffic_view_ids(&view_id, offset))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Internal,
            message: "Traffic ordering worker failed".into(),
            retryable: true,
        })?
}

#[tauri::command]
async fn traffic_view_rows(
    view_id: String,
    offset: usize,
    limit: usize,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<SessionSummary>, AppError> {
    let application = state.window_application(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut rows = application.traffic_view_rows(&view_id, offset, limit)?;
        SessionSummary::prepare_desktop_rows(&mut rows);
        Ok(rows)
    })
    .await
    .map_err(|_| AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::Internal,
        message: "Traffic row worker failed".into(),
        retryable: true,
    })?
}

#[tauri::command]
async fn extension_traffic_facets(
    request: transmog_app::ClassificationFacetInput,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::ClassificationFacetPage, AppError> {
    let application = state.window_application(&window)?;
    tauri::async_runtime::spawn_blocking(move || application.extension_traffic_facets(&request))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Internal,
            message: "Extension filter counts could not be read".into(),
            retryable: true,
        })?
}

#[tauri::command]
fn extension_traffic_columns(
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<transmog_app::extensions::ClassificationChoice>, AppError> {
    Ok(state
        .window_application(&window)?
        .extension_traffic_columns())
}

#[tauri::command]
async fn classify_traffic_rows(
    ids: Vec<String>,
    columns: Vec<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<transmog_app::TrafficClassification>, AppError> {
    let application = state.window_application(&window)?;
    tauri::async_runtime::spawn_blocking(move || application.classify_traffic_rows(&ids, &columns))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Internal,
            message: "Header classification worker failed".into(),
            retryable: true,
        })?
}

#[tauri::command]
fn release_traffic_view(
    view_id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<(), AppError> {
    state
        .window_application(&window)?
        .release_traffic_view(&view_id);
    Ok(())
}

#[tauri::command]
async fn traffic_timeline_rows(
    view_id: String,
    offset: usize,
    limit: usize,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<TrafficTimelineRow>, AppError> {
    let application = state.window_application(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        application.traffic_timeline_rows(&view_id, offset, limit)
    })
    .await
    .map_err(|_| AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::Internal,
        message: "Timeline query worker failed".into(),
        retryable: true,
    })?
}

#[tauri::command]
fn session_detail(
    id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<SessionDetail, AppError> {
    let application = state.window_application(&window)?;
    application.session_detail(&id)
}

#[tauri::command]
fn inspect_certificates(
    id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::CertificateInspection, AppError> {
    state.window_application(&window)?.inspect_certificates(&id)
}

#[tauri::command]
async fn request_command(
    id: String,
    format: RequestCommandFormat,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<RequestCommand, AppError> {
    let application = state.window_application(&window)?;
    let app = application.clone();
    tokio::task::spawn_blocking(move || app.request_command(&id, format))
        .await
        .map_err(|_| request_action_error())?
}

#[tauri::command]
async fn inspect_headers(
    id: String,
    boundary: String,
    offset: usize,
    largest_first: bool,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::HeaderPage, AppError> {
    let application = state.window_application(&window)?;
    tokio::task::spawn_blocking(move || {
        application.inspect_headers(&id, &boundary, offset, largest_first)
    })
    .await
    .map_err(|_| request_action_error())?
}

#[tauri::command]
async fn converter_header_input(
    id: String,
    boundary: String,
    index: usize,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::format_converter::ConverterText, AppError> {
    let application = state.window_application(&window)?;
    tokio::task::spawn_blocking(move || application.converter_header_input(&id, &boundary, index))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Unavailable,
            message: "Converter header input is unavailable".into(),
            retryable: false,
        })?
}

#[tauri::command]
fn converter_header_operation(name: &str) -> Option<&'static str> {
    transmog_app::format_converter::header_operation(name)
}

#[tauri::command]
async fn converter_header_value(
    id: String,
    boundary: String,
    index: usize,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<String, AppError> {
    let application = state.window_application(&window)?;
    tokio::task::spawn_blocking(move || application.converter_header_value(&id, &boundary, index))
        .await
        .map_err(|_| request_action_error())?
}

#[tauri::command]
async fn copy_header_field(
    id: String,
    boundary: String,
    index: usize,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::HeaderCopy, AppError> {
    let application = state.window_application(&window)?;
    tokio::task::spawn_blocking(move || application.copy_header_field(&id, &boundary, index))
        .await
        .map_err(|_| request_action_error())?
}

#[tauri::command]
fn copy_message_url(
    id: String,
    boundary: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<String, AppError> {
    state
        .window_application(&window)?
        .copy_message_url(&id, &boundary)
}

#[tauri::command]
async fn copy_message_headers(
    id: String,
    boundary: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<String, AppError> {
    let application = state.window_application(&window)?;
    tokio::task::spawn_blocking(move || application.copy_message_headers(&id, &boundary))
        .await
        .map_err(|_| request_action_error())?
}

#[tauri::command]
fn copy_all_headers(
    id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<String, AppError> {
    let application = state.window_application(&window)?;
    application.copy_all_headers(&id)
}

#[tauri::command]
async fn composer_source(
    id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<ComposerSource, AppError> {
    let application = state.window_application(&window)?;
    let app = application.clone();
    tokio::task::spawn_blocking(move || app.composer_source(&id))
        .await
        .map_err(|_| request_action_error())?
}

#[tauri::command]
async fn save_request_body(
    id: String,
    format: RequestCommandFormat,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Option<RequestCommand>, AppError> {
    let application = state.window_application(&window)?;
    let app = application.clone();
    let file = tokio::task::spawn_blocking(move || app.prepare_request_file(&id))
        .await
        .map_err(|_| request_action_error())??;
    let Some(destination) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_title("Save complete request body as")
        .set_file_name("request-body.bin")
        .save_file()
        .await
    else {
        return Ok(None);
    };
    let path_text = destination.path().to_str().ok_or_else(|| AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::InvalidInput,
        message: "Choose a request body path that can be represented in a command".into(),
        retryable: false,
    })?;
    let command = file.command(format, path_text)?;
    file.save_to(destination.path().to_owned()).await?;
    Ok(Some(command))
}

fn request_action_error() -> AppError {
    AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::Unavailable,
        message: "Request action worker failed".into(),
        retryable: true,
    }
}

#[tauri::command]
async fn import_trace(
    request: transmog_app::TraceImportRequest,
    archive_member: Option<String>,
    netlog_temporary_files: Option<bool>,
    on_progress: Channel<transmog_app::TraceImportProgress>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::TraceImportResult, DesktopTraceError> {
    let application = state.window_application(&window)?;
    let cancel_application = application.clone();
    let last_progress = std::sync::Mutex::new(None);
    let progress = Arc::new(move |progress: transmog_app::TraceImportProgress| {
        if !progress_due(&last_progress, progress.completed, progress.total) {
            return;
        }
        let operation = progress.operation_id.clone();
        if on_progress.send(progress).is_err() {
            cancel_application.cancel_trace_import(&operation);
        }
    });
    let operation_id = request.operation_id.clone();
    let result = application
        .import_trace_with_netlog_storage(
            request,
            archive_member,
            netlog_temporary_files.unwrap_or_default(),
            progress,
        )
        .await;
    desktop_trace_result(&application, &operation_id, result).map(|mut result| {
        result.trace = result.trace.into_desktop_preview();
        result
    })
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum DesktopTraceError {
    Application(AppError),
    ArchiveMemberRequired {
        category: &'static str,
        message: &'static str,
        retryable: bool,
    },
}

impl From<AppError> for DesktopTraceError {
    fn from(error: AppError) -> Self {
        Self::Application(error)
    }
}

fn desktop_trace_result<T>(
    application: &Application,
    operation_id: &str,
    result: Result<T, AppError>,
) -> Result<T, DesktopTraceError> {
    result.map_err(|error| {
        if application.netlog_archive_choice_pending(operation_id) {
            DesktopTraceError::ArchiveMemberRequired {
                category: "archive-member-required",
                message: "Choose a browser log from this ZIP.",
                retryable: false,
            }
        } else {
            error.into()
        }
    })
}

#[tauri::command]
fn netlog_archive_members(
    operation_id: String,
    offset: usize,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<(Vec<String>, bool), AppError> {
    state
        .window_application(&window)?
        .netlog_archive_choice_page(&operation_id, offset)
}

#[tauri::command]
async fn netlog_events(
    trace_id: String,
    query: transmog_app::netlog_evidence::NetlogEventQuery,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::netlog_evidence::NetlogEventPage, AppError> {
    let application = capture_windows::application(&state, &window, &trace_id)?;
    application.search_netlog_events(trace_id, query).await
}

#[tauri::command]
async fn netlog_raw_event(
    offset: Option<usize>,
    trace_id: String,
    index: usize,
    search_id: Option<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::netlog_evidence::NetlogRawEvent, AppError> {
    let application = capture_windows::application(&state, &window, &trace_id)?;
    application
        .netlog_event_page(trace_id, index, offset, search_id)
        .await
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum CaptureTextSource {
    Comparison {
        id: String,
        index: usize,
        right: bool,
    },
    Raw {
        id: String,
    },
    Metadata {
        id: String,
    },
    Inspection {
        id: String,
    },
    Url {
        id: String,
        boundary: String,
    },
    Method {
        id: String,
        boundary: String,
    },
    Header {
        id: String,
        boundary: String,
        index: usize,
    },
}

#[tauri::command]
async fn capture_body_page(
    id: String,
    boundary: String,
    decoded: bool,
    offset: usize,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::CaptureTextPage, AppError> {
    state
        .window_application(&window)?
        .capture_body_page(id, boundary, decoded, offset)
        .await
}

#[tauri::command]
async fn capture_text_page(
    source: CaptureTextSource,
    offset: usize,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::CaptureTextPage, AppError> {
    let app = if window
        .state::<capture_windows::CaptureWindows>()
        .contains(window.label())
    {
        let CaptureTextSource::Metadata { id } = &source else {
            return Err(unavailable_workbench(
                "Only this capture's metadata is available.",
            ));
        };
        capture_windows::application(&state, &window, id)?
    } else {
        state.window_application(&window)?
    };
    tauri::async_runtime::spawn_blocking(move || match source {
        CaptureTextSource::Comparison { id, index, right } => {
            app.comparison_value_page(&id, index, right, offset)
        }
        CaptureTextSource::Inspection { id } => app.inspection_metadata_page(&id, offset),
        CaptureTextSource::Metadata { id } => app.capture_metadata_page(&id, offset),
        CaptureTextSource::Raw { id } => app.capture_raw_page(&id, offset),
        CaptureTextSource::Header {
            id,
            boundary,
            index,
        } => app.capture_header_page(&id, &boundary, index, offset),
        CaptureTextSource::Url { id, boundary } => app.capture_url_page(&id, &boundary, offset),
        CaptureTextSource::Method { id, boundary } => {
            app.capture_method_page(&id, &boundary, offset)
        }
    })
    .await
    .map_err(|_| AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::Internal,
        message: "Capture information could not be loaded".into(),
        retryable: true,
    })?
}

#[tauri::command]
fn netlog_cancel_search(
    trace_id: String,
    search_id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<(), AppError> {
    capture_windows::application(&state, &window, &trace_id)?
        .cancel_netlog_search(&trace_id, &search_id);
    Ok(())
}

#[tauri::command]
fn netlog_saved_observation(
    trace_id: String,
    original_id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Option<serde_json::Value>, AppError> {
    Ok(state
        .window_application(&window)?
        .saved_netlog_observation(&trace_id, &original_id))
}

#[tauri::command]
async fn netlog_request_context(
    trace_id: String,
    original_id: String,
    id: String,
    search_id: Option<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::netlog_evidence::NetlogRequestContext, AppError> {
    let application = state.window_application(&window)?;
    application
        .load_netlog_request_context(trace_id, original_id, id, search_id)
        .await
}

#[tauri::command]
async fn netlog_available_requests(
    trace_id: String,
    original_ids: Vec<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<String>, AppError> {
    let application = capture_windows::application(&state, &window, &trace_id)?;
    Ok(application.available_netlog_requests(&trace_id, &original_ids))
}

#[tauri::command]
fn netlog_request_link(
    trace_id: String,
    original_id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Option<String>, AppError> {
    Ok(state
        .window_application(&window)?
        .netlog_request_link(&trace_id, &original_id))
}

#[tauri::command]
fn cancel_trace_import(
    operation_id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<(), AppError> {
    state
        .window_application(&window)?
        .cancel_trace_import(&operation_id);
    Ok(())
}

#[tauri::command]
fn trace_metadata_list(
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<transmog_app::TraceMetadataView>, AppError> {
    Ok(state.window_application(&window)?.trace_metadata_previews())
}

#[tauri::command]
fn trace_metadata(
    id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::TraceMetadataView, AppError> {
    state
        .window_application(&window)?
        .trace_metadata_preview(&id)
}

#[tauri::command]
async fn read_body_range(
    request: transmog_app::BodyRangeRequest,
    decoded: Option<bool>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<tauri::ipc::Response, AppError> {
    let page = state
        .window_application(&window)?
        .read_body_page(request, decoded.unwrap_or_default())
        .await?;
    Ok(tauri::ipc::Response::new(crate::body_page::encode(&page)?))
}

#[tauri::command]
async fn inspect_body(
    request: BodyInspectionRequest,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<BodyInspection, AppError> {
    let application = state.window_application(&window)?;
    application.inspect_body(request).await
}

#[tauri::command]
async fn save_traffic_trace(
    options: TraceSaveOptions,
    on_progress: Channel<transmog_app::TraceSaveProgress>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Option<TraceSaveResult>, AppError> {
    let application = state.window_application(&window)?;
    let (extension, kind) = match options.format {
        transmog_app::TraceSaveFormat::Native => ("tmcap", ArtifactKind::NativeCapture),
        transmog_app::TraceSaveFormat::Har => ("har", ArtifactKind::Har),
        transmog_app::TraceSaveFormat::SazStrict | transmog_app::TraceSaveFormat::SazExtended => {
            ("saz", ArtifactKind::Saz)
        }
    };
    let picker = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_title("Save traffic trace")
        .set_file_name(format!("Transmog-trace.{extension}"))
        .add_filter("Traffic traces", &[extension]);
    let Some(file) = picker.save_file().await else {
        return Ok(None);
    };
    let last_progress = std::sync::Mutex::new(None);
    let last_phase = std::sync::Mutex::new(String::new());
    let result = application
        .save_traffic_trace_with_progress(
            file.path().to_owned(),
            options,
            Arc::new(move |progress| {
                let mut phase = last_phase
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *phase != progress.phase
                    || progress_due(
                        &last_progress,
                        progress.completed as u64,
                        progress.total as u64,
                    )
                {
                    phase.clone_from(&progress.phase);
                    let _ = on_progress.send(progress);
                }
            }),
        )
        .await?;
    application.remember_artifact(result.destination.clone(), kind);
    Ok(Some(result))
}

#[tauri::command]
async fn save_response_body(
    session_id: String,
    boundary: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Option<ResponseFileResult>, AppError> {
    let application = state.window_application(&window)?;
    let application = application.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        application.prepare_response_file(&session_id, &boundary)
    })
    .await
    .map_err(|_| AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::Internal,
        message: "Response save preparation failed".to_owned(),
        retryable: true,
    })??;
    let name = prepared.suggested_name().to_owned();
    let destination = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_title("Save response as")
        .set_file_name(name)
        .save_file()
        .await;
    match destination {
        Some(file) => prepared.save_to(file.path().to_owned()).await.map(Some),
        None => Ok(None),
    }
}

#[tauri::command]
async fn stream_page(
    query: transmog_app::StreamQuery,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::StreamPage, AppError> {
    let app = state.window_application(&window)?.clone();
    tokio::task::spawn_blocking(move || app.stream_page(&query))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Internal,
            message: "Stream query failed".into(),
            retryable: true,
        })?
}
#[tauri::command]
async fn stream_message(
    id: String,
    sequence: u64,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::StreamMessage, AppError> {
    let app = state.window_application(&window)?.clone();
    tokio::task::spawn_blocking(move || app.stream_message(&id, sequence))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Internal,
            message: "Stream read failed".into(),
            retryable: true,
        })?
}
#[tauri::command]
async fn save_stream_message(
    id: String,
    sequence: u64,
    raw: bool,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<bool, AppError> {
    let app = state.window_application(&window)?.clone();
    // Retain the exact selected bytes before the user opens a native dialog.
    let message = tokio::task::spawn_blocking(move || app.stream_message(&id, sequence))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Internal,
            message: "Stream read failed".into(),
            retryable: true,
        })??;
    let bytes = if raw {
        message
            .raw
            .map_or_else(|| message.payload.to_vec(), String::into_bytes)
    } else {
        message.payload.to_vec()
    };
    let extension = if message.kind == "binary" {
        "bin"
    } else {
        "txt"
    };
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_title("Save retained message as")
        .set_file_name(format!("message-{sequence}.{extension}"))
        .save_file()
        .await
    else {
        return Ok(false);
    };
    tokio::task::spawn_blocking(move || transmog_app::save_stream_content(file.path(), &bytes))
        .await
        .map_err(|_| AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Internal,
            message: "Message save failed".into(),
            retryable: true,
        })??;
    Ok(true)
}

#[tauri::command]
fn watch_sessions(
    on_event: Channel<SessionHint>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<(), AppError> {
    let application = state.window_application(&window)?;
    application.record_diagnostic(
        DiagnosticLevel::Info,
        "desktop",
        "session-watch-requested",
        "live session refresh requested",
    );
    let mut updates = application.subscribe_session_updates()?;
    let mut undo_expirations = application.subscribe_traffic_undo_expirations();
    tauri::async_runtime::spawn(async move {
        loop {
            let update = tokio::select! {
                update = updates.recv() => update,
                expired = undo_expirations.changed() => {
                    if expired.is_err() { break; }
                    let _ = window.emit_to(window.label(), "traffic-undo-expired", ());
                    continue;
                }
                () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {
                    if window.is_visible().is_err() { break; }
                    continue;
                }
            };
            let Ok(mut hint) = update else {
                break;
            };
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(75);
            loop {
                tokio::select! {
                    update = updates.recv() => match update {
                        Ok(next) => {
                            hint.exchange_id = next.exchange_id.or(hint.exchange_id);
                            hint.sequence = hint.sequence.max(next.sequence);
                            hint.lagged |= next.lagged;
                        }
                        Err(_) => break,
                    },
                    () = tokio::time::sleep_until(deadline) => break,
                }
            }
            if on_event.send(hint).is_err() {
                break;
            }
        }
    });
    application.record_diagnostic(
        DiagnosticLevel::Info,
        "desktop",
        "session-watch-started",
        "live session refresh channel started",
    );
    Ok(())
}

#[tauri::command]
#[allow(clippy::unused_async)] // Tauri must enter its Tokio runtime before spawning the worker.
async fn enable_breakpoints(
    settings: BreakpointSettings,
    state: WorkspaceState,
) -> Result<BreakpointStatus, AppError> {
    state.application.enable_breakpoints(&settings)
}

#[tauri::command]
async fn breakpoint_status(
    follow_exchange_id: Option<String>,
    state: WorkspaceState,
) -> Result<BreakpointQueueStatus, AppError> {
    breakpoint_rules::run_command(move || {
        follow_exchange_id.as_deref().map_or_else(
            || state.application.breakpoint_queue_status(),
            |id| state.application.breakpoint_queue_status_following(id),
        )
    })
    .await
}

#[tauri::command]
async fn breakpoint_detail(
    correlation: BreakpointCorrelation,
    state: WorkspaceState,
) -> Result<BreakpointDetail, AppError> {
    breakpoint_rules::run_command(move || state.application.breakpoint_detail(&correlation)).await?
}

#[tauri::command]
async fn decide_desktop_breakpoint(
    correlation: BreakpointCorrelation,
    action: BreakpointAction,
    state: WorkspaceState,
) -> Result<BreakpointQueueStatus, AppError> {
    breakpoint_rules::run_command(move || {
        state
            .application
            .decide_desktop_breakpoint(&correlation, action)
    })
    .await?
}

#[tauri::command]
async fn continue_breakpoints(
    correlations: Vec<BreakpointCorrelation>,
    state: WorkspaceState,
) -> Result<BreakpointQueueStatus, AppError> {
    breakpoint_rules::run_command(move || state.application.continue_breakpoints(&correlations))
        .await?
}

#[tauri::command]
fn decide_breakpoint(
    decision: BreakpointDecision,
    state: WorkspaceState,
) -> Result<BreakpointStatus, AppError> {
    state.application.decide_breakpoint(decision)
}

#[tauri::command]
async fn disable_breakpoints(state: WorkspaceState) -> Result<BreakpointStatus, AppError> {
    Ok(state.application.disable_breakpoints().await)
}

#[tauri::command]
async fn execute_composer(
    request: ComposerRequest,
    operation_id: Option<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
    updates: State<'_, Arc<crate::updates::UpdateCoordinator>>,
) -> Result<ComposerResult, AppError> {
    let workbench = if is_workbench(window.label()) {
        let id = state.require_open_workbench()?;
        let publication = state
            .named
            .composer_publication_lock(&id)
            .ok_or_else(|| unavailable_workbench("Workspace is no longer available."))?;
        Some((id, publication))
    } else {
        None
    };
    let application = state.window_application(&window)?;
    let mut result = application
        .execute_composer_operation(request, operation_id)
        .await?;
    if let Some((id, publication)) = workbench {
        // Close locks only the affected workbenches, and releases their locks
        // while the user decides whether to save.
        let _publication = publication.lock().await;
        let installing =
            state.closing.load(Ordering::Acquire) && updates.status().phase == "installing";
        if !installing && state.named.can_publish_composer(window.label(), &id) {
            application.publish_composer_result(&mut result);
        } else {
            result.traffic_error =
                Some("The workbench began closing before Traffic could be updated.".into());
        }
    } else {
        application.publish_composer_result(&mut result);
    }
    Ok(result)
}

#[tauri::command]
fn cancel_composer(
    operation_id: String,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<(), AppError> {
    state
        .window_application(&window)?
        .cancel_composer(&operation_id)
}

#[tauri::command]
fn composer_history_request(
    id: u64,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<ComposerHistoryRequest, AppError> {
    state
        .window_application(&window)?
        .composer_history_request(id)
}

#[tauri::command]
fn composer_history_result(
    id: u64,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<ComposerResult, AppError> {
    state
        .window_application(&window)?
        .composer_history_result(id)
}

#[tauri::command]
fn composer_history(
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<Vec<ComposerSnapshot>, AppError> {
    let application = state.window_application(&window)?;
    Ok(application.composer_history())
}

#[tauri::command]
async fn start_capture(
    request: CaptureStartRequest,
    state: WorkspaceState,
) -> Result<CaptureReadModel, AppError> {
    let _certificate_operation = state.certificate_operation.lock().await;
    state.require_open_workbench()?;
    if !matches!(state.application.status().lifecycle, AppLifecycle::Stopped) {
        return Err(AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::InvalidInput,
            message: "Stop the proxy before starting a file-only recording.".into(),
            retryable: false,
        });
    }
    let proxy_request = ProxyStartRequest {
        ca_certificate_path: state.ca_certificate_path.clone(),
        ca_private_key_path: state.ca_private_key_path.clone(),
        recording_only: true,
        ..ProxyStartRequest::default()
    };
    let preferences = state.application.product_state().preferences;
    validate_proxy_start(
        &state,
        &proxy_request,
        preferences.configure_system_proxy,
        preferences.decrypt_https,
    )
    .map_err(|message| AppError {
        exception: None,
        logs: Vec::new(),
        category: transmog_app::ErrorCategory::InvalidInput,
        message,
        retryable: false,
    })?;
    let path = request.path.clone();
    let result = state.application.start_capture(request).await?;
    breakpoint_rules::restore_rules(&state.application);
    if let Err(error) = start_proxy_locked(proxy_request, &state).await {
        let _ = state.application.stop_capture().await;
        return Err(AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::Unavailable,
            message: error,
            retryable: true,
        });
    }
    state
        .application
        .remember_artifact(path, ArtifactKind::NativeCapture);
    Ok(result)
}

#[tauri::command]
async fn stop_capture(state: WorkspaceState) -> Result<CaptureReadModel, AppError> {
    let _certificate_operation = state.certificate_operation.lock().await;
    state.require_open_workbench()?;
    state.application.stop_proxy_now().await?;
    Ok(state.application.capture_status())
}

#[tauri::command]
fn capture_status(state: WorkspaceState) -> CaptureReadModel {
    state.application.capture_status()
}

#[tauri::command]
fn show_recording_file(state: WorkspaceState) -> Result<(), String> {
    use std::os::windows::process::CommandExt as _;
    let CaptureReadModel::Sealed { path, .. } = state.application.capture_status() else {
        return Err("Stop recording and save the file before showing it in File Explorer.".into());
    };
    if !path.is_absolute() || !path.is_file() {
        return Err("The recording file was moved or deleted. Check its saved location.".into());
    }
    let system =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    std::process::Command::new(system.join("explorer.exe"))
        .arg("/select,")
        .arg(path)
        .creation_flags(0x0800_0000)
        .spawn()
        .map(|_| ())
        .map_err(|_| {
            "Windows could not open File Explorer. Try again from the saved location.".into()
        })
}

#[tauri::command]
async fn import_capture(
    request: ImportRequest,
    state: WorkspaceState,
) -> Result<CaptureSummaryView, AppError> {
    let path = request.path.clone();
    let result = state.application.import_capture(request).await?;
    state
        .application
        .remember_artifact(path, ArtifactKind::NativeCapture);
    Ok(result)
}

#[tauri::command]
async fn inspect_trace_metadata(
    request: ImportRequest,
    operation_id: Option<String>,
    archive_member: Option<String>,
    window: tauri::WebviewWindow,
    state: WorkspaceState,
) -> Result<transmog_app::TraceInspection, DesktopTraceError> {
    let application = state.window_application(&window)?;
    if let Some(operation_id) = operation_id {
        let result = application
            .inspect_trace_with_archive_picker(request, operation_id.clone(), archive_member)
            .await;
        let inspection = desktop_trace_result(&application, &operation_id, result)?;
        Ok(application.desktop_inspection_preview(inspection)?)
    } else if archive_member.is_some() {
        Err(AppError {
            exception: None,
            logs: Vec::new(),
            category: transmog_app::ErrorCategory::InvalidInput,
            message: "Open the browser ZIP before choosing a log.".into(),
            retryable: false,
        }
        .into())
    } else {
        let inspection = application.inspect_trace_metadata(request).await?;
        Ok(application.desktop_inspection_preview(inspection)?)
    }
}

#[tauri::command]
async fn export_capture(
    request: ExportRequest,
    state: WorkspaceState,
) -> Result<ExportResult, AppError> {
    let path = request.destination.clone();
    let kind = match request.format {
        ExportFormat::Native => ArtifactKind::NativeCapture,
        ExportFormat::JsonLines => ArtifactKind::JsonLines,
        ExportFormat::SazStrict | ExportFormat::SazExtended => ArtifactKind::Saz,
    };
    let result = state.application.export_capture(request).await?;
    state.application.remember_artifact(path, kind);
    Ok(result)
}

#[tauri::command]
async fn export_live_capture(state: WorkspaceState) -> Result<ExportResult, String> {
    std::fs::create_dir_all(&state.export_root)
        .map_err(|error| format!("capture export directory is unavailable: {error}"))?;
    let destination = unique_artifact_path(&state.export_root, "Transmog-capture", "tmcap");
    let result = state
        .application
        .save_traffic_trace(
            destination.clone(),
            transmog_app::TraceSaveOptions::default(),
        )
        .await
        .map_err(|error| error.to_string())?;
    state
        .application
        .remember_artifact(destination.clone(), ArtifactKind::NativeCapture);
    Ok(ExportResult {
        destination,
        records: result.entries,
        bytes: result.bytes,
        source_sealed: true,
        source_truncated_tail: false,
        fidelity: format!(
            "Saved retained Traffic; {} incomplete body boundaries",
            result.incomplete_bodies
        ),
    })
}

fn unique_artifact_path(root: &std::path::Path, prefix: &str, extension: &str) -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let sequence = ARTIFACT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    root.join(format!(
        "{prefix}-{timestamp}-{}-{sequence}.{extension}",
        std::process::id()
    ))
}

/// Runs the Windows `WebView2` host with a fixed embedded origin.
///
/// # Panics
///
/// Panics if the embedded assets, application service, or Tauri host cannot initialize.
#[allow(clippy::too_many_lines)]
pub fn run() {
    exit_for_maintenance_if_requested();
    let Ok(_installation_guard) = crate::installed_updates::ready() else {
        return;
    };
    let state_root = std::env::var_os("LOCALAPPDATA")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("Transmog");
    #[cfg(feature = "desktop-test-fixtures")]
    let certificate_test_fixture = std::env::var_os("TRANSMOG_DESKTOP_CERTIFICATE_TEST")
        .filter(|value| value == "1")
        .map(|_| {
            Arc::new(tauri::async_runtime::block_on(
                crate::certificate_test_fixture::Fixture::create(&state_root),
            ))
        });
    let certificate_controller = Arc::new(
        tauri::async_runtime::block_on(
            transmog_tls::windows_client_certificates::WindowsClientCertificateController::new(
                transmog_app::ClientCertificatePolicy::default(),
            ),
        )
        .expect("default certificate policy must be valid"),
    );
    let certificates = transmog_app::ClientCertificateManager::new(
        Arc::new(transmog_tls::windows_client_certificates::WindowsCurrentUserCertificateSource),
        certificate_controller.resolver(),
        certificate_controller.broker(),
    );
    #[cfg(feature = "desktop-test-fixtures")]
    let replay = match &certificate_test_fixture {
        Some(fixture) => {
            SystemReplayExecutor::with_tls_factory(ProxyRoute::Auto, fixture.factory())
        }
        None => SystemReplayExecutor::new(ProxyRoute::Auto),
    };
    #[cfg(not(feature = "desktop-test-fixtures"))]
    let replay = SystemReplayExecutor::new(ProxyRoute::Auto);
    let replay = replay
        .expect("operating-system trust must initialize for composer replay")
        .with_client_certificate_resolver(certificates.resolver(), "composer:main")
        .expect("Composer certificate transport must initialize");
    let unnamed_root = named_workspaces::NamedWorkspaces::unnamed_root(&state_root);
    let registry = transmog_app::extensions::Registry::load_with_bundled(
        state_root.join("extensions-v1"),
        packaged_script_host()
            .map(|executable| transmog_app::extensions::HostConfig { executable }),
        &crate::bundled_extensions::RESOURCES,
    )
    .for_workspace(unnamed_root.join("extensions.json"));
    let application = Application::new(AppConfig {
        host_build_info: Some(desktop_build_info()),
        #[cfg(feature = "desktop-test-fixtures")]
        upstream_trust: certificate_test_fixture
            .as_ref()
            .map(|fixture| fixture.trust.clone()),
        client_certificates: Some(certificates),
        replay_executor: Some(Arc::new(replay)),
        extensions: Some(registry),
        diagnostics_log_path: Some(state_root.join("diagnostics.jsonl")),
        ..named_workspaces::config(&unnamed_root)
    })
    .expect("application must initialize");
    crate::installed_updates::cleanup(application.clone());
    let renderer = AppRenderer::new().expect("embedded WebUI assets must be valid");
    let host = Arc::new(
        WindowsProxyIntegration::system(state_root.join("proxy-recovery-v1.json"))
            .with_diagnostics(application.diagnostic_recorder(
                DiagnosticLevel::Warning,
                "desktop",
                "proxy-login-recovery-task-failed",
            )),
    );
    let arguments = std::env::args().collect::<Vec<_>>();
    let launched_for_mcp = arguments.iter().any(|argument| argument == "--mcp-start");
    let owned_certificate =
        OwnedCertificateRegistry::new(state_root.join("certificate-ownership-v1.json"));
    let ca_certificate_path = state_root.join("interception-ca.pem");
    let ca_private_key_path = state_root.join("interception-ca.key");
    if let Err(error) = protect_managed_ca_key(
        &ca_certificate_path,
        &ca_private_key_path,
        application.product_state().preferences.decrypt_https,
    ) {
        application.record_diagnostic(
            DiagnosticLevel::Error,
            "certificate",
            "startup-key-protection-failed",
            &error.to_string(),
        );
    }
    let diagnostics_path = state_root.join("diagnostics.jsonl");
    let webview_data_path = state_root.join("WebView2");
    let close_started = Arc::new(AtomicBool::new(false));
    let updates = Arc::new(crate::updates::UpdateCoordinator::new(state_root.clone()));
    let close_updates = Arc::clone(&updates);

    let exit_host = Arc::clone(&host);
    let exit_application = application.clone();
    let initial_files =
        workspaces::opened_files(&arguments, &std::env::current_dir().unwrap_or_default());
    let desktop_state = DesktopState {
        #[cfg(feature = "desktop-test-fixtures")]
        certificate_test_fixture,
        _client_certificate_controller: certificate_controller,
        workspaces: Arc::new(workspaces::WindowWorkspaces::default()),
        named: Arc::new(named_workspaces::NamedWorkspaces::load(
            &state_root,
            application.clone(),
        )),
        webview_data_path,
        application: application.clone(),
        host: Arc::clone(&host),
        owned_certificate,
        certificate_operation: Arc::new(tokio::sync::Mutex::new(())),
        loopback_operation: Arc::new(tokio::sync::Mutex::new(())),
        ca_certificate_path,
        ca_private_key_path,
        diagnostics_path,
        export_root: state_root.join("exports"),
        closing: close_started,
    };
    let agent_state = mcp::AgentState::new(desktop_state.clone(), state_root.clone());
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, arguments, cwd| {
            if arguments.iter().any(|argument| argument == "--mcp-start") {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    if app.state::<DesktopState>().named.active_window().is_none()
                        && workspaces::open_workbench(app.clone(), None).await.is_err() { return; }
                    mcp::AgentState::start(&app);
                });
                return;
            }
            workspaces::activate_files(
                app,
                workspaces::opened_files(&arguments, std::path::Path::new(&cwd)),
            );
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(updates)
        .manage(capture_windows::CaptureWindows::default())
        .manage(format_converter::ConverterWindows::new())
        .manage(debugger_workspace::DebuggerWindows::default())
        .manage(desktop_state)
        .manage(agent_state)
        .register_uri_scheme_protocol("transmog-ui", move |context, request: Request<Vec<u8>>| {
            let state = context.app_handle().state::<DesktopState>();
            let capture_mode = context.app_handle().state::<capture_windows::CaptureWindows>().contains(context.webview_label());
            let converter_mode = context.app_handle().state::<format_converter::ConverterWindows>().contains(context.webview_label());
            let debugger_app = context.app_handle().state::<debugger_workspace::DebuggerWindows>().application(context.webview_label());
            let debugger_mode = context.webview_label().starts_with("debugger-") && debugger_app.is_some();
            let application = state.application_for_label(context.webview_label());
            let application = if debugger_mode { Ok(debugger_app.unwrap()) } else if converter_mode || capture_mode { Ok(state.application.clone()) } else { application };
            let Ok(application) = application else {
                return Response::builder()
                    .status(404)
                    .body(Vec::new())
                    .expect("fixed response");
            };
            let mut view = ShellView::from(&application.status());
            view.configure_system_proxy = application.product_state().preferences.configure_system_proxy;
            if view.active_routing_mode.is_none() && !view.configure_system_proxy {
                view.routing_label = "Manual proxy";
            }
            view.capture_mode = capture_mode;
            if capture_mode { view.page_title = "Capture details — Transmog"; }
            view.converter_mode = converter_mode;
            view.debugger_mode = debugger_mode;
            if debugger_mode {view.page_title="Debugger — Transmog";}
            if converter_mode { view.page_title = "Format converter — Transmog"; }
            view.viewer_mode = !is_workbench(context.webview_label());
            into_tauri_response(renderer.respond(
                request.method().as_str(),
                request.uri().path(),
                &view,
            ))
        })
        .register_uri_scheme_protocol(
            "transmog-preview",
            move |context, request: Request<Vec<u8>>| {
                let state = context.app_handle().state::<DesktopState>();
                let Ok(application) = state.application_for_label(context.webview_label())
                else {
                    return Response::builder()
                        .status(404)
                        .body(Vec::new())
                        .expect("fixed response");
                };
                preview_response(&application, &request)
            },
        )
        .invoke_handler({
            let dispatch: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
                named_workspaces::list_workspaces,
                named_workspaces::name_workspace,
                named_workspaces::rename_closed_workspace,
                named_workspaces::set_workspace_archived,
                named_workspaces::pin_workspace,
                named_workspaces::set_workspace_close_prompt,
                named_workspaces::set_workspace_traffic_retention,
                named_workspaces::open_workspace,
                named_workspaces::workspace_captures,
                named_workspaces::save_workspace_capture,
                named_workspaces::open_workspace_capture,
                named_workspaces::show_workspace_folder,
                named_workspaces::duplicate_workspace,
                use_workspace_system_proxy,
                mcp::mcp_status,
                mcp::mcp_summary,
                mcp::mcp_sensitive_decide,
                mcp::mcp_sensitive_revoke,
                mcp::mcp_set_enabled,
                mcp::mcp_create_key,
                mcp::mcp_configuration_key,
                mcp::mcp_update_key,
                mcp::mcp_replace_key,
                mcp::mcp_revoke_key,
                mcp::mcp_remove_key,
                mcp::mcp_end_control,
                mcp::mcp_keep_rule,
                mcp::mcp_review_session,
                mcp::mcp_end_session,
                mcp::mcp_stop_listener,
                mcp::mcp_capture_password,
                mcp::mcp_review_state,
                mcp::mcp_review_dirty,
                mcp::mcp_review_publish,
                format_converter::convert_format,
                format_converter::auth_conversion_catalog,
                format_converter::cancel_format_conversion,
                capture_windows::open_capture_window,
                capture_windows::capture_window_data,
                capture_windows::capture_window_ready,
                capture_windows::capture_window_request,
                format_converter::open_converter_window,
                format_converter::take_converter_draft,
                format_converter::acknowledge_converter_window,
                format_converter::close_converter_window,
                format_converter::save_converter_output,
                workspaces::open_trace_viewer,
                workspaces::open_main_window,
                captured_preview::open_captured_page,
                captured_preview::open_saved_demo,
                saved_demos::saved_demos,
                saved_demos::prepare_demo_save,
                saved_demos::commit_demo_save,
                saved_demos::cancel_demo_save,
                saved_demos::cancel_demo_operation,
                saved_demos::delete_saved_demo,
                captured_preview::captured_page_choices,
                captured_preview::experiment_preview_pages,
                captured_preview::set_experiment_preview_page,
                captured_preview::captured_page_report,
                captured_preview::cancel_captured_page,
                incidents::incident_intake,
                incidents::trace_marker_reviews,
                incidents::change_trace_marker,
                incidents::add_trace_marker,
                incidents::discard_marker_changes,
                incidents::set_marker_draft_dirty,
                incidents::close_trace_window,
                incidents::review_traffic_export,
                portable_cases::case_export_choices,
                portable_cases::prepare_case_export,
                portable_cases::save_case_export,
                portable_cases::save_open_case,
                portable_cases::choose_case,
                portable_cases::open_case,
                portable_cases::inspect_case_source,
                portable_cases::case_preview_choices,
                portable_cases::resolve_case_comparison,
                portable_cases::read_case_context,
                portable_cases::save_case_working_copy,
                portable_cases::review_case_rules,
                portable_cases::import_case_rules,
                portable_cases::cancel_case_operation,
                portable_cases::close_case,
                incidents::mark_incident,
                comparison::compare_evidence,
                comparison::close_comparison,
                comparison::cancel_comparison,
                comparison::comparison_page,
                comparison::comparison_stale,
                comparison::comparison_bytes,
                comparison::comparison_fields,
                comparison::compare_captures,
                comparison::reopen_case_capture_comparison,
                comparison::capture_comparison_page,
                comparison::capture_comparison_entries,
                comparison::close_capture_comparison,
                workspaces::take_opened_traces,
                workspaces::pick_trace_path,
                portable_cases::saved_file_is_case,
                import_trace,
                netlog_archive_members,
                netlog_events,
                netlog_raw_event,
                capture_text_page,
                capture_body_page,
                netlog_available_requests,
                netlog_request_link,
                netlog_cancel_search,
                netlog_request_context,
                netlog_saved_observation,
                cancel_trace_import,
                trace_metadata_list,
                trace_metadata,
                app_status,
                buffer_status,
                product_state,
                client_certificate_status,
                client_certificate_request,
                client_certificate_identities,
                decide_client_certificate,
                save_client_certificate_policy,
                save_product_state,
                save_proxy_routing,
                list_running_processes,
                start_https_tunnels,
                save_network_profiles,
                save_workspace_preferences,
                update_response_set_guide,
                desktop_bootstrap,
                record_frontend_diagnostic,
                automation_status,
                change_header_rule,
                change_response_transform,
                test_response_transform,
                test_header_rule,
                change_response_set,
                response_set_overlaps,
                remove_traffic_entries,
                undo_traffic_removal,
                redo_traffic_clear,
                clear_traffic,
                cancel_requests,
                remove_unselected_traffic_entries,
                search_traffic,
                traffic_search_entry,
                matching_traffic_ids,
                cancel_traffic_search,
                set_autoresponses_enabled,
                test_autoresponse_match,
                validate_automation,
                activate_automation,
                script_status,
                script_declarations,
                script_help,
                save_script,
                validate_script,
                test_script,
                test_script_scenario,
                activate_script,
                disable_script,
                resume_script,
                retry_script,
                script_runtime_status,
                script_source,
                start_debug_test,
                debug_next_script_exchange,
                debug_session,
                debug_command,
                close_debug_session,
                debugger_workspace::place_debugger,
                debugger_workspace::open_debugger,
                debugger_workspace::toggle_debugger,
                debugger_workspace::debugger_seen,
                debugger_workspace::acknowledge_debugger,
                debugger_workspace::debugger_workspace,
                debugger_workspace::debugger_layout,
                debugger_workspace::debugger_watches,
                debugger_workspace::debugger_view_state,
                debugger_workspace::debugger_file,
            debugger_workspace::debugger_breakpoint_positions,
                debugger_workspace::workspace_breakpoints,
                debugger_workspace::workspace_debug_session,
                debugger_workspace::workspace_debug_request,
                debugger_workspace::workspace_debug_command,
                debugger_workspace::workspace_skip_pauses,
                debugger_workspace::workspace_pause_next,
                debugger_workspace::scratch_console,
                debugger_workspace::reset_scratch_console,
                debugger_workspace::debugger_open_scripts,
                debugger_workspace::workspace_restart,
                response_assets,
                inspect_response_asset,
                autoresponse_source_headers,
                edit_response_asset,
                create_autoresponse_batch,
                query_response_set_intake_traffic,
                review_response_set_intake,
                collect_response_set,
                pick_response_body,
                response_body_file_info,
                crate::file_dialogs::pick_capture_path,
                crate::file_dialogs::pick_support_path,
                create_response_asset,
                import_response_asset,
                create_response_asset_from_session,
                diagnostics_report,
                create_support_bundle,
                prepare_update_handoff,
                update_status,
                open_product_website,
                open_response_set_live_page,
                check_updates,
                set_automatic_update_checks,
                app_containers,
                set_loopback_exemptions,
                download_update,
                cancel_update,
                remind_update,
                watch_update_close,
                install_update,
                start_proxy,
                stop_application,
                resume_application,
                retry_host_restore,
                recover_windows_proxy,
                certificate_is_trusted,
                install_certificate,
                remove_certificate,
                create_ca,
                reset_ca,
                query_sessions,
                session_summaries,
                query_traffic_view,
                traffic_view_ids,
                traffic_facets,
                traffic_favorites,
                change_traffic_favorites,
                traffic_timeline_rows,
                traffic_view_rows,
                extension_traffic_columns,
                extension_traffic_facets,
                classify_traffic_rows,
                release_traffic_view,
                session_detail,
                stream_page,
                stream_message,
                save_stream_message,
                inspect_certificates,
                inspect_headers,
                converter_header_value,
                converter_header_input,
                converter_header_operation,
                auth::auth_converter_input,
                copy_header_field,
                copy_message_headers,
                copy_message_url,
                request_command,
                copy_all_headers,
                composer_source,
                save_request_body,
                inspect_body,
                auth::inspect_auth,
                auth::auth_value,
                auth::auth_values,
                auth::auth_source,
                auth::related_auth,
                auth::cancel_auth,
                visualizers::visualizer_page,
                visualizers::visualizer_choices,
                visualizers::activate_visualizer,
                visualizers::debug_visualizer,
                visualizers::await_debug_visualizer,
                visualizers::attach_visualizer_debugger,
                visualizers::reload_visualizer,
                visualizers::visualizer_reload_status,
                visualizers::expand_visualizer,
                visualizers::poll_visualizer_live,
                visualizers::stop_visualizer_live,
                visualizers::visualizer_source,
                visualizers::visualizer_active,
                visualizers::deactivate_visualizer,
                extension_management::extension_status,
                extension_management::install_extension,
                extension_management::load_unpacked_extension,
                extension_management::enable_extension,
                extension_management::extension_hot_reload,
                extension_management::reload_extension,
                extension_management::package_extension,
                extension_management::export_extension,
                extension_management::uninstall_extension,
                read_body_range,
                save_response_body,
                save_traffic_trace,
                watch_sessions,
                enable_breakpoints,
                breakpoint_rules::breakpoint_rules,
                breakpoint_rules::breakpoint_saved_response,
                breakpoint_rules::breakpoint_running_processes,
                breakpoint_rules::save_breakpoint_rules,
                breakpoint_rules::rearm_breakpoint_rule,
                breakpoint_rules::preview_breakpoint_rule,
                breakpoint_rules::resume_pausing_breakpoints,
                breakpoint_status,
                breakpoint_detail,
                decide_desktop_breakpoint,
                continue_breakpoints,
                breakpoint_rules::stop_pausing_breakpoints,
                decide_breakpoint,
                disable_breakpoints,
                execute_composer,
                cancel_composer,
                composer_history_request,
                composer_history_result,
                composer_history,
                start_capture,
                stop_capture,
                capture_status,
                show_recording_file,
                import_capture,
                inspect_trace_metadata,
                export_capture,
                export_live_capture
            ];
            move |invoke: tauri::ipc::Invoke<tauri::Wry>| {
                let window = invoke.message.webview_ref();
                let state = window.state::<DesktopState>();
                let label = window.label();
                let converters = window.state::<format_converter::ConverterWindows>();
                let debugger_windows=window.state::<debugger_workspace::DebuggerWindows>();
                let captures = window.state::<capture_windows::CaptureWindows>();
                let allowed = if captures.contains(label) { capture_windows::command_allowed(invoke.message.command()) } else if debugger_windows.contains(label) {debugger_workspace::command_allowed(invoke.message.command())} else if converters.contains(label) { format_converter::command_allowed(invoke.message.command()) } else { state
                    .application_for_label(label)
                    .is_ok()
                    && (is_workbench(label)
                        || workspaces::viewer_command_allowed(invoke.message.command())
                        || (state.workspaces.review(label).is_some() && workspaces::agent_review_command_allowed(invoke.message.command()))
                        || format_converter::command_allowed(invoke.message.command())
                        || debugger_workspace::command_allowed(invoke.message.command())) };
                if allowed {
                    #[cfg(feature = "desktop-test-fixtures")]
                    if matches!(invoke.message.command(), "certificate_test_info" | "delete_certificate_test_key" | "close_certificate_test_viewer" | "close_certificate_test_main") {
                        let dispatch_test: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![certificate_test_info, delete_certificate_test_key, close_certificate_test_viewer, close_certificate_test_main];
                        return dispatch_test(invoke);
                    }
                    dispatch(invoke)
                } else {
                    invoke
                        .resolver
                        .reject("This action is available only in the main proxy window.");
                    true
                }
            }
        })
        .setup(move |app| {
            if !launched_for_mcp {
                let state = app.state::<DesktopState>();
                let recovered = if state.application.product_state().preferences.configure_system_proxy {
                    state.host.recover_pending()
                } else {
                    state.host.recover_local_pending()
                };
                if let Err(error) = recovered {
                    state.application.record_diagnostic(
                        DiagnosticLevel::Error,
                        "desktop",
                        "startup-proxy-recovery-failed",
                        &error.to_string(),
                    );
                }
            }
            if initial_files.is_empty() {
                create_main_window(app.handle(), "main", None)?;
                mcp::AgentState::start(app.handle());
            } else {
                workspaces::create_viewer(app.handle(), initial_files, None, false)
                    .map_err(|error| std::io::Error::other(error.message))?;
            }
            Ok(())
        })
        .on_page_load(|webview, payload| {
            if payload.event()==tauri::webview::PageLoadEvent::Started {
                webview.state::<debugger_workspace::DebuggerWindows>().release_on_navigation(webview.label(),webview.app_handle());
            }
            if payload.event() == tauri::webview::PageLoadEvent::Started
                && let Some(state) = webview.try_state::<DesktopState>()
                && let Ok(application) = state.application_for_label(webview.label())
            {
                application.release_debuggers(webview.label());
                application.reset_visualizer_document();
                let window = webview.window();
                application.set_visualizers_visible(!matches!(window.is_minimized(), Ok(true)) && !matches!(window.is_visible(), Ok(false)));
            }
        })
        .on_window_event(move |window, event| {
            if matches!(event,tauri::WindowEvent::Destroyed) {
                window.state::<capture_windows::CaptureWindows>().release(window.label(), window.app_handle());
                window.state::<debugger_workspace::DebuggerWindows>().release(window.label(),window.app_handle());
                window.state::<debugger_workspace::DebuggerWindows>().forget_layout(window.label());
            }
            if matches!(event, tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Focused(_)) {
                let state = window.state::<DesktopState>();
                if matches!(event, tauri::WindowEvent::Focused(true)) {
                    state.named.focused(window.label());
                }
                if let Ok(application) = state.application_for_label(window.label()) {
                    let visible = !matches!(window.is_minimized(), Ok(true)) && !matches!(window.is_visible(), Ok(false));
                    application.set_visualizers_visible(visible);
                    if !visible { let _ = tauri::Emitter::emit_to(window, window.label(), "visualizers-suspended", ()); }
                }
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let state=window.state::<DesktopState>();
                if state.workspaces.review(window.label()).is_some_and(|review|review.has_rule_draft()) {
                    api.prevent_close();let _=tauri::Emitter::emit_to(window,window.label(),"session-rule-close-requested",());return;
                }
                if window.get_webview_window(window.label()).and_then(|webview| state.window_application(&webview).ok()).is_some_and(|application| application.has_marker_changes()) {
                    api.prevent_close();let _=tauri::Emitter::emit_to(window, window.label(), "trace-close-requested", ());return;
                }
            }
            if matches!(event, tauri::WindowEvent::Destroyed) {
                let state = window.state::<DesktopState>();
                state.workspaces.take(window.label());
                window.state::<format_converter::ConverterWindows>().release(window.label());
                portable_cases::release(window.label());
                if is_workbench(window.label()) {
                    close_updates.forget_close(window.label());
                    let state = window.state::<DesktopState>();
                    if let Some(application) = state.named.application(window.label()) {
                        application.release_debuggers(window.label());
                        application.release_scratch_console();
                        application.reset_visualizer_document();
                        application.set_visualizers_visible(false);
                    }
                    state.named.unbind(window.label());
                } else {
                    let removed = window
                        .state::<DesktopState>()
                        .workspaces
                        .viewers
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(window.label());
                    if let Some(viewer) = removed {
                        viewer.application.release_debuggers(window.label());
                        viewer.application.release_scratch_console();
                        viewer.application.deactivate_visualizers();
                        if viewer.review.is_none() {
                            viewer.application.cancel_composer_requests();
                            viewer.application.close_trace_viewer();
                        }
                    }
                }
            }
            if is_workbench(window.label())
                && let tauri::WindowEvent::CloseRequested { api, .. } = event
            {
                api.prevent_close();
                let state = window.state::<DesktopState>();
                if state.closing.load(Ordering::Acquire) || !state.named.begin_close(window.label())
                {
                    return;
                }
                let updates = Arc::clone(&close_updates);
                let window = window.clone();
                tauri::async_runtime::spawn(async move {
                    let state = window.state::<DesktopState>();
                    let opening = state.named.opening.lock().await;
                    // A scheduled install resolves editor drafts first. Ask about captures
                    // in install_update once the workbench is actually ready to close.
                    if state.named.last_visible_workbench(window.label())
                        && state.named.background_marker_review(window.label()).is_none()
                        && updates.request_scheduled_close(window.label())
                    {
                        state.named.cancel_close(window.label());
                        return;
                    }
                    let Some(captures) = named_workspaces::confirm_close_captures(&window, &state, opening).await else {
                        state.named.cancel_close(window.label());
                        return;
                    };
                    let Some(application) = state.named.application(window.label()) else {
                        return;
                    };
                    if application.has_marker_changes() {
                        state.named.cancel_close(window.label());
                        let _ = tauri::Emitter::emit_to(&window, window.label(), "trace-close-requested", ());
                        return;
                    }
                    persist_window_state(&application, &window);
                    state.named.hide(window.label());
                    let last_workbench = state.named.active_window().is_none();
                    if last_workbench
                        && let Some(label) = state.named.background_marker_review(window.label())
                    {
                        state.named.cancel_close(window.label());
                        state.named.focused(window.label());
                        if let Some(review) = window.get_webview_window(&label)
                            && review.show().and_then(|()| review.unminimize()).is_ok()
                        {
                            let _ = review.set_focus();
                            state.named.focused(&label);
                            let _ = tauri::Emitter::emit_to(&review, label.as_str(), "trace-close-requested", ());
                        }
                        return;
                    }
                    if last_workbench {
                        if updates.request_scheduled_close(window.label()) {
                            state.named.cancel_close(window.label());
                            state.named.focused(window.label());
                            return;
                        }
                        updates.cancel();
                    }
                    let agents_closed = !last_workbench || window.state::<mcp::AgentState>().shutdown().await.is_ok();
                    let _lifecycle = state.certificate_operation.lock().await;
                    let applications = if last_workbench { state.named.applications() } else {vec![application.clone()]};
                    let mut stopped = agents_closed;
                    for owned in &applications {
                        stopped &= owned.stop_proxy_now().await.is_ok();
                    }
                    let transient = if stopped {
                        match state.named.flush_retained_traffic((!last_workbench).then_some(window.label())).await {
                            Ok(transient) => transient,
                            Err(message) => {
                                stopped = false;
                                rfd::AsyncMessageDialog::new().set_parent(&window)
                                    .set_title("Could not keep workspace traffic")
                                    .set_description(format!("{message}\n\nYour workbench is still open. Retry closing, or turn off Keep traffic between launches in the workspace menu."))
                                    .show().await;
                                Vec::new()
                            }
                        }
                    } else { Vec::new() };
                    if stopped && let Err(message) = captures.save_after_stop().await {
                        stopped = false;
                        rfd::AsyncMessageDialog::new().set_parent(&window)
                            .set_title("Live traffic could not be saved")
                            .set_level(rfd::MessageLevel::Error)
                            .set_description(format!("{message}\n\nYour traffic is still available in the workbench."))
                            .show().await;
                    }
                    if stopped {
                        let mut removing = vec![window.label().to_owned()];
                        if last_workbench {
                            for (label, background) in window.app_handle().webview_windows() {
                                if label != window.label() && is_workbench(&label) {
                                    let claimed = state.named.begin_close(&label);
                                    if background.destroy().is_ok() {
                                        removing.push(label);
                                    } else {
                                        if claimed {
                                            state.named.cancel_close(&label);
                                        }
                                        stopped = false;
                                        break;
                                    }
                                }
                            }
                        }
                        if stopped && window.destroy().is_ok() {
                            for owned in &applications {
                                owned.disable_breakpoints().await;
                            }
                            for owned in transient {
                                if let Err(error) = owned.discard_traffic() {
                                    owned.record_diagnostic(
                                        DiagnosticLevel::Error,
                                        "desktop",
                                        "traffic-cache-cleanup-failed",
                                        &error.message,
                                    );
                                }
                            }
                            // Tauri queues destruction on the UI thread. Keep a
                            // concurrent reopen behind the removal of every workbench.
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                async {
                                    for label in removing {
                                        state.named.wait_for_window_removal(&label).await;
                                    }
                                },
                            ).await;
                            return;
                        }
                    }
                    state.named.cancel_close(window.label());
                    state.named.focused(window.label());
                    mcp::AgentState::start(window.app_handle());
                    let _ = window.set_title("Transmog — shutdown needs attention");
                });
            }
        })
        .build(tauri::generate_context!())
        .expect("Tauri desktop host failed to build");
    app.run(move |_app_handle, event| {
        if matches!(
            event,
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
        ) && let Err(error) = exit_host.restore_active_for_exit()
        {
            exit_application.record_diagnostic(
                DiagnosticLevel::Error,
                "desktop",
                "exit-proxy-recovery-failed",
                &error.to_string(),
            );
        }
    });
}

fn desktop_build_info() -> transmog_app::HostBuildInfo {
    serde_json::from_str(include_str!(concat!(
        env!("OUT_DIR"),
        "/host-build-info.json"
    )))
    .expect("generated desktop build metadata")
}

fn packaged_script_host() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let host = executable.with_file_name("transmog-script-host.exe");
    host.is_file().then_some(host)
}

fn packaged_preview_worker() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let worker = executable.with_file_name("transmog-preview-worker.exe");
    worker.is_file().then_some(worker)
}
fn preview_response(application: &Application, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let handle = preview_handle(request.uri().path());
    let preview = (request.method() == tauri::http::Method::GET)
        .then(|| handle.and_then(|handle| application.image_preview(&handle)))
        .flatten();
    let (status, content_type, body) = preview.map_or_else(
        || {
            (
                StatusCode::NOT_FOUND,
                "text/plain; charset=utf-8",
                b"preview unavailable".to_vec(),
            )
        },
        |(bytes, mime_type)| (StatusCode::OK, mime_type, bytes.as_ref().clone()),
    );
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_DISPOSITION, "inline")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        )
        .header(header::REFERRER_POLICY, "no-referrer")
        .header("cross-origin-resource-policy", "cross-origin")
        .body(body)
        .expect("fixed preview response headers must be valid")
}

fn preview_handle(path: &str) -> Option<String> {
    let decoded = percent_decode_str(path.strip_prefix('/')?)
        .decode_utf8()
        .ok()?;
    decoded
        .strip_prefix("preview/")
        .filter(|handle| !handle.is_empty() && !handle.contains('/'))
        .map(str::to_owned)
}

fn exit_for_maintenance_if_requested() {
    if let Some(exit_code) = maintenance_exit_code() {
        std::process::exit(exit_code);
    }
}

fn maintenance_exit_code() -> Option<i32> {
    if let Some(code) = transmog_host_windows::recovery_command_exit_code() {
        return Some(code);
    }
    if let Some(code) = crate::installed_updates::maintenance_exit_code() {
        return Some(code);
    }
    if let Some(code) = crate::loopback::maintenance_exit_code() {
        return Some(code);
    }
    if let Some(code) = crate::update_policy::preference_maintenance_exit_code() {
        return Some(code);
    }
    if let Some(code) = crate::updates::artifact_verification_exit_code() {
        return Some(code);
    }
    let uninstall = std::env::args_os().skip(1).find_map(|argument| {
        let argument = argument.to_string_lossy();
        match argument.as_ref() {
            "--prepare-update" => Some(false),
            "--uninstall-cleanup" => Some(true),
            _ => None,
        }
    })?;
    Some(if run_maintenance(uninstall).is_ok() {
        0
    } else {
        2
    })
}

fn run_maintenance(uninstall: bool) -> Result<(), ()> {
    let local_app_data = PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or(())?);
    if !local_app_data.is_absolute() {
        return Err(());
    }
    let state_root = local_app_data.join("Transmog");
    WindowsProxyIntegration::system(state_root.join("proxy-recovery-v1.json"))
        .recover_pending()
        .map_err(|_| ())?;
    if let Ok(executable) = std::env::current_exe() {
        for executable in [executable.with_file_name("transmog-cli.exe"), executable] {
            transmog_host_windows::ScheduledProxyRecovery::recover_for_executable(&executable)
                .map_err(|_| ())?;
        }
    }
    if !uninstall {
        return Ok(());
    }
    let ownership = OwnedCertificateRegistry::new(state_root.join("certificate-ownership-v1.json"));
    if let Some(sha256) = ownership.owned_thumbprint().map_err(|_| ())? {
        CurrentUserCertificateStore
            .remove(&sha256)
            .map_err(|_| ())?;
    }
    remove_owned_app_data(&state_root)?;
    if let Some(root) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(std::path::Path::to_owned))
    {
        // Retired binaries may still be mapped by an external MCP client. Their
        // deletion is best effort, just as it is during updates and startup.
        let _ = transmog_install_support::cleanup(&root);
    }
    Ok(())
}

fn remove_owned_app_data(state_root: &std::path::Path) -> Result<(), ()> {
    if state_root.file_name().and_then(|name| name.to_str()) != Some("Transmog") {
        return Err(());
    }
    remove_managed_ca_files(
        &state_root.join("interception-ca.pem"),
        &state_root.join("interception-ca.key"),
    )
    .map_err(|_| ())?;
    let entries = match std::fs::read_dir(state_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir())
            && matches!(
                entry.file_name().to_string_lossy().as_ref(),
                "body-cache-v1" | "response-assets-v1"
            )
        {
            std::fs::remove_dir_all(path).map_err(|_| ())?;
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let owned = matches!(
            name.as_ref(),
            "diagnostics.jsonl"
                | "diagnostics.jsonl.1"
                | "certificate-ownership-v1.json"
                | "proxy-recovery-v1.json"
                | "proxy-recovery-v1.lock"
                | "proxy-owner-v1.json"
                | "proxy-owner-v1.lock"
                | "mcp-access.json"
                | "mcp-workspace-access.json"
                | "mcp-endpoint.json"
        ) || is_owned_preference_generation(&name)
            || crate::update_policy::is_owned_update_file(&name)
            || matches!(
                name.as_ref(),
                "automation-v1.0.json"
                    | "automation-v1.1.json"
                    | "scripts-v1.0.json"
                    | "scripts-v1.1.json"
                    | "scripts-v1.lock"
            )
            || name.starts_with("certificate-ownership-v1.tmp-")
            || (name.starts_with(".transmog-proxy-") && name.ends_with(".tmp"))
            || (name.starts_with(".transmog-state-") && name.ends_with(".tmp"));
        if owned {
            std::fs::remove_file(path).map_err(|_| ())?;
        }
    }
    match std::fs::remove_dir(state_root) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(()),
    }
}

fn is_owned_preference_generation(name: &str) -> bool {
    let Some(remainder) = name.strip_prefix("preferences.") else {
        return false;
    };
    let generation = remainder
        .strip_suffix(".json")
        .or_else(|| remainder.strip_suffix(".json.corrupt"));
    generation
        .is_some_and(|value| value.len() == 20 && value.bytes().all(|byte| byte.is_ascii_digit()))
}

fn create_main_window(
    app: &tauri::AppHandle,
    label: &str,
    requested: Option<String>,
) -> tauri::Result<()> {
    let state = app.state::<DesktopState>();
    let (id, application) =
        tauri::async_runtime::block_on(state.named.load_workbench(requested, &state))
            .map_err(std::io::Error::other)?;
    let initial = application.product_state().window;
    let name = state
        .named
        .summaries()
        .1
        .into_iter()
        .find(|row| row.workspace_id == id)
        .map_or_default(|row| row.name);
    let window = build_workbench_window(app, label, &id, &name, Some(&initial))?;
    window.show().inspect_err(|_| {
        let _ = window.destroy();
    })?;
    state.named.focused(label);
    tauri::async_runtime::block_on(async {
        breakpoint_rules::restore_workbench_rules(&window, &application);
    });
    Ok(())
}

fn build_workbench_window(
    app: &tauri::AppHandle,
    label: &str,
    workspace_id: &str,
    name: &str,
    geometry: Option<&WindowState>,
) -> tauri::Result<tauri::WebviewWindow> {
    let state = app.state::<DesktopState>();
    state
        .named
        .bind(workspace_id, label)
        .map_err(std::io::Error::other)?;
    let url =
        tauri::Url::parse("transmog-ui://localhost/").expect("fixed application URL must parse");
    let window = WebviewWindowBuilder::new(app, label, WebviewUrl::CustomProtocol(url))
        .title(named_workspaces::title(name))
        .min_inner_size(760.0, 520.0)
        .visible(false)
        .data_directory(state.webview_data_path.clone())
        .on_navigation(is_allowed_navigation)
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        .build()
        .inspect_err(|_| state.named.unbind(label))?;
    if let Some(geometry) = geometry {
        restore_workbench_geometry(&window, geometry).inspect_err(|_| {
            let _ = window.destroy();
        })?;
    }
    debugger_workspace::install_shortcut(&window);
    state.named.watch_retention(workspace_id, window.clone());
    Ok(window)
}

fn restore_workbench_geometry(
    window: &tauri::WebviewWindow,
    initial: &WindowState,
) -> tauri::Result<()> {
    // WindowState stores physical pixels; builder geometry uses logical pixels.
    // Move to the saved monitor before sizing so its DPI applies, and finish
    // restoring the normal bounds before maximizing or showing the window.
    if let (Some(x), Some(y)) = (initial.x, initial.y) {
        window.set_position(tauri::PhysicalPosition::new(x, y))?;
    }
    window.set_size(tauri::PhysicalSize::new(initial.width, initial.height))?;
    recover_offscreen_workbench(window, initial)?;
    if initial.maximized {
        window.maximize()?;
    }
    Ok(())
}

fn recover_offscreen_workbench(
    window: &tauri::WebviewWindow,
    initial: &WindowState,
) -> tauri::Result<()> {
    use crate::window_geometry::{PhysicalBounds, recovery_monitor};

    // Missing geometry is not evidence that the restored window is off screen.
    let (Ok(position), Ok(size), Ok(monitors)) = (
        window.outer_position(),
        window.outer_size(),
        window.available_monitors(),
    ) else {
        return Ok(());
    };
    let bounds: Vec<_> = monitors
        .iter()
        .map(|monitor| PhysicalBounds {
            x: monitor.position().x,
            y: monitor.position().y,
            width: monitor.size().width,
            height: monitor.size().height,
        })
        .collect();
    let primary = window.primary_monitor().ok().flatten().and_then(|primary| {
        monitors.iter().position(|monitor| {
            monitor.position() == primary.position() && monitor.size() == primary.size()
        })
    });
    let Some(index) = recovery_monitor(
        PhysicalBounds {
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
        },
        &bounds,
        primary,
    ) else {
        return Ok(());
    };
    let monitor = &monitors[index];
    let work_area = monitor.work_area();
    let position = if work_area.size.width > 0 && work_area.size.height > 0 {
        work_area.position
    } else {
        *monitor.position()
    };
    // Anchor the title bar inside the work area even if the saved size is larger
    // than this display. Moving can change DPI, so restore the physical inner
    // size again on the destination before maximizing or showing the window.
    window.set_position(position)?;
    window.set_size(tauri::PhysicalSize::new(initial.width, initial.height))?;
    Ok(())
}

fn runtime_diagnostics() -> RuntimeDiagnostics {
    RuntimeDiagnostics {
        operating_system: format!("{} {}", std::env::consts::OS, std::env::consts::FAMILY),
        architecture: std::env::consts::ARCH.to_owned(),
        webview_version: tauri::webview_version().ok(),
    }
}

fn persist_window_state(application: &Application, window: &tauri::Window) {
    let mut geometry = application.product_state().window;
    let maximized = window.is_maximized().unwrap_or(false);
    geometry.maximized = maximized;
    if !maximized {
        if let Ok(size) = window.inner_size() {
            geometry.width = size.width;
            geometry.height = size.height;
        }
        if let Ok(position) = window.outer_position() {
            geometry.x = Some(position.x);
            geometry.y = Some(position.y);
        }
    }
    let _ = application.save_window_state(geometry);
}

fn is_allowed_navigation(url: &tauri::Url) -> bool {
    (url.scheme() == "transmog-ui" && url.host_str() == Some("localhost"))
        || (url.scheme() == "http" && url.host_str() == Some(UI_HOST))
}

fn into_tauri_response(result: Result<UiResponse, UiError>) -> Response<Vec<u8>> {
    let response = match result {
        Ok(response) => response,
        Err(_) => UiResponse {
            status: 500,
            content_type: "text/plain; charset=utf-8",
            cache_control: "no-store",
            content_security_policy: None,
            body: b"embedded UI unavailable".to_vec(),
        },
    };
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CONTENT_TYPE, response.content_type)
        .header(header::CACHE_CONTROL, response.cache_control)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header("cross-origin-opener-policy", "same-origin");
    if let Some(csp) = response.content_security_policy {
        builder = builder.header(header::CONTENT_SECURITY_POLICY, csp);
    }
    builder
        .body(response.body)
        .expect("fixed response headers must be valid")
}

#[cfg(test)]
mod tests {
    #[test]
    fn status_keeps_interrupted_host_recovery_visible_without_flagging_a_live_run() {
        use transmog_app::{AppConfig, AppLifecycle, Application, ProxyRoutingMode};
        let status = Application::new(AppConfig::default()).unwrap().status();
        for lifecycle in [
            AppLifecycle::Stopped,
            AppLifecycle::Failed,
            AppLifecycle::Running,
            AppLifecycle::Draining,
            AppLifecycle::Stopping,
        ] {
            let stopped_or_failed =
                matches!(lifecycle, AppLifecycle::Stopped | AppLifecycle::Failed);
            let mut input = status.clone();
            input.lifecycle = lifecycle;
            input.routing_mode = Some(ProxyRoutingMode::System);
            let system = super::with_host_recovery_status(input.clone(), || {
                assert!(
                    stopped_or_failed,
                    "Only check the journal for a recoverable run"
                );
                true
            });
            assert_eq!(system.host_restore_pending, stopped_or_failed);

            input.routing_mode = Some(ProxyRoutingMode::Manual);
            let manual = super::with_host_recovery_status(input.clone(), || true);
            assert!(manual.host_restore_pending);
            assert_eq!(manual.lifecycle, lifecycle);
            assert_eq!(manual.routing_mode, Some(ProxyRoutingMode::Manual));
            assert!(
                !super::with_host_recovery_status(input.clone(), || false).host_restore_pending
            );

            input.host_restore_pending = true;
            assert!(
                super::with_host_recovery_status(input, || unreachable!()).host_restore_pending
            );
        }
    }

    #[test]
    fn tunnel_mode_bootstrap_tolerates_unavailable_ownership_metadata() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ownership.json");
        std::fs::write(&path, b"malformed ownership").unwrap();
        let ownership = OwnedCertificateRegistry::new(path.clone());
        let skipped = bootstrap_certificate_state(
            &ownership,
            false,
            |_| None,
            |_| panic!("Malformed ownership must not access trust"),
        )
        .unwrap();
        assert!(skipped.error.is_some());
        assert_eq!(skipped.sha256, None);
        assert!(!skipped.trusted);
        assert!(bootstrap_certificate_state(&ownership, true, |_| None, |_| Ok(false)).is_err());
    }

    #[test]
    fn bootstrap_preserves_certificate_identity_when_windows_trust_is_unavailable() {
        let root = tempfile::tempdir().unwrap();
        let ownership = OwnedCertificateRegistry::new(root.path().join("ownership.json"));
        let thumbprint = "AB".repeat(32);
        ownership.claim(&thumbprint).unwrap();

        for decrypt in [true, false] {
            let unavailable = bootstrap_certificate_state(
                &ownership,
                decrypt,
                |_| None,
                |sha256| {
                    assert_eq!(sha256, thumbprint);
                    Err("Trust store unavailable".into())
                },
            )
            .unwrap();
            assert_eq!(unavailable.sha256.as_deref(), Some(thumbprint.as_str()));
            assert!(!unavailable.trusted);
            assert_eq!(
                unavailable.error.as_deref(),
                Some("Trust store unavailable")
            );
        }
    }

    #[test]
    fn bootstrap_rejects_replaced_managed_certificate_before_querying_windows_trust() {
        let directory = tempfile::tempdir().unwrap();
        let ownership = OwnedCertificateRegistry::new(directory.path().join("ownership.json"));
        let recorded = "AB".repeat(32);
        ownership.claim(&recorded).unwrap();
        let replacement = transmog_tls::ProxyCa::generate("Substitute CA fixture", 1).unwrap();
        let certificate = directory.path().join("ca.pem");
        let key = directory.path().join("ca.key");
        std::fs::write(&certificate, replacement.certificate_pem().unwrap()).unwrap();
        std::fs::write(&key, replacement.private_key_pem_pkcs8().unwrap()).unwrap();

        for inspect_key in [false, true] {
            let state = bootstrap_certificate_state(
                &ownership,
                inspect_key,
                |expected| managed_ca_key_error(&certificate, &key, inspect_key, expected),
                |_| panic!("Windows trust must be queried for the verified certificate"),
            )
            .unwrap();
            assert_eq!(state.sha256.as_deref(), Some(recorded.as_str()));
            assert!(!state.trusted);
            assert!(
                state
                    .material_error
                    .unwrap()
                    .contains("recorded Transmog certificate")
            );
        }
    }
    #[test]
    fn script_command_errors_explicitly_project_local_exception_details() {
        let exception = serde_json::from_value(serde_json::json!({
            "exception":{"name":"Error","message":"local-detail-canary","frames":[],"unavailable":false},
            "causes":[],"truncated":false
        })).unwrap();
        let error = transmog_app::AppError {
            category: transmog_app::ErrorCategory::InvalidInput,
            message: "safe status".into(),
            retryable: false,
            exception: Some(exception),
            logs: Vec::new(),
        };
        assert!(
            !serde_json::to_string(&error)
                .unwrap()
                .contains("local-detail-canary")
        );
        let view = serde_json::to_value(super::ScriptCommandError::from(error)).unwrap();
        assert_eq!(view["message"], "safe status");
        assert_eq!(
            view["exception"]["exception"]["message"],
            "local-detail-canary"
        );
    }
    use super::{
        OwnedCertificateRegistry, bootstrap_certificate_state, is_allowed_navigation,
        managed_ca_key_error, preview_handle, protect_managed_ca_key, remove_owned_app_data,
        reset_managed_ca, validate_proxy_trust,
    };

    #[tokio::test]
    async fn manual_client_routing_does_not_require_installing_a_test_root() {
        // A fresh fixture identity is never installed by this test.
        let root = tempfile::tempdir().unwrap();
        let application =
            transmog_app::Application::new(transmog_app::AppConfig::default()).unwrap();
        let identity = application
            .create_ca(transmog_app::CaCreateRequest {
                certificate_path: root.path().join("ca.pem"),
                private_key_path: root.path().join("ca.key"),
                common_name: "Manual routing fixture".to_owned(),
                validity_days: 1,
            })
            .await
            .unwrap();
        assert!(validate_proxy_trust(&identity.sha256, false).is_ok());
        assert!(validate_proxy_trust(&identity.sha256, true).is_err());
    }

    pub(super) async fn isolated_proxy_desktop(root: &std::path::Path) -> super::DesktopState {
        use super::{AppConfig, Application, Arc, DesktopState, WindowsProxyIntegration};
        use transmog_host_windows::{ProxySettings, ProxySettingsBackend, WindowsHostError};

        struct NoSystemProxy;
        impl ProxySettingsBackend for NoSystemProxy {
            fn read(&self) -> Result<ProxySettings, WindowsHostError> {
                panic!("The proxy fixture must not read system settings")
            }
            fn write(&self, _: &ProxySettings) -> Result<(), WindowsHostError> {
                panic!("The proxy fixture must not write system settings")
            }
            fn notify_changed(&self) -> Result<(), WindowsHostError> {
                panic!("The proxy fixture must not notify Windows of setting changes")
            }
        }

        let application = Application::new(AppConfig {
            host_build_info: Some(super::desktop_build_info()),
            diagnostics_log_path: Some(root.join("diagnostics.jsonl")),
            body_store: Some(transmog_app::BodyStoreConfig::product_default(
                root.join("body-cache"),
            )),
            ..AppConfig::default()
        })
        .unwrap();
        DesktopState {
            #[cfg(feature = "desktop-test-fixtures")]
            certificate_test_fixture: None,
            _client_certificate_controller: Arc::new(
                transmog_tls::windows_client_certificates::WindowsClientCertificateController::new(
                    transmog_app::ClientCertificatePolicy::default(),
                )
                .await
                .unwrap(),
            ),
            workspaces: Arc::default(),
            named: Arc::new(super::named_workspaces::NamedWorkspaces::load(
                root,
                application.clone(),
            )),
            webview_data_path: root.join("WebView2"),
            application,
            host: Arc::new(WindowsProxyIntegration::new(
                Arc::new(NoSystemProxy),
                root.join("proxy-recovery.json"),
            )),
            owned_certificate: OwnedCertificateRegistry::new(root.join("ownership.json")),
            certificate_operation: Arc::default(),
            loopback_operation: Arc::default(),
            ca_certificate_path: root.join("ca.pem"),
            ca_private_key_path: root.join("ca.key"),
            diagnostics_path: root.join("diagnostics.jsonl"),
            export_root: root.join("exports"),
            closing: Arc::default(),
        }
    }

    #[tokio::test]
    async fn queued_listener_start_cannot_restart_a_closing_workbench() {
        use super::{ProxyStartRequest, WorkspaceState, start_https_tunnels};

        let root = tempfile::tempdir().unwrap();
        let state = isolated_proxy_desktop(root.path()).await;
        state.application.save_proxy_routing(false).unwrap();
        state.named.bind("unnamed", "main").unwrap();
        state.named.focused("main");
        let invoking = WorkspaceState::resolve(&state, "main").unwrap();
        let operation = state.certificate_operation.lock().await;
        let mut start = std::pin::pin!(start_https_tunnels(ProxyStartRequest::default(), invoking));
        std::future::poll_fn(|cx| {
            assert!(start.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(state.named.begin_close("main"));
        drop(operation);
        assert_eq!(start.await.unwrap_err(), "This workbench is closing.");
        assert!(state.application.status().listener.is_none());

        state.named.unbind("main");
        state
            .named
            .bind("unnamed", &super::named_workspaces::next_window_label())
            .unwrap();
        assert!(WorkspaceState::resolve(&state, "main").is_err());
    }

    #[tokio::test]
    async fn shared_start_resumes_a_draining_manual_run_before_validating_the_next_mode() {
        use super::{AppLifecycle, CaCreateRequest, ProxyStartRequest, start_proxy_locked};
        use std::time::Duration;
        use tokio::{
            io::{AsyncReadExt as _, AsyncWriteExt as _},
            net::{TcpListener, TcpStream},
            time::timeout,
        };
        use transmog_app::ProxyRoutingMode;

        let root = tempfile::tempdir().unwrap();
        let state = isolated_proxy_desktop(root.path()).await;
        let request = ProxyStartRequest {
            ca_certificate_path: state.ca_certificate_path.clone(),
            ca_private_key_path: state.ca_private_key_path.clone(),
            ..ProxyStartRequest::default()
        };
        let ca = state
            .application
            .create_ca(CaCreateRequest {
                certificate_path: request.ca_certificate_path.clone(),
                private_key_path: request.ca_private_key_path.clone(),
                common_name: "Manual resume fixture".into(),
                validity_days: 1,
            })
            .await
            .unwrap();
        state.owned_certificate.claim(&ca.sha256).unwrap();
        state.application.save_proxy_routing(false).unwrap();
        let started = start_proxy_locked(request.clone(), &state).await.unwrap();
        let address = started.listener.as_deref().unwrap();

        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let mut client = TcpStream::connect(address).await.unwrap();
        client.write_all(format!("GET http://{origin_addr}/ HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let (mut upstream, _) = timeout(Duration::from_secs(5), origin.accept())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            state.application.stop_proxy().await.unwrap().lifecycle,
            AppLifecycle::Draining
        );
        state.application.save_proxy_routing(true).unwrap();
        let resumed = start_proxy_locked(request.clone(), &state).await.unwrap();
        assert_eq!(resumed.lifecycle, AppLifecycle::Running);
        assert_eq!(resumed.routing_mode, Some(ProxyRoutingMode::Manual));
        assert_eq!(resumed.listener.as_deref(), Some(address));
        assert_eq!(resumed.https_decryption, Some(true));

        upstream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone")
            .await
            .unwrap();
        let mut response = Vec::new();
        timeout(Duration::from_secs(5), client.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.ends_with(b"done"));
        state.application.shutdown().await.unwrap();
        assert!(
            start_proxy_locked(request, &state)
                .await
                .unwrap_err()
                .contains("Trust the Transmog interception certificate")
        );
    }

    #[test]
    fn certificate_reset_removes_the_exact_recorded_root_and_material() {
        let root = tempfile::tempdir().unwrap();
        let ownership = OwnedCertificateRegistry::new(root.path().join("ownership.json"));
        let sha256 = "AB".repeat(32);
        ownership.claim(&sha256).unwrap();
        let certificate = root.path().join("interception-ca.pem");
        let key = root.path().join("interception-ca.key");
        std::fs::write(&certificate, b"certificate").unwrap();
        std::fs::write(&key, b"key").unwrap();
        reset_managed_ca(&ownership, &certificate, &key, |expected| {
            assert_eq!(expected, sha256);
            assert!(certificate.is_file() && key.is_file());
            assert_eq!(ownership.owned_thumbprint().unwrap(), Some(sha256.clone()));
            Ok(())
        })
        .unwrap();
        assert!(!certificate.exists() && !key.exists());
        assert_eq!(ownership.owned_thumbprint().unwrap(), None);
    }

    #[test]
    fn certificate_reset_handles_legacy_and_partial_files_without_guessing_a_root() {
        for (has_certificate, has_key) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let root = tempfile::tempdir().unwrap();
            let ownership = OwnedCertificateRegistry::new(root.path().join("ownership.json"));
            let certificate = root.path().join("interception-ca.pem");
            let key = root.path().join("interception-ca.key");
            if has_certificate {
                std::fs::write(&certificate, b"legacy certificate").unwrap();
            }
            if has_key {
                std::fs::write(&key, b"legacy key").unwrap();
            }
            reset_managed_ca(&ownership, &certificate, &key, |_| {
                panic!("unrecorded roots must not be removed")
            })
            .unwrap();
            assert!(!certificate.exists() && !key.exists());
        }
    }

    #[test]
    fn certificate_reset_retains_material_and_identity_when_root_removal_fails() {
        let root = tempfile::tempdir().unwrap();
        let ownership = OwnedCertificateRegistry::new(root.path().join("ownership.json"));
        let sha256 = "CD".repeat(32);
        ownership.claim(&sha256).unwrap();
        let certificate = root.path().join("interception-ca.pem");
        let key = root.path().join("interception-ca.key");
        std::fs::write(&certificate, b"certificate").unwrap();
        std::fs::write(&key, b"key").unwrap();
        assert!(
            reset_managed_ca(&ownership, &certificate, &key, |_| {
                Err("store unavailable".to_owned())
            })
            .is_err()
        );
        assert!(certificate.is_file() && key.is_file());
        assert_eq!(ownership.owned_thumbprint().unwrap(), Some(sha256));
    }

    #[test]
    fn uninstall_retains_identity_and_key_when_a_ca_path_is_not_a_file() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("Transmog");
        std::fs::create_dir(&root).unwrap();
        let ownership = OwnedCertificateRegistry::new(root.join("certificate-ownership-v1.json"));
        let sha256 = "EF".repeat(32);
        ownership.claim(&sha256).unwrap();
        std::fs::create_dir(root.join("interception-ca.pem")).unwrap();
        std::fs::write(root.join("interception-ca.key"), b"key").unwrap();
        assert!(remove_owned_app_data(&root).is_err());
        assert!(root.join("interception-ca.key").is_file());
        assert_eq!(ownership.owned_thumbprint().unwrap(), Some(sha256));
    }

    #[test]
    fn navigation_is_limited_to_the_embedded_origin() {
        for allowed in [
            "transmog-ui://localhost/",
            "transmog-ui://localhost/app.js",
            "http://transmog-ui.localhost/",
        ] {
            assert!(is_allowed_navigation(&tauri::Url::parse(allowed).unwrap()));
        }
        for denied in [
            "https://transmog-ui.localhost/",
            "http://localhost/",
            "https://example.com/",
            "transmog-ui://attacker.invalid/",
        ] {
            assert!(!is_allowed_navigation(&tauri::Url::parse(denied).unwrap()));
        }
    }

    #[test]
    fn preview_handles_accept_direct_and_tauri_encoded_paths() {
        assert_eq!(
            preview_handle("/preview/opaque-handle_123").as_deref(),
            Some("opaque-handle_123")
        );
        assert_eq!(
            preview_handle("/preview%2Fopaque-handle_123").as_deref(),
            Some("opaque-handle_123")
        );
        assert_eq!(preview_handle("/preview%2Fnested%2Fhandle"), None);
        assert_eq!(preview_handle("/not-preview/opaque-handle_123"), None);
    }

    #[test]
    fn uninstall_cleanup_removes_only_declared_app_data() {
        let parent =
            std::env::temp_dir().join(format!("transmog-uninstall-test-{}", std::process::id()));
        let root = parent.join("Transmog");
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&root).unwrap();
        for name in [
            "diagnostics.jsonl",
            "diagnostics.jsonl.1",
            "certificate-ownership-v1.json",
            "scripts-v1.0.json",
            "scripts-v1.1.json",
            "scripts-v1.lock",
            "interception-ca.pem",
            "interception-ca.key",
            "preferences.00000000000000000001.json",
            "preferences.00000000000000000002.json.corrupt",
            ".transmog-state-00000000000000000003-1.tmp",
        ] {
            std::fs::write(root.join(name), b"owned").unwrap();
        }
        std::fs::write(root.join("preferences.user-notes.txt"), b"keep too").unwrap();
        std::fs::write(root.join("user-kept.txt"), b"keep").unwrap();
        std::fs::write(root.join("custom-ca.pem"), b"user certificate").unwrap();
        std::fs::write(root.join("custom-ca.key"), b"user key").unwrap();
        remove_owned_app_data(&root).unwrap();
        assert_eq!(std::fs::read(root.join("user-kept.txt")).unwrap(), b"keep");
        assert_eq!(
            std::fs::read(root.join("custom-ca.pem")).unwrap(),
            b"user certificate"
        );
        assert_eq!(
            std::fs::read(root.join("custom-ca.key")).unwrap(),
            b"user key"
        );
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 4);
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn tunnel_mode_bootstrap_and_startup_do_not_open_or_migrate_private_keys() {
        let root = tempfile::tempdir().unwrap();
        let certificate = root.path().join("ca.pem");
        let key = root.path().join("ca.key");
        for bytes in [
            b"malformed protected private key".as_slice(),
            b"-----BEGIN PRIVATE KEY-----\nlegacy invalid key\n-----END PRIVATE KEY-----\n"
                .as_slice(),
        ] {
            std::fs::write(&certificate, b"malformed public certificate").unwrap();
            std::fs::write(&key, bytes).unwrap();
            assert_eq!(managed_ca_key_error(&certificate, &key, false, None), None);
            protect_managed_ca_key(&certificate, &key, false).unwrap();
            assert_eq!(std::fs::read(&key).unwrap(), bytes);
            assert!(managed_ca_key_error(&certificate, &key, true, None).is_some());
            assert!(protect_managed_ca_key(&certificate, &key, true).is_err());
        }
        let ca = transmog_tls::ProxyCa::generate("Unmigrated tunnel-mode fixture", 2).unwrap();
        let legacy = ca.private_key_pem_pkcs8().unwrap();
        std::fs::write(&certificate, ca.certificate_pem().unwrap()).unwrap();
        std::fs::write(&key, &legacy).unwrap();
        protect_managed_ca_key(&certificate, &key, false).unwrap();
        assert_eq!(managed_ca_key_error(&certificate, &key, false, None), None);
        assert_eq!(std::fs::read(key).unwrap(), legacy);
    }
}
