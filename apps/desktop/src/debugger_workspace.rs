//! One debugger controller with acknowledged dock/window ownership transfer.
use super::DesktopState;
#[path = "debugger_workspace/presentation.rs"]
mod presentation;
use presentation::{DebuggerLayout, Presentation};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{collections::HashMap, sync::Mutex, time::Duration};
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
use tauri::{Emitter, Manager, WebviewWindowBuilder, utils::config::WebviewUrl};
use transmog_app::{
    Application, DebugAction, DebugSessionView, DebuggerWorkspaceView, WorkspaceBreakpoint,
};

/// Browser accelerators can consume F12 before the DOM receives a key event.
pub(super) fn install_shortcut(window: &tauri::WebviewWindow) {
    let app = window.app_handle().clone();
    let label = window.label().to_owned();
    let _ = window.with_webview(move |native| {
        let events = app.clone();
        let target = label.clone();
        if let Err(error) = transmog_webview_preview_windows::reserve_debugger_toggle(
            &native.controller(),
            move || {
                let _ = events.emit_to(&target, "debugger-toggle", ());
            },
        ) {
            let _ = app.emit_to(&label, "debugger-access-error", error.to_string());
        }
    });
}

#[derive(Default)]
pub(super) struct DebuggerWindows(
    Mutex<HashMap<String, Entry>>,
    AtomicBool,
    Mutex<HashMap<String, Presentation>>,
    // Session-only drafts and transcript; never written to layout preferences.
    Mutex<HashMap<String, serde_json::Value>>,
);
struct Entry {
    paused: std::collections::BTreeSet<String>,
    application: Application,
    surface: String,
    placement: String,
    pending: Option<(String, String, u64)>,
    generation: u64,
    view_state: serde_json::Value,
}
impl Entry {
    fn accepts(&self, surface: &str, generation: u64) -> bool {
        self.generation == generation
            && self.pending.as_ref().map_or_else(
                || self.surface == surface,
                |pending| pending.0 == surface && pending.2 == generation,
            )
    }
    fn cancel_pending(&mut self) -> Option<String> {
        let pending = self.pending.take()?;
        self.generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        Some(pending.0)
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReadyView {
    #[serde(flatten)]
    workspace: DebuggerWorkspaceView,
    view_state: serde_json::Value,
    layout: DebuggerLayout,
    watches: Vec<String>,
    can_open_scripts: bool,
}
impl DebuggerWindows {
    fn owner(&self, surface: &str) -> String {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|(owner, entry)| {
                owner.as_str() == surface
                    || entry.surface == surface
                    || entry
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.0 == surface)
            })
            .map_or_else(|| surface.to_owned(), |(owner, _)| owner.clone())
    }
    pub fn forget_layout(&self, label: &str) {
        self.2.lock().unwrap().remove(label);
        self.3.lock().unwrap().remove(label);
    }
    fn placement(&self, owner: &str) -> String {
        self.2
            .lock()
            .unwrap()
            .get(owner)
            .map_or_else(|| "window".into(), |value| value.placement.clone())
    }
    fn remember(&self, owner: &str, entry: &Entry) {
        if entry.placement != "closed" {
            self.2
                .lock()
                .unwrap()
                .entry(owner.into())
                .or_default()
                .placement
                .clone_from(&entry.placement);
        }
    }
    pub fn contains(&self, label: &str) -> bool {
        label.starts_with("debugger-") && self.application(label).is_some()
    }
    pub fn application(&self, label: &str) -> Option<Application> {
        self.0
            .lock()
            .ok()?
            .values()
            .find(|entry| {
                entry.surface == label || entry.pending.as_ref().is_some_and(|p| p.0 == label)
            })
            .map(|entry| entry.application.clone())
    }
    pub fn release(&self, label: &str, app: &tauri::AppHandle) {
        self.release_surface(label, app, true);
    }
    pub fn release_on_navigation(&self, label: &str, app: &tauri::AppHandle) {
        // A destination's initial navigation precedes its acknowledgment.
        self.release_surface(label, app, false);
    }
    fn release_surface(&self, label: &str, app: &tauri::AppHandle, cancel_pending: bool) {
        let pending: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(owner, entry)| {
                cancel_pending
                    && owner.as_str() != label
                    && entry.surface != label
                    && entry
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.0 == label)
            })
            .map(|(owner, entry)| (owner.clone(), entry.generation))
            .collect();
        for (owner, generation) in pending {
            rollback(app, &owner, generation);
        }
        let removed: Vec<_> = {
            let mut entries = self.0.lock().unwrap();
            let owners: Vec<_> = entries
                .iter()
                .filter(|(owner, entry)| owner.as_str() == label || entry.surface == label)
                .map(|(owner, _)| owner.clone())
                .collect();
            let removed: Vec<_> = owners
                .into_iter()
                .filter_map(|owner| entries.remove(&owner).map(|entry| (owner, entry)))
                .collect();
            for (owner, entry) in &removed {
                self.remember(owner, entry);
                let _ = entry.application.close_debugger_workspace();
                let _ = app.emit_to(owner.as_str(), "debugger-placement", "closed");
            }
            removed
        };
        for (_, entry) in removed {
            for surface in
                std::iter::once(entry.surface).chain(entry.pending.map(|pending| pending.0))
            {
                if surface.starts_with("debugger-")
                    && surface != label
                    && let Some(child) = app.get_webview_window(&surface)
                {
                    let _ = child.destroy();
                }
            }
        }
    }
    fn retire(
        &self,
        owner: &str,
        app: &tauri::AppHandle,
        application: &Application,
    ) -> Result<Option<Entry>, String> {
        // Closing ownership and its UI notification precede every subsequent Open.
        // Destroy native windows afterward, outside this lock, since destruction
        // itself calls release through the native window event handler.
        let mut entries = self.0.lock().unwrap();
        let previous = entries.remove(owner);
        if let Some(entry) = &previous {
            self.remember(owner, entry);
        }
        application
            .close_debugger_workspace()
            .map_err(|error| error.message)?;
        app.emit_to(owner, "debugger-placement", "closed")
            .map_err(|error| error.to_string())?;
        Ok(previous)
    }
}
pub(super) fn command_allowed(command: &str) -> bool {
    matches!(
        command,
        "place_debugger"
            | "open_debugger"
            | "toggle_debugger"
            | "debugger_seen"
            | "debugger_layout"
            | "debugger_watches"
            | "debugger_view_state"
            | "acknowledge_debugger"
            | "debugger_workspace"
            | "debugger_file"
            | "debugger_breakpoint_positions"
            | "workspace_breakpoints"
            | "workspace_debug_session"
            | "workspace_debug_request"
            | "workspace_debug_command"
            | "workspace_skip_pauses"
            | "workspace_pause_next"
            | "scratch_console"
            | "reset_scratch_console"
            | "debugger_open_scripts"
            | "workspace_restart"
    )
}
/// Root entry points await the surface handshake before starting user code.
pub(super) async fn ensure_ready(window: &tauri::WebviewWindow) -> Result<Application, String> {
    let app = window.app_handle().clone();
    let owner = {
        let windows = app.state::<DebuggerWindows>();
        let entries = windows.0.lock().unwrap();
        entries
            .iter()
            .find(|(owner, entry)| {
                owner.as_str() == window.label()
                    || entry.surface == window.label()
                    || entry
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.0 == window.label())
            })
            .map_or_else(|| window.label().to_owned(), |(owner, _)| owner.clone())
    };
    let exists = app
        .state::<DebuggerWindows>()
        .0
        .lock()
        .unwrap()
        .contains_key(&owner);
    if !exists {
        place_debugger(
            app.state::<DebuggerWindows>().placement(&owner),
            None,
            window.clone(),
            app.clone(),
            window.state::<DesktopState>(),
        )
        .await?;
    }
    let started = std::time::Instant::now();
    loop {
        {
            let windows = app.state::<DebuggerWindows>();
            let entries = windows.0.lock().unwrap();
            let entry = entries.get(&owner).ok_or("Debugger opening was canceled")?;
            if entry.pending.is_none() && entry.placement != "closed" {
                if let Some(surface) = app.get_webview_window(&entry.surface) {
                    let _ = surface.unminimize();
                    let _ = surface.show();
                    let _ = surface.set_focus();
                }
                let _ = app.emit_to(&entry.surface, "debugger-focus", ());
                return Ok(entry.application.clone());
            }
        }
        if started.elapsed() >= Duration::from_secs(30) {
            return Err("Debugger did not become ready".into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
#[tauri::command]
pub(super) async fn open_debugger(window: tauri::WebviewWindow) -> Result<(), String> {
    ensure_ready(&window).await.map(|_| ())
}
/// Session visibility follows successful opens, independently of surface lifetime.
#[tauri::command]
pub(super) fn debugger_seen(window: tauri::WebviewWindow) -> bool {
    window.state::<DebuggerWindows>().1.load(Ordering::Acquire)
}
#[tauri::command]
pub(super) async fn toggle_debugger(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, DesktopState>,
) -> Result<(), String> {
    let active = app
        .state::<DebuggerWindows>()
        .0
        .lock()
        .unwrap()
        .iter()
        .find(|(owner, entry)| {
            owner.as_str() == window.label()
                || entry.surface == window.label()
                || entry
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.0 == window.label())
        })
        .map(|(owner, entry)| (owner.clone(), entry.application.clone()));
    if let Some((owner, application)) = active {
        let windows = app.state::<DebuggerWindows>();
        // F12 closes the whole workspace, including an unacknowledged destination.
        // Explicit destination cancellation still restores its source surface.
        return destroy_surfaces(&app, windows.retire(&owner, &app, &application)?);
    }
    let placement = app.state::<DebuggerWindows>().placement(window.label());
    place_debugger(placement, None, window, app, state).await
}
pub(super) fn opening_error(message: String) -> transmog_app::AppError {
    transmog_app::AppError {
        category: transmog_app::ErrorCategory::Conflict,
        message: message.chars().take(512).collect(),
        retryable: false,
        exception: None,
        logs: Vec::new(),
    }
}
fn controlled(window: &tauri::WebviewWindow, pending: bool) -> Result<Application, String> {
    window
        .state::<DebuggerWindows>()
        .0
        .lock()
        .unwrap()
        .values()
        .find(|entry| {
            entry.surface == window.label()
                || pending
                    && entry
                        .pending
                        .as_ref()
                        .is_some_and(|p| p.0 == window.label())
        })
        .map(|entry| entry.application.clone())
        .ok_or_else(|| "Debugger is controlled by another surface".into())
}
#[tauri::command]
pub(super) async fn place_debugger(
    placement: String,
    view_state: Option<serde_json::Value>,
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, DesktopState>,
) -> Result<(), String> {
    if !["window", "bottom", "right", "closed"].contains(&placement.as_str()) {
        return Err("Unknown debugger placement".into());
    }
    let supplied_state = view_state.is_some();
    let mut view_state = view_state.unwrap_or(serde_json::Value::Null);
    validate_view_state(&view_state)?;
    let windows = app.state::<DebuggerWindows>();
    let owner = windows.owner(window.label());
    if !supplied_state {
        view_state = windows
            .3
            .lock()
            .unwrap()
            .get(&owner)
            .cloned()
            .unwrap_or_default();
    }
    let application = if window.label().starts_with("debugger-") {
        controlled(&window, placement == "closed")?
    } else {
        state.window_application(&window).map_err(|e| e.message)?
    };
    let child = windows
        .0
        .lock()
        .unwrap()
        .get(&owner)
        .filter(|entry| entry.placement == "window")
        .map_or_else(
            || {
                format!(
                    "debugger-{owner}-{}",
                    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
                )
            },
            |entry| entry.surface.clone(),
        );
    if placement == "closed" {
        if supplied_state {
            windows.3.lock().unwrap().insert(owner.clone(), view_state);
        }
        return close_debugger(&windows, &owner, &window, &app, &application);
    }
    let destination = if placement == "window" {
        child.clone()
    } else {
        owner.clone()
    };
    let generation = {
        let mut entries = windows.0.lock().unwrap();
        let entry = entries.entry(owner.clone()).or_insert_with(|| Entry {
            paused: std::collections::BTreeSet::new(),
            application,
            surface: owner.clone(),
            placement: "closed".into(),
            pending: None,
            generation: 0,
            view_state: serde_json::Value::Null,
        });
        if entry.pending.is_some() {
            return Err("Debugger is moving. Wait for it to finish.".into());
        }
        if entry.surface == destination && entry.placement != "closed" {
            let _ = app.emit_to(&entry.surface, "debugger-moving", false);
            entry.placement.clone_from(&placement);
            drop(entries);
            if destination == owner {
                app.emit_to(&owner, "debugger-placement", &placement)
                    .map_err(|e| e.to_string())?;
            } else if let Some(surface) = app.get_webview_window(&destination) {
                surface.unminimize().map_err(|e| e.to_string())?;
                surface.show().map_err(|e| e.to_string())?;
                surface.set_focus().map_err(|e| e.to_string())?;
            }
            return Ok(());
        }
        entry.generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        entry.view_state = view_state;
        entry.pending = Some((destination.clone(), placement.clone(), entry.generation));
        let _ = app.emit_to(&entry.surface, "debugger-moving", true);
        entry.generation
    };
    let result = if placement == "window" {
        create_window(app.clone(), child.clone()).await
    } else {
        app.emit_to(&owner, "debugger-placement", &placement)
            .map_err(|e| e.to_string())
    };
    if result.is_err() {
        rollback(&app, &owner, generation);
        return result;
    }
    validate_destination(&windows, &app, &owner, &destination, generation, &placement)?;
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        rollback(&app, &owner, generation);
    });
    Ok(())
}
fn close_debugger(
    windows: &DebuggerWindows,
    owner: &str,
    window: &tauri::WebviewWindow,
    app: &tauri::AppHandle,
    application: &Application,
) -> Result<(), String> {
    let pending = windows
        .0
        .lock()
        .unwrap()
        .get(owner)
        .filter(|entry| {
            entry.surface != window.label()
                && entry
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.0 == window.label())
        })
        .map(|entry| entry.generation);
    if let Some(generation) = pending {
        rollback(app, owner, generation);
        return Ok(());
    }
    destroy_surfaces(app, windows.retire(owner, app, application)?)
}
fn validate_destination(
    windows: &DebuggerWindows,
    app: &tauri::AppHandle,
    owner: &str,
    destination: &str,
    generation: u64,
    placement: &str,
) -> Result<(), String> {
    let current = windows
        .0
        .lock()
        .unwrap()
        .get(owner)
        .is_some_and(|entry| entry.accepts(destination, generation));
    if !current {
        if placement == "window"
            && let Some(child) = app.get_webview_window(destination)
        {
            let _ = child.destroy();
        }
        return Err("Debugger opening was canceled".into());
    }
    Ok(())
}
fn rollback(app: &tauri::AppHandle, owner: &str, generation: u64) {
    let windows = app.state::<DebuggerWindows>();
    let recovery = {
        let mut entries = windows.0.lock().unwrap();
        let recovery = entries.get_mut(owner).and_then(|entry| {
            if entry.pending.as_ref().is_some_and(|p| p.2 == generation) {
                let pending = entry.cancel_pending().unwrap();
                Some((
                    pending,
                    entry.placement.clone(),
                    entry.application.clone(),
                    entry.surface.clone(),
                ))
            } else {
                None
            }
        });
        if recovery
            .as_ref()
            .is_some_and(|(_, placement, _, _)| placement == "closed")
        {
            entries.remove(owner);
            if let Some((_, _, application, _)) = &recovery {
                let _ = application.close_debugger_workspace();
            }
        }
        if let Some((_, placement, _, surface)) = &recovery {
            let _ = app.emit_to(surface.as_str(), "debugger-moving", false);
            let _ = app.emit_to(owner, "debugger-placement", placement);
        }
        recovery
    };
    if let Some((pending, _, _, _)) = recovery
        && pending.starts_with("debugger-")
        && let Some(child) = app.get_webview_window(&pending)
    {
        let _ = child.destroy();
    }
}
#[tauri::command]
pub(super) async fn acknowledge_debugger(
    window: tauri::WebviewWindow,
) -> Result<ReadyView, String> {
    let (owner, application, placement, previous, generation, view_state) = {
        let windows = window.state::<DebuggerWindows>();
        let entries = windows.0.lock().unwrap();
        let (owner, entry) = entries
            .iter()
            .find(|(_, entry)| {
                entry
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.0 == window.label())
                    || entry.surface == window.label()
            })
            .ok_or("Debugger handoff expired")?;
        let placement = entry
            .pending
            .as_ref()
            .map_or_else(|| entry.placement.clone(), |p| p.1.clone());
        (
            owner.clone(),
            entry.application.clone(),
            placement,
            entry.surface.clone(),
            entry.generation,
            entry.view_state.clone(),
        )
    };
    let task_app = application.clone();
    let workspace = tauri::async_runtime::spawn_blocking(move || {
        task_app.open_debugger_workspace().map_err(|e| e.message)
    })
    .await
    .map_err(|e| e.to_string())??;
    let app = window.app_handle();
    {
        let windows = window.state::<DebuggerWindows>();
        let mut entries = windows.0.lock().unwrap();
        let Some(entry) = entries.get_mut(&owner) else {
            // Keep reopen serialized until the orphan's attachment is retired.
            // Otherwise this close could race a fresh surface's successful Open.
            let _ = application.close_debugger_workspace();
            return Err("Debugger handoff expired".into());
        };
        if !entry.accepts(window.label(), generation) {
            return Err("Debugger handoff superseded".into());
        }
        if placement == "window" {
            window.show().map_err(|e| e.to_string())?;
            window.set_focus().map_err(|e| e.to_string())?;
        }
        entry.surface = window.label().into();
        entry.pending = None;
        entry.placement.clone_from(&placement);
    }
    window
        .state::<DebuggerWindows>()
        .1
        .store(true, Ordering::Release);
    app.emit("debugger-opened", true)
        .map_err(|error| error.to_string())?;
    if placement == "window" {
        app.emit_to(&owner, "debugger-placement", "window")
            .map_err(|e| e.to_string())?;
    }
    if previous != window.label()
        && previous.starts_with("debugger-")
        && let Some(old) = app.get_webview_window(&previous)
    {
        let _ = old.destroy();
    }
    Ok(ReadyView {
        can_open_scripts: scripts_workbench(app, &owner).is_some(),
        workspace,
        view_state,
        layout: debugger_layout(None, window.clone())?,
        watches: debugger_watches(None, window)?,
    })
}
#[tauri::command]
pub(super) fn debugger_workspace(window: tauri::WebviewWindow) -> Result<ReadyView, String> {
    let workspace = controlled(&window, true)?
        .debugger_workspace()
        .map_err(|e| e.message)?;
    let owner = window.state::<DebuggerWindows>().owner(window.label());
    Ok(ReadyView {
        can_open_scripts: scripts_workbench(window.app_handle(), &owner).is_some(),
        workspace,
        view_state: serde_json::Value::Null,
        layout: debugger_layout(None, window.clone())?,
        watches: debugger_watches(None, window)?,
    })
}
/// Keeps bounded presentation state across every native close path.
fn validate_view_state(view_state: &serde_json::Value) -> Result<(), String> {
    if serde_json::to_vec(view_state)
        .map_err(|e| e.to_string())?
        .len()
        > 2 * 1024 * 1024
    {
        return Err("Debugger view state is too large".into());
    }
    Ok(())
}
#[tauri::command]
pub(super) fn debugger_view_state(
    view_state: serde_json::Value,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    validate_view_state(&view_state)?;
    let windows = window.state::<DebuggerWindows>();
    let entries = windows.0.lock().unwrap();
    let owner = presentation_owner(&entries, window.label(), false)?;
    windows.3.lock().unwrap().insert(owner, view_state);
    Ok(())
}
#[tauri::command]
pub(super) fn debugger_layout(
    layout: Option<DebuggerLayout>,
    window: tauri::WebviewWindow,
) -> Result<DebuggerLayout, String> {
    controlled(&window, layout.is_none())?;
    let windows = window.state::<DebuggerWindows>();
    let entries = windows.0.lock().unwrap();
    let owner = presentation_owner(&entries, window.label(), layout.is_none())?;
    let mut remembered = windows.2.lock().unwrap();
    let presentation = remembered.entry(owner).or_default();
    if let Some(layout) = layout {
        if !layout.valid() {
            return Err("Invalid debugger layout".into());
        }
        presentation.layout = layout;
    }
    Ok(presentation.layout.clone())
}
#[tauri::command]
pub(super) fn debugger_watches(
    expressions: Option<Vec<String>>,
    window: tauri::WebviewWindow,
) -> Result<Vec<String>, String> {
    controlled(&window, expressions.is_none())?;
    let windows = window.state::<DebuggerWindows>();
    // Keep authority stable until the presentation mutation is committed.
    let entries = windows.0.lock().unwrap();
    let owner = presentation_owner(&entries, window.label(), expressions.is_none())?;
    let mut remembered = windows.2.lock().unwrap();
    let presentation = remembered.entry(owner).or_default();
    if let Some(expressions) = expressions {
        if !presentation::valid_watches(&expressions) {
            return Err("Invalid watch expressions".into());
        }
        presentation.watches = expressions;
    }
    Ok(presentation.watches.clone())
}
fn presentation_owner(
    entries: &HashMap<String, Entry>,
    surface: &str,
    pending: bool,
) -> Result<String, String> {
    entries
        .iter()
        .find(|(_, entry)| {
            entry.surface == surface
                || pending
                    && entry
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.0 == surface)
        })
        .map(|(owner, _)| owner.clone())
        .ok_or_else(|| "Debugger surface is unavailable".into())
}
#[tauri::command]
pub(super) fn debugger_file(
    id: String,
    artifact: String,
    window: tauri::WebviewWindow,
) -> Result<String, String> {
    controlled(&window, true)?
        .debugger_file(&id, &artifact)
        .map_err(|e| e.message)
}
#[tauri::command]
pub(super) fn workspace_breakpoints(
    points: Vec<WorkspaceBreakpoint>,
    removed: Vec<WorkspaceBreakpoint>,
    window: tauri::WebviewWindow,
) -> Result<Vec<WorkspaceBreakpoint>, String> {
    controlled(&window, false)?
        .edit_workspace_breakpoints(points, &removed)
        .map_err(|e| e.message)
}
#[tauri::command]
pub(super) fn workspace_debug_session(
    session: String,
    after: u64,
    window: tauri::WebviewWindow,
) -> Result<DebugSessionView, String> {
    let view = controlled(&window, false)?
        .workspace_debug_session(&session, after)
        .map_err(|error| error.message)?;
    let windows = window.state::<DebuggerWindows>();
    let mut entries = windows.0.lock().unwrap();
    if let Some((owner, entry)) = entries
        .iter_mut()
        .find(|(_, entry)| entry.surface == window.label())
    {
        let changed = if view.stream.paused.is_some() && !view.stream.closed {
            entry.paused.insert(session)
        } else {
            entry.paused.remove(&session)
        };
        if changed {
            let _ =
                window
                    .app_handle()
                    .emit_to(owner.as_str(), "debugger-paused", entry.paused.len());
        }
    }
    Ok(view)
}
#[tauri::command]
pub(super) fn workspace_debug_request(
    session: String,
    pause: u64,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let request = controlled(&window, false)?
        .workspace_debug_request(&session, pause)
        .map_err(|error| error.message)?;
    let owner = window
        .state::<DebuggerWindows>()
        .0
        .lock()
        .unwrap()
        .iter()
        .find(|(_, entry)| entry.surface == window.label())
        .map(|(owner, _)| owner.clone())
        .ok_or("Debugger surface is unavailable")?;
    let target = window
        .app_handle()
        .get_webview_window(&owner)
        .ok_or("The owning window is closed")?;
    target
        .show()
        .and_then(|()| target.unminimize())
        .and_then(|()| target.set_focus())
        .map_err(|error| error.to_string())?;
    window
        .app_handle()
        .emit_to(owner.as_str(), "debugger-request", request.id)
        .map_err(|error| error.to_string())
}
#[tauri::command]
pub(super) async fn workspace_restart(
    session: String,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let application = controlled(&window, false)?;
    let view = application
        .workspace_debug_session(&session, 0)
        .map_err(|error| error.message)?;
    if view.info.mode == "Workspace script" {
        return tauri::async_runtime::spawn_blocking(move || {
            application
                .restart_workspace_script(&session)
                .map_err(|error| error.message)
        })
        .await
        .map_err(|error| error.to_string())?;
    }
    let instance = application.workspace_visualizer_instance(&session);
    let binding = application.workspace_visualizer_binding(&session);
    if !view.info.mode.starts_with("Sandbox")
        && binding.is_none()
        && view.info.mode != "Visualizer fixture"
    {
        return Err(
            "This visualizer is no longer active. Select it in Traffic to start a fresh instance."
                .into(),
        );
    }
    application
        .workspace_debug_command(&session, DebugAction::Stop)
        .map_err(|error| error.message)?;
    let windows = window.state::<DebuggerWindows>();
    let entries = windows.0.lock().unwrap();
    let (owner, _) = entries
        .iter()
        .find(|(_, entry)| entry.surface == window.label())
        .ok_or("Debugger surface is unavailable")?;
    window.app_handle().emit_to(owner.as_str(),"debugger-restart",serde_json::json!({"session":session,"instance":instance,"binding":binding,"exceptions":view.stream.exceptions})).map_err(|error|error.to_string())
}
#[tauri::command]
pub(super) fn workspace_debug_command(
    session: String,
    action: DebugAction,
    window: tauri::WebviewWindow,
) -> Result<u64, String> {
    let application = controlled(&window, false)?;
    let instance = if matches!(action, DebugAction::Stop) {
        application.workspace_visualizer_instance(&session)
    } else {
        None
    };
    let result = application
        .workspace_debug_command(&session, action)
        .map_err(|error| error.message)?;
    if let Some(instance) = instance {
        let windows = window.state::<DebuggerWindows>();
        let entries = windows.0.lock().unwrap();
        if let Some((owner, _)) = entries
            .iter()
            .find(|(_, entry)| entry.surface == window.label())
        {
            let _ = window.app_handle().emit_to(
                owner.as_str(),
                "debugger-stopped",
                serde_json::json!({"session":session,"instance":instance}),
            );
        }
    }
    Ok(result)
}

#[tauri::command]
pub(super) fn workspace_skip_pauses(
    skip: bool,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    controlled(&window, false)?
        .set_workspace_skip_pauses(skip)
        .map_err(|error| error.message)
}

#[tauri::command]
pub(super) async fn workspace_pause_next(
    target: String,
    enabled: bool,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let application = controlled(&window, false)?;
    tauri::async_runtime::spawn_blocking(move || {
        application
            .set_workspace_pause_next(&target, enabled)
            .map_err(|e| e.message)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(super) async fn scratch_console(
    window: tauri::WebviewWindow,
) -> Result<transmog_app::ScratchContext, String> {
    let application = controlled(&window, false)?;
    tauri::async_runtime::spawn_blocking(move || {
        application.scratch_console().map_err(|e| e.message)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(super) async fn reset_scratch_console(
    session: Option<String>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let application = controlled(&window, false)?;
    tauri::async_runtime::spawn_blocking(move || {
        application
            .reset_scratch_console(session.as_deref())
            .map_err(|e| e.message)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(super) fn debugger_open_scripts(
    window: tauri::WebviewWindow,
    reveal: Option<ScriptEditorReveal>,
) -> Result<(), String> {
    if reveal.as_ref().is_some_and(|reveal| {
        reveal.source.len() > 1024 * 1024
            || reveal.line == 0
            || reveal.column == 0
            || !matches!(reveal.language.as_str(), "typescript" | "javascript")
    }) {
        return Err("Script source location is unavailable".into());
    }
    let windows = window.state::<DebuggerWindows>();
    let owner = windows
        .0
        .lock()
        .unwrap()
        .iter()
        .find(|(_, entry)| entry.surface == window.label())
        .map(|(owner, _)| owner.clone())
        .ok_or("Debugger surface is unavailable")?;
    let app = window.app_handle();
    let parent =
        scripts_workbench(app, &owner).ok_or("Open the owning workbench to edit scripts.")?;
    parent
        .show()
        .and_then(|()| parent.unminimize())
        .and_then(|()| parent.set_focus())
        .map_err(|e| e.to_string())?;
    if !app.state::<DesktopState>().named.focused(parent.label()) {
        return Err("The owning workbench is closing.".into());
    }
    app.emit_to(parent.label(), "debugger-open-scripts", reveal)
        .map_err(|e| e.to_string())
}

fn scripts_workbench(app: &tauri::AppHandle, owner: &str) -> Option<tauri::WebviewWindow> {
    let label = app.state::<DesktopState>().related_workbench_label(owner)?;
    app.get_webview_window(&label)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ScriptEditorReveal {
    source: String,
    language: String,
    line: u32,
    column: u32,
}

#[tauri::command]
pub(super) fn debugger_breakpoint_positions(
    id: String,
    artifact: String,
    window: tauri::WebviewWindow,
) -> Result<Vec<(u32, transmog_app::SourceLocation)>, String> {
    controlled(&window, true)?
        .debugger_breakpoint_positions(&id, &artifact)
        .map_err(|error| error.message)
}
fn destroy_surfaces(app: &tauri::AppHandle, previous: Option<Entry>) -> Result<(), String> {
    if let Some(previous) = previous {
        for label in
            std::iter::once(previous.surface).chain(previous.pending.map(|pending| pending.0))
        {
            if label.starts_with("debugger-")
                && let Some(child) = app.get_webview_window(&label)
            {
                child.destroy().map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}
async fn create_window(app: tauri::AppHandle, label: String) -> Result<(), String> {
    let builder_app = app;
    tauri::async_runtime::spawn_blocking(move || {
        WebviewWindowBuilder::new(
            &builder_app,
            label,
            WebviewUrl::CustomProtocol(
                "transmog-ui://localhost/"
                    .parse()
                    .expect("constant UI origin"),
            ),
        )
        .title("Debugger — Transmog")
        .inner_size(1200.0, 800.0)
        .min_inner_size(640.0, 480.0)
        .visible(false)
        .data_directory(
            builder_app
                .state::<DesktopState>()
                .webview_data_path
                .clone(),
        )
        .on_navigation(super::is_allowed_navigation)
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        .build()
        .map(|window| install_shortcut(&window))
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(std::convert::identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canceled_handoff_rejects_late_destination_acknowledgments() {
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        let mut entry = Entry {
            paused: std::collections::BTreeSet::default(),
            application: Application::new(transmog_app::AppConfig::default()).unwrap(),
            surface: "main".into(),
            placement: "bottom".into(),
            pending: Some(("debugger-main".into(), "window".into(), generation)),
            generation,
            view_state: serde_json::Value::Null,
        };
        assert!(entry.accepts("debugger-main", generation));
        assert!(!entry.accepts("main", generation));
        assert!(!entry.accepts("another-window", generation));
        assert_eq!(entry.cancel_pending().as_deref(), Some("debugger-main"));
        assert_ne!(entry.generation, generation);
        assert!(!entry.accepts("debugger-main", generation));
        assert!(!entry.accepts("debugger-main", entry.generation));
        assert!(!entry.accepts("main", generation));
        assert!(entry.accepts("main", entry.generation));
        let canceled = entry.generation;
        assert_eq!(entry.cancel_pending(), None);
        assert_eq!(entry.generation, canceled);
        entry.pending = Some(("debugger-main".into(), "window".into(), canceled));
        let mut entries = HashMap::from([("main".into(), entry)]);
        assert_eq!(presentation_owner(&entries, "main", false).unwrap(), "main");
        assert_eq!(
            presentation_owner(&entries, "debugger-main", true).unwrap(),
            "main"
        );
        assert!(presentation_owner(&entries, "debugger-main", false).is_err());
        let entry = entries.get_mut("main").unwrap();
        entry.surface = "debugger-main".into();
        entry.pending = None;
        assert!(presentation_owner(&entries, "main", false).is_err());
        assert_eq!(
            presentation_owner(&entries, "debugger-main", false).unwrap(),
            "main"
        );
    }
}
