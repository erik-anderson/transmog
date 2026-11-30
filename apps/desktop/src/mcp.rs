use super::{DesktopState, start_proxy_locked};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex},
};
use tauri::{Emitter as _, Manager as _, State};
use transmog_mcp::{
    AccessManager, AgentApplication, CallFuture, Error, GrantInput, LocalServer, ProxyHost, Scope,
};

#[path = "mcp_workspaces.rs"]
mod workspaces;

struct DesktopProxy(DesktopState);
impl ProxyHost for DesktopProxy {
    fn start(&self) -> CallFuture<'_> {
        Box::pin(async move {
            let _operation = self.0.certificate_operation.lock().await;
            let request = transmog_app::ProxyStartRequest {
                ca_certificate_path: self.0.ca_certificate_path.clone(),
                ca_private_key_path: self.0.ca_private_key_path.clone(),
                ..transmog_app::ProxyStartRequest::default()
            };
            let status = start_proxy_locked(request, &self.0)
                .await
                .map_err(|message| Error {
                    code: "proxy_start_failed",
                    message,
                })?;
            serde_json::to_value(status).map_err(|_| Error {
                code: "internal",
                message: "Proxy status could not be encoded.".into(),
            })
        })
    }
}

pub(super) struct AgentState {
    root: PathBuf,
    access: Result<AccessManager, Error>,
    adapter: Result<Arc<AgentApplication>, Error>,
    workspace_sessions: Result<Arc<workspaces::WorkspaceSessions>, Error>,
    desktop: DesktopState,
    listener: tokio::sync::Mutex<Option<LocalServer>>,
    closing: Arc<AtomicBool>,
    maintenance: Mutex<Option<tokio::task::JoinHandle<()>>>,
    notifications: Mutex<Option<tokio::task::JoinHandle<()>>>,
    failure: Mutex<Option<String>>,
}

impl AgentState {
    pub fn new(state: DesktopState, root: PathBuf) -> Self {
        let closing = Arc::clone(&state.closing);
        let access = AccessManager::open(Some(root.join("mcp-workspace-access.json")));
        let adapter = access.clone().and_then(|access| {
            AgentApplication::new(
                state.application.clone(),
                access,
                root.clone(),
                Arc::new(DesktopProxy(state.clone())),
            )
        });
        let workspace_sessions = adapter.clone().map(|adapter| {
            Arc::new(workspaces::WorkspaceSessions::new(
                state.clone(),
                root.clone(),
                adapter,
            ))
        });
        Self {
            root,
            access,
            adapter,
            workspace_sessions,
            desktop: state,
            listener: tokio::sync::Mutex::new(None),
            closing,
            maintenance: Mutex::new(None),
            notifications: Mutex::new(None),
            failure: Mutex::new(None),
        }
    }
    fn access(&self) -> Result<&AccessManager, Error> {
        self.access.as_ref().map_err(Clone::clone)
    }
    fn adapter(&self) -> Result<&Arc<AgentApplication>, Error> {
        self.adapter.as_ref().map_err(Clone::clone)
    }
    fn sessions(&self) -> Result<&workspaces::WorkspaceSessions, Error> {
        self.workspace_sessions.as_deref().map_err(Clone::clone)
    }
    pub fn start(app: &tauri::AppHandle) {
        let handle = app.clone();
        let worker = tauri::async_runtime::spawn(async move {
            let state = handle.state::<Self>();
            if let Ok(adapter) = state.adapter() {
                let mut maintenance = state
                    .maintenance
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if maintenance.is_none() {
                    *maintenance = Some(adapter.start_maintenance());
                }
                let mut notifications = state
                    .notifications
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if notifications.is_none() {
                    let mut rules_rx = adapter.subscribe_changes();
                    let mut access_rx = state.access().expect("adapter has access").subscribe();
                    let mut activity_rx = state
                        .access()
                        .expect("adapter has access")
                        .subscribe_activity();
                    let app = handle.clone();
                    *notifications = Some(tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                outcome=rules_rx.changed()=> {
                                    if outcome.is_err(){break;}
                                    let _ = app.emit("mcp-automation-changed", ());
                                },
                                outcome=access_rx.changed()=>{
                                    if outcome.is_err(){break;}
                                    let _ = app.emit("mcp-access-changed", ());
                                },
                                outcome=activity_rx.changed()=>{
                                    if outcome.is_err(){break;}
                                    let _ = app.emit("mcp-activity-changed", ());
                                },
                            }
                        }
                    }));
                }
            }
            if state.access().is_ok_and(|access| access.status().enabled)
                && let Err(error) = state.set_enabled(true).await
            {
                *state
                    .failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.message);
            }
        });
        // Startup owns its work through the application's runtime; it does not wait for UI hydration.
        drop(worker);
    }
    async fn set_enabled(&self, enabled: bool) -> Result<(), Error> {
        let mut listener = self.listener.lock().await;
        if enabled
            && (self.closing.load(Ordering::Acquire)
                || self.desktop.named.active_window().is_none())
        {
            return Err(Error {
                code: "unavailable",
                message: "Transmog is closing.".into(),
            });
        }
        let access = self.access()?;
        let adapter = self.adapter()?;
        let workspace_sessions = self.workspace_sessions.as_ref().map_err(Clone::clone)?;
        access.set_enabled(enabled)?;
        if !enabled {
            listener.take();
            workspace_sessions.end_all().await?;
        } else if listener.is_none() {
            workspace_sessions.open_session_registries();
            *listener = Some(
                LocalServer::start_for_instance(
                    self.root.clone(),
                    adapter.instance_id().into(),
                    access.clone(),
                    workspace_sessions.clone(),
                )
                .await?,
            );
        }
        *self
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }
    async fn status(&self, window: &tauri::WebviewWindow) -> Result<Value, Error> {
        let access = self.access()?.status();
        let adapter = self.adapter()?;
        let listener = self.listener.lock().await;
        let command = std::env::current_exe()
            .ok()
            .map(|path| path.with_file_name("transmog-cli.exe"));
        let mut status = adapter.management_status();
        let mut controls = Vec::new();
        let mut activity = Vec::new();
        let mut sessions = Vec::new();
        for adapter in self.sessions()?.active_adapters() {
            let current = adapter.management_status();
            controls.extend(
                current["controls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            activity.extend(
                current["activity"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            sessions.extend(
                current["sessions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
        status["controls"] = json!(controls);
        status["activity"] = json!(activity);
        status["sessions"] = json!(sessions);
        status["enabled"] = json!(access.enabled);
        status["grants"] = json!(access.grants);
        status["endpoint"] = json!(
            listener
                .as_ref()
                .map(|listener| format!("https://{}", listener.endpoint().address))
        );
        status["cliCommand"] = json!(command);
        // MCP clients may sanitize their subprocess environment. Carry the exact
        // desktop profile location explicitly so agent configuration can find it.
        status["cliEnvironment"] = json!({"LOCALAPPDATA":self.root.parent()});
        status["error"] = json!(
            self.failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        );
        status["temporaryRules"] = AgentApplication::temporary_rules(
            &self
                .desktop
                .workbench_application_for_label(window.label())
                .map_err(|error| Error {
                    code: "workspace_unavailable",
                    message: error.message,
                })?,
        );
        Ok(status)
    }
    fn validate_scope(&self, input: &GrantInput, label: &str) -> Result<(), Error> {
        let (_, inventory) = self.desktop.named.summaries();
        if input.workspace_ids.len() > 128
            || input
                .workspace_ids
                .iter()
                .any(|id| !inventory.iter().any(|row| &row.workspace_id == id))
        {
            return Err(Error {
                code: "invalid_input",
                message: "Choose available workspaces for this key.".into(),
            });
        }
        if let Scope::Requests { instance_id, .. } = &input.scope {
            if instance_id != self.adapter()?.instance_id() {
                return Err(Error {
                    code: "stale_instance",
                    message: "Refresh the selected-request scope after restarting Transmog.".into(),
                });
            }
            if input.workspace_ids.len() != 1
                || !self
                    .desktop
                    .named
                    .workspace_id(label)
                    .is_some_and(|id| input.workspace_ids.contains(&id))
            {
                return Err(Error {
                    code: "invalid_input",
                    message: "Choose the current workspace for selected-request access.".into(),
                });
            }
        }
        Ok(())
    }
    pub async fn shutdown(&self) -> Result<(), Error> {
        let mut listener = self.listener.lock().await;
        listener.take();
        if let Ok(access) = self.access() {
            access.clear_sensitive_access();
        }
        if let Ok(sessions) = &self.workspace_sessions {
            sessions.end_all().await?;
        }
        if let Some(notifications) = self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            notifications.abort();
        }
        if let Some(maintenance) = self
            .maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            maintenance.abort();
        }
        if let Ok(access) = self.access() {
            access.flush()?;
        }
        Ok(())
    }
}

#[tauri::command]
pub(super) fn mcp_summary(state: State<'_, AgentState>) -> Value {
    let adapters = state.sessions().map_or_else(
        |_| Vec::new(),
        workspaces::WorkspaceSessions::active_adapters,
    );
    let mut sessions = Vec::new();
    for app in &adapters {
        if let Some(items) = app.management_status()["sessions"].as_array() {
            sessions.extend(items.iter().cloned());
        }
    }
    json!({
        "enabled":state.access().is_ok_and(|access|access.status().enabled),
        "controls":adapters.iter().map(|adapter|adapter.active_control_count()).sum::<usize>(),
        "sensitiveRequests":state.access().map_or_else(|_|Vec::new(),AccessManager::sensitive_access_requests),
        "activeAgents":state.access().map_or_else(|_|Vec::new(),AccessManager::active_agents),
        "sessions":sessions,
        "capturePasswords":adapters.iter().flat_map(|adapter|adapter.pending_capture_passwords()).collect::<Vec<_>>(),
    })
}

#[tauri::command]
pub(super) async fn mcp_review_session(
    session_id: String,
    app: tauri::AppHandle,
) -> Result<String, Error> {
    let review = app
        .state::<AgentState>()
        .sessions()?
        .review_adapter(&session_id)?
        .review_session(&session_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        super::workspaces::review_agent_session(&app, review)
    })
    .await
    .map_err(|_| Error {
        code: "unavailable",
        message: "The review window could not be opened.".into(),
    })?
    .map_err(|error| Error {
        code: "unavailable",
        message: error.message,
    })
}
#[tauri::command]
pub(super) async fn mcp_end_session(
    session_id: String,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    state
        .sessions()?
        .review_adapter(&session_id)?
        .end_inspection_session(&session_id)
        .await?;
    Ok(mcp_summary(state))
}
#[tauri::command]
pub(super) async fn mcp_stop_listener(
    session_id: String,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    state
        .sessions()?
        .review_adapter(&session_id)?
        .stop_listener_from_desktop(&session_id)
        .await?;
    Ok(mcp_summary(state))
}
#[tauri::command]
pub(super) fn mcp_capture_password(
    session_id: String,
    operation_id: String,
    password: String,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    state
        .sessions()?
        .capture_password_adapter(&session_id, &operation_id)?
        .supply_capture_password(&session_id, &operation_id, password)?;
    Ok(mcp_summary(state))
}

fn review(
    window: &tauri::WebviewWindow,
    state: &DesktopState,
) -> Result<Arc<transmog_mcp::SessionReview>, Error> {
    state
        .workspaces
        .review(window.label())
        .ok_or_else(|| Error {
            code: "unavailable",
            message: "This window is not an agent session review.".into(),
        })
}
#[tauri::command]
pub(super) fn mcp_review_state(
    window: tauri::WebviewWindow,
    state: State<'_, DesktopState>,
) -> Value {
    state.workspaces.review(window.label()).map_or_else(
        || json!({"available":false}),
        |review| json!({"available":true,"name":review.name(),"accessEnded":review.access_ended()}),
    )
}
#[tauri::command]
pub(super) fn mcp_review_dirty(
    dirty: bool,
    window: tauri::WebviewWindow,
    state: State<'_, DesktopState>,
) -> Result<(), Error> {
    review(&window, &state)?.set_dirty(dirty);
    Ok(())
}
#[tauri::command]
pub(super) async fn mcp_review_publish(
    id: String,
    revision: u64,
    window: tauri::WebviewWindow,
    state: State<'_, DesktopState>,
) -> Result<Value, Error> {
    review(&window, &state)?.publish(&id, revision).await
}

#[tauri::command]
pub(super) async fn mcp_sensitive_decide(
    id: String,
    choice: String,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    state.access()?.decide_sensitive_access(&id, &choice)?;
    state.sessions()?.reconcile(state.access()?).await?;
    Ok(mcp_summary(state))
}

#[tauri::command]
pub(super) async fn mcp_sensitive_revoke(
    id: String,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    state.access()?.revoke_sensitive_access(&id)?;
    state.sessions()?.reconcile(state.access()?).await?;
    Ok(mcp_summary(state))
}

#[tauri::command]
pub(super) async fn mcp_status(
    window: tauri::WebviewWindow,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    state.status(&window).await
}

#[tauri::command]
pub(super) async fn mcp_set_enabled(
    enabled: bool,
    window: tauri::WebviewWindow,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    if let Err(error) = state.set_enabled(enabled).await {
        *state
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.message.clone());
        return Err(error);
    }
    state.status(&window).await
}

#[tauri::command]
pub(super) async fn mcp_create_key(
    input: GrantInput,
    window: tauri::WebviewWindow,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    state.validate_scope(&input, window.label())?;
    let (grant, key) = state.access()?.create(input)?;
    Ok(json!({"grant":grant,"key":key.expose(),"status":state.status(&window).await?}))
}

#[tauri::command]
pub(super) fn mcp_configuration_key(
    id: String,
    revision: u64,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    let key = state.access()?.configuration_key(&id, revision)?;
    Ok(json!({"key":key.expose()}))
}

#[tauri::command]
pub(super) async fn mcp_update_key(
    id: String,
    revision: u64,
    input: GrantInput,
    window: tauri::WebviewWindow,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    state.validate_scope(&input, window.label())?;
    state.access()?.update(&id, revision, input)?;
    state.sessions()?.reconcile(state.access()?).await?;
    state.status(&window).await
}

#[tauri::command]
pub(super) async fn mcp_replace_key(
    id: String,
    revision: u64,
    window: tauri::WebviewWindow,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    let key = state.access()?.replace(&id, revision)?;
    // The replacement is already durable. Always deliver its configuration key, even
    // when temporary-effect cleanup fails; maintenance will retry that cleanup.
    if let Err(error) = state.sessions()?.reconcile(state.access()?).await {
        *state
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.message);
    }
    Ok(json!({"key":key.expose(),"status":state.status(&window).await?}))
}

#[tauri::command]
pub(super) async fn mcp_revoke_key(
    id: Option<String>,
    revision: Option<u64>,
    window: tauri::WebviewWindow,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    let target = match (id.as_deref(), revision) {
        (Some(id), Some(revision)) => Some((id, revision)),
        (None, None) => None,
        _ => {
            return Err(Error {
                code: "invalid_input",
                message: "Choose a current key revision.".into(),
            });
        }
    };
    state.access()?.revoke(target)?;
    state.sessions()?.reconcile(state.access()?).await?;
    state.status(&window).await
}

#[tauri::command]
pub(super) async fn mcp_remove_key(
    id: String,
    revision: u64,
    window: tauri::WebviewWindow,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    state.access()?.remove(&id, revision)?;
    state.status(&window).await
}

#[tauri::command]
pub(super) async fn mcp_end_control(
    id: String,
    window: tauri::WebviewWindow,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    for adapter in state.sessions()?.active_adapters() {
        adapter.end_from_desktop(&id).await?;
    }
    state.status(&window).await
}

#[tauri::command]
pub(super) async fn mcp_keep_rule(
    id: String,
    revision: u64,
    window: tauri::WebviewWindow,
    state: State<'_, AgentState>,
) -> Result<Value, Error> {
    let workspace = state
        .desktop
        .named
        .workspace_id(window.label())
        .ok_or_else(|| Error {
            code: "unavailable",
            message: "The workspace is no longer available.".into(),
        })?;
    let adapter = state.sessions()?.adapter(&workspace).await?;
    adapter.keep_rule(&id, revision).await?;
    state.status(&window).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_mcp_enable_cannot_restart_the_endpoint_after_the_last_workbench_hides() {
        let profile = tempfile::tempdir().unwrap();
        let desktop = super::super::tests::isolated_proxy_desktop(profile.path()).await;
        desktop.named.bind("unnamed", "main").unwrap();
        desktop.named.focused("main");
        let agents = AgentState::new(desktop.clone(), profile.path().into());
        let listener = agents.listener.lock().await;
        let mut enable = std::pin::pin!(agents.set_enabled(true));
        std::future::poll_fn(|cx| {
            assert!(enable.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        desktop.named.hide("main");
        drop(listener);
        assert_eq!(enable.await.unwrap_err().code, "unavailable");
        assert!(!agents.access().unwrap().status().enabled);
        assert!(agents.listener.lock().await.is_none());
    }
}
