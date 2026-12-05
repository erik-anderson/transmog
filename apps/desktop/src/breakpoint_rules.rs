use super::WorkspaceState;
use tauri::Emitter as _;
use transmog_app::{
    AppError, Application, BreakpointRearm, DiagnosticLevel, ErrorCategory,
    breakpoint_rules::{BreakpointPreview, BreakpointRule, BreakpointRuleBook, RuleAdmissionState},
};

pub(super) fn restore_rules(application: &Application) {
    if let Err(error) = application.restore_saved_breakpoint_rules() {
        application.record_diagnostic(
            DiagnosticLevel::Warning,
            "breakpoints",
            "restore-failed",
            &error.message,
        );
    }
}

pub(super) fn restore_workbench_rules(window: &tauri::WebviewWindow, application: &Application) {
    restore_rules(application);
    let _ = window.emit_to(window.label(), "breakpoint-rules-restored", ());
}

#[derive(serde::Serialize)]
pub(super) struct RuleUpdate {
    #[serde(flatten)]
    configuration: BreakpointRuleBook,
    #[serde(flatten)]
    admission: RuleAdmissionState,
}

impl From<(BreakpointRuleBook, RuleAdmissionState)> for RuleUpdate {
    fn from((configuration, admission): (BreakpointRuleBook, RuleAdmissionState)) -> Self {
        Self {
            configuration,
            admission,
        }
    }
}

pub(super) async fn run_command<T: Send + 'static>(
    command: impl FnOnce() -> T + Send + 'static,
) -> Result<T, AppError> {
    tauri::async_runtime::spawn_blocking(command)
        .await
        .map_err(|_| AppError {
            category: ErrorCategory::Unavailable,
            message: "The breakpoint operation could not complete.".into(),
            retryable: true,
            exception: None,
            logs: Vec::new(),
        })
}

async fn change_pausing(state: WorkspaceState, enabled: bool) -> Result<RuleUpdate, AppError> {
    let _lifecycle = state.certificate_operation.lock().await;
    state.require_open_workbench()?;
    let application = state.application.clone();
    run_command(move || {
        application
            .set_saved_breakpoint_pausing(enabled)
            .map(RuleUpdate::from)
    })
    .await?
}

#[derive(serde::Serialize)]
pub(super) struct BreakpointProcessInstance {
    name: String,
    pid: u32,
    instance: String,
}

#[tauri::command]
pub(super) async fn breakpoint_running_processes(
    _state: WorkspaceState,
) -> Result<Vec<BreakpointProcessInstance>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        transmog_client_identity::running_process_instances()
            .map(|processes| {
                processes
                    .into_iter()
                    .map(|process| BreakpointProcessInstance {
                        name: process.name,
                        pid: process.pid,
                        instance: process.instance,
                    })
                    .collect()
            })
            .map_err(|error| format!("Running processes are unavailable: {error}"))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub(super) async fn breakpoint_saved_response(
    correlation: transmog_app::BreakpointCorrelation,
    reference: String,
    state: WorkspaceState,
) -> Result<transmog_app::breakpoint_rules::SavedResponseDraft, AppError> {
    state
        .application
        .breakpoint_saved_response(&correlation, &reference)
        .await
}

#[tauri::command]
pub(super) async fn breakpoint_rules(
    state: WorkspaceState,
) -> Result<BreakpointRuleBook, AppError> {
    run_command(move || state.application.saved_breakpoint_rules()).await?
}

#[tauri::command]
pub(super) async fn save_breakpoint_rules(
    expected_revision: u64,
    rules: Vec<BreakpointRule>,
    timeout_ms: u64,
    state: WorkspaceState,
) -> Result<RuleUpdate, AppError> {
    let _lifecycle = state.certificate_operation.lock().await;
    state.require_open_workbench()?;
    let application = state.application.clone();
    run_command(move || {
        application
            .save_breakpoint_rules(expected_revision, rules, timeout_ms)
            .map(RuleUpdate::from)
    })
    .await?
}

#[tauri::command]
pub(super) async fn rearm_breakpoint_rule(
    id: String,
    expected_revision: u64,
    state: WorkspaceState,
) -> Result<BreakpointRearm, AppError> {
    run_command(move || {
        state
            .application
            .rearm_saved_desktop_breakpoint_rule(&id, expected_revision)
    })
    .await?
}

#[tauri::command]
pub(super) async fn preview_breakpoint_rule(
    rule: BreakpointRule,
    state: WorkspaceState,
) -> Result<BreakpointPreview, AppError> {
    state.application.preview_breakpoint_rule(rule).await
}

#[tauri::command]
pub(super) async fn resume_pausing_breakpoints(
    state: WorkspaceState,
) -> Result<RuleUpdate, AppError> {
    change_pausing(state, true).await
}

#[tauri::command]
pub(super) async fn stop_pausing_breakpoints(
    state: WorkspaceState,
) -> Result<RuleUpdate, AppError> {
    change_pausing(state, false).await
}
