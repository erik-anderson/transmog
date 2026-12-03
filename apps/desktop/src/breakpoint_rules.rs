use super::WorkspaceState;
use transmog_app::{
    AppError, BreakpointQueueStatus, BreakpointRearm,
    breakpoint_rules::{BreakpointPreview, BreakpointRule, BreakpointRuleBook},
};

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
pub(super) fn breakpoint_rules(state: WorkspaceState) -> Result<BreakpointRuleBook, AppError> {
    state.application.saved_breakpoint_rules()
}

#[tauri::command]
#[allow(clippy::unused_async)] // The interactive controller must be attached inside the runtime.
pub(super) async fn save_breakpoint_rules(
    expected_revision: u64,
    rules: Vec<BreakpointRule>,
    timeout_ms: u64,
    state: WorkspaceState,
) -> Result<BreakpointRuleBook, AppError> {
    state
        .application
        .save_breakpoint_rules(expected_revision, rules, timeout_ms)
}

#[tauri::command]
pub(super) fn rearm_breakpoint_rule(
    id: String,
    expected_revision: u64,
    state: WorkspaceState,
) -> Result<BreakpointRearm, AppError> {
    state
        .application
        .rearm_saved_desktop_breakpoint_rule(&id, expected_revision)
}

#[tauri::command]
pub(super) async fn preview_breakpoint_rule(
    rule: BreakpointRule,
    state: WorkspaceState,
) -> Result<BreakpointPreview, AppError> {
    state.application.preview_breakpoint_rule(rule).await
}

#[tauri::command]
#[allow(clippy::unused_async)] // A stopped controller can be attached by Resume.
pub(super) async fn resume_pausing_breakpoints(
    state: WorkspaceState,
) -> Result<BreakpointQueueStatus, AppError> {
    state.application.resume_saved_breakpoint_rules()
}
