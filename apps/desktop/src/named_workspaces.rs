//! Desktop-owned storage and window bindings for named workspaces.
#[path = "workspace_retention.rs"]
mod retention;
use super::{DesktopState, packaged_preview_worker, packaged_script_host};
use retention::TrafficRetention;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::UNIX_EPOCH,
};
use tauri::{Manager, WebviewWindow};
use transmog_app::{AppConfig, Application, BodyStoreConfig, ProxyRoute, SystemReplayExecutor};
use transmog_tls::windows_client_certificates::{
    WindowsClientCertificateController, WindowsCurrentUserCertificateSource,
};

const UNNAMED: &str = "unnamed";
const STAGING_PREFIX: &str = ".workspace-";

pub(super) fn next_window_label() -> String {
    format!(
        "workspace-{}",
        super::ARTIFACT_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    version: u32,
    id: String,
    name: String,
    pinned: bool,
    #[serde(default)]
    ask_to_save_on_close: bool,
    #[serde(default)]
    recent_order: u64,
    #[serde(default)]
    archived: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SavedCapture {
    pub name: String,
    pub saved_at_ms: Option<u64>,
    pub size_bytes: u64,
    // Creation and last write in native Windows ticks, before display rounding.
    #[serde(skip)]
    pub file_times: [u64; 2],
}

impl SavedCapture {
    fn file_times(metadata: &fs::Metadata) -> [u64; 2] {
        use std::os::windows::fs::MetadataExt;
        [metadata.creation_time(), metadata.last_write_time()]
    }
}

struct CaptureCloseTarget {
    id: String,
    name: String,
    root: PathBuf,
    capture: transmog_app::WorkspaceLiveCapture,
}

impl CaptureCloseTarget {
    async fn stage(&self) -> Result<(tempfile::TempDir, String), String> {
        let filename = next_capture_name(&self.root, "Saved on close")?;
        let folder = tempfile::Builder::new()
            .prefix(".workspace-close-")
            .tempdir_in(&self.root)
            .map_err(storage_error)?;
        self.capture
            .save(folder.path().join(&filename))
            .await
            .map_err(|error| error.message)?;
        Ok((folder, filename))
    }
}

pub(super) struct CloseCaptures<'a> {
    targets: Vec<CaptureCloseTarget>,
    _composer_publications: Vec<tokio::sync::OwnedMutexGuard<()>>,
    _opening: tokio::sync::MutexGuard<'a, ()>,
}

impl CloseCaptures<'_> {
    pub(super) async fn save_after_stop(&self) -> Result<(), String> {
        // A failed capture write in one workspace must not publish duplicates
        // in the others when the user retries the close.
        let mut staged = Vec::new();
        for target in &self.targets {
            let (folder, filename) = target.stage().await.map_err(|message| {
                format!(
                    "Could not save live traffic for “{}”. {message}",
                    target.name
                )
            })?;
            staged.push((target, folder, filename));
        }
        for (target, folder, filename) in staged {
            let file = tempfile::TempPath::try_from_path(folder.path().join(&filename))
                .map_err(storage_error)?;
            file.persist_noclobber(target.root.join(&filename))
                .map_err(|e| {
                    format!(
                        "Could not publish “{filename}” in “{}”. {}",
                        target.name, e.error
                    )
                })?;
        }
        Ok(())
    }
}

enum LibraryEdit {
    Rename(String),
    SetArchived(bool),
}

struct Workspace {
    retention: Arc<TrafficRetention>,
    root: PathBuf,
    manifest: Manifest,
    application: Option<Application>,
    // Keep the certificate actor alive for this runtime.
    certificate_controller: Option<Arc<WindowsClientCertificateController>>,
    window: Option<String>,
    visible: bool,
    closing: bool,
    close_generation: u64,
    composer_publication: Arc<tokio::sync::Mutex<()>>,
    focused_at: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Summary {
    pub workspace_id: String,
    pub name: String,
    pub pinned: bool,
    pub folder_name: String,
    pub recent_order: u64,
    pub archived: bool,
    pub state: &'static str,
    pub routing: Option<transmog_app::ProxyRoutingMode>,
    pub port: Option<u16>,
    pub recording: bool,
}

pub(super) struct NamedWorkspaces {
    root: PathBuf,
    entries: Mutex<BTreeMap<String, Workspace>>,
    window_removed: tokio::sync::watch::Sender<()>,
    pub opening: Arc<tokio::sync::Mutex<()>>,
    loading: tokio::sync::Mutex<()>,
}

impl NamedWorkspaces {
    pub fn unnamed_root(root: &Path) -> PathBuf {
        root.join("Workspaces").join("Unnamed")
    }

    pub fn load(state_root: &Path, application: Application) -> Self {
        let root = state_root.join("Workspaces");
        let mut entries = BTreeMap::new();
        for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(STAGING_PREFIX)
            {
                continue;
            }
            let folder = entry.path();
            let Ok(manifest) = read_manifest(&folder) else {
                continue;
            };
            if manifest.id == UNNAMED && folder != Self::unnamed_root(state_root) {
                continue;
            }
            entries.entry(manifest.id.clone()).or_insert(Workspace {
                retention: Arc::default(),
                root: folder,
                manifest,
                application: None,
                certificate_controller: None,
                window: None,
                visible: false,
                closing: false,
                close_generation: 0,
                composer_publication: Arc::default(),
                focused_at: 0,
            });
        }
        let entry = entries.entry(UNNAMED.into()).or_insert_with(|| Workspace {
            retention: Arc::default(),
            root: Self::unnamed_root(state_root),
            manifest: Manifest {
                version: 1,
                id: UNNAMED.into(),
                name: String::new(),
                pinned: false,
                ask_to_save_on_close: false,
                recent_order: 0,
                archived: false,
            },
            application: None,
            certificate_controller: None,
            window: None,
            visible: false,
            closing: false,
            close_generation: 0,
            composer_publication: Arc::default(),
            focused_at: 0,
        });
        entry.application = Some(application);
        Self {
            root,
            entries: Mutex::new(entries),
            window_removed: tokio::sync::watch::channel(()).0,
            opening: Arc::default(),
            loading: tokio::sync::Mutex::new(()),
        }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Workspace>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn application(&self, label: &str) -> Option<Application> {
        self.entries().values().find_map(|entry| {
            (entry.window.as_deref() == Some(label))
                .then(|| entry.application.clone())
                .flatten()
        })
    }

    pub fn workspace_id(&self, label: &str) -> Option<String> {
        self.entries()
            .values()
            .find(|entry| entry.window.as_deref() == Some(label))
            .map(|entry| entry.manifest.id.clone())
    }

    pub(super) fn window_for_workspace(&self, id: &str) -> Result<Option<String>, &'static str> {
        let entries = self.entries();
        let entry = entries.get(id).ok_or("Workspace is no longer available.")?;
        if entry.manifest.archived {
            return Err("Restore this workspace from Archived workspaces before opening it.");
        }
        if entry.closing {
            return Err("That workbench is closing. Try again after it closes.");
        }
        Ok(entry.window.clone())
    }

    pub(super) fn workbench_id_for_action(&self, label: &str) -> Result<String, &'static str> {
        let entries = self.entries();
        let entry = entries
            .values()
            .find(|entry| entry.window.as_deref() == Some(label))
            .ok_or("Workspace is no longer available.")?;
        if entry.closing {
            return Err("This workbench is closing.");
        }
        Ok(entry.manifest.id.clone())
    }

    pub(super) fn loaded_application(&self, id: &str) -> Option<Application> {
        self.entries().get(id)?.application.clone()
    }

    fn startup_candidates(&self) -> Vec<String> {
        let last = fs::read_to_string(self.root.join("last-workspace")).ok();
        let entries = self.entries();
        let mut order: Vec<_> = entries
            .values()
            .filter(|entry| !entry.manifest.archived)
            .map(|entry| {
                let id = &entry.manifest.id;
                (
                    last.as_ref() != Some(id),
                    id != UNNAMED,
                    Reverse(entry.manifest.recent_order),
                    id,
                )
            })
            .collect();
        order.sort_unstable();
        order.into_iter().map(|(_, _, _, id)| id.clone()).collect()
    }

    pub(super) async fn load_workbench(
        &self,
        requested: Option<String>,
        state: &DesktopState,
    ) -> Result<(String, Application), String> {
        if let Some(id) = requested {
            self.window_for_workspace(&id)?;
            let application = self.get_or_load(&id, state).await?;
            return Ok((id, application));
        }
        let mut first_error = None;
        for id in self.startup_candidates() {
            match self.get_or_load(&id, state).await {
                Ok(app) => return Ok((id, app)),
                Err(message) => {
                    state.application.record_diagnostic(
                        transmog_app::DiagnosticLevel::Warning,
                        "workspace",
                        "startup-load",
                        &format!("Could not reopen workspace {id}. {message}"),
                    );
                    first_error.get_or_insert(message);
                }
            }
        }
        Err(first_error.unwrap_or_else(|| "There are no available workspaces to open.".into()))
    }

    pub fn bind(&self, id: &str, label: &str) -> Result<(), &'static str> {
        let mut entries = self.entries();
        if entries
            .values()
            .any(|entry| entry.window.as_deref() == Some(label))
        {
            return Err("This window already belongs to a workspace.");
        }
        let entry = entries
            .get_mut(id)
            .ok_or("Workspace is no longer available.")?;
        if entry.window.is_some() {
            return Err("This workspace already has a window.");
        }
        entry.window = Some(label.into());
        Ok(())
    }

    pub fn focused(&self, label: &str) -> bool {
        let mut entries = self.entries();
        let latest = entries
            .values()
            .map(|entry| entry.manifest.recent_order)
            .max()
            .unwrap_or(0);
        let Some(entry) = entries
            .values_mut()
            .find(|entry| !entry.closing && entry.window.as_deref() == Some(label))
        else {
            return false;
        };
        entry.focused_at =
            super::ARTIFACT_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        entry.visible = true;
        if !entry.manifest.name.is_empty() && (latest == 0 || entry.manifest.recent_order != latest)
        {
            let mut manifest = entry.manifest.clone();
            manifest.recent_order = latest.saturating_add(1);
            if save_manifest(&entry.root, &manifest).is_ok() {
                entry.manifest = manifest;
            }
        }
        let _ = write_atomic(
            &self.root.join("last-workspace"),
            entry.manifest.id.as_bytes(),
        );
        true
    }

    pub fn hide(&self, label: &str) {
        for entry in self
            .entries()
            .values_mut()
            .filter(|entry| entry.window.as_deref() == Some(label))
        {
            entry.visible = false;
        }
    }

    pub(super) fn begin_close(&self, label: &str) -> bool {
        let mut entries = self.entries();
        let Some(entry) = entries
            .values_mut()
            .find(|entry| !entry.closing && entry.window.as_deref() == Some(label))
        else {
            return false;
        };
        entry.closing = true;
        entry.close_generation = entry.close_generation.wrapping_add(1);
        true
    }

    pub(super) fn collection_generation(&self, id: &str) -> Result<u64, &'static str> {
        let entries = self.entries();
        let entry = entries.get(id).ok_or("Workspace is no longer available.")?;
        if entry.closing {
            return Err("The workspace is closing.");
        }
        Ok(entry.close_generation)
    }

    pub(super) fn can_publish_composer(&self, label: &str, id: &str) -> bool {
        self.entries().get(id).is_some_and(|entry| {
            entry.window.as_deref() == Some(label) && (!entry.closing || entry.visible)
        })
    }

    pub(super) fn composer_publication_lock(
        &self,
        id: &str,
    ) -> Option<Arc<tokio::sync::Mutex<()>>> {
        self.entries()
            .get(id)
            .map(|entry| Arc::clone(&entry.composer_publication))
    }

    async fn lock_closing_composer_publications(
        &self,
        label: &str,
        last: bool,
    ) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
        let locks = self
            .entries()
            .values()
            .filter_map(|entry| {
                entry
                    .window
                    .as_deref()
                    .filter(|window| last || *window == label)?;
                Some(Arc::clone(&entry.composer_publication))
            })
            .collect::<Vec<_>>();
        let mut guards = Vec::with_capacity(locks.len());
        for lock in locks {
            guards.push(lock.lock_owned().await);
        }
        guards
    }

    pub(super) fn cancel_close(&self, label: &str) {
        if let Some(entry) = self
            .entries()
            .values_mut()
            .find(|entry| entry.window.as_deref() == Some(label))
        {
            entry.closing = false;
        }
    }

    pub fn unbind(&self, label: &str) {
        for entry in self
            .entries()
            .values_mut()
            .filter(|entry| entry.window.as_deref() == Some(label))
        {
            entry.window = None;
            entry.visible = false;
            entry.closing = false;
            entry.close_generation = entry.close_generation.wrapping_add(1);
        }
        self.window_removed.send_replace(());
    }

    pub(super) async fn wait_for_window_removal(&self, label: &str) {
        let mut removed = self.window_removed.subscribe();
        while self.workspace_id(label).is_some() && removed.changed().await.is_ok() {}
    }

    pub fn active_window(&self) -> Option<String> {
        self.entries()
            .values()
            .filter(|entry| entry.visible)
            .max_by_key(|entry| entry.focused_at)
            .and_then(|entry| entry.window.clone())
    }

    pub(super) fn other_workbench_name(&self, label: &str) -> Option<String> {
        self.entries()
            .values()
            .find(|entry| {
                entry
                    .window
                    .as_deref()
                    .is_some_and(|window| window != label)
            })
            .map(|entry| {
                if entry.manifest.name.is_empty() {
                    "Unnamed workspace".into()
                } else {
                    entry.manifest.name.clone()
                }
            })
    }

    pub(super) fn background_marker_review(&self, closing_label: &str) -> Option<String> {
        self.entries()
            .values()
            .filter(|entry| {
                !entry.visible
                    && entry
                        .window
                        .as_deref()
                        .is_some_and(|label| label != closing_label)
                    && entry
                        .application
                        .as_ref()
                        .is_some_and(Application::has_marker_changes)
            })
            .max_by_key(|entry| entry.focused_at)
            .and_then(|entry| entry.window.clone())
    }

    pub(super) fn last_visible_workbench(&self, closing_label: &str) -> bool {
        !self
            .entries()
            .values()
            .any(|entry| entry.visible && entry.window.as_deref() != Some(closing_label))
    }

    fn capture_close_targets(
        &self,
        closing_label: &str,
        last: bool,
        decisions: &BTreeMap<String, Option<transmog_app::WorkspaceLiveCapture>>,
    ) -> Vec<CaptureCloseTarget> {
        let candidates = self
            .entries()
            .values()
            .filter(|entry| {
                entry.manifest.ask_to_save_on_close
                    && !entry.retention.enabled()
                    && (last || entry.window.as_deref() == Some(closing_label))
            })
            .filter_map(|entry| {
                Some((
                    entry.manifest.id.clone(),
                    entry.manifest.name.clone(),
                    entry.root.clone(),
                    entry.application.as_ref()?.clone(),
                ))
            })
            .collect::<Vec<_>>();
        candidates
            .into_iter()
            .filter_map(|(id, name, root, application)| {
                let capture = decisions.get(&id).and_then(Option::as_ref).map_or_else(
                    || application.prepare_workspace_live_capture(),
                    transmog_app::WorkspaceLiveCapture::with_current_composer_responses,
                );
                capture.has_traffic().then_some(CaptureCloseTarget {
                    id,
                    name,
                    root,
                    capture,
                })
            })
            .collect()
    }

    pub fn applications(&self) -> Vec<Application> {
        self.entries()
            .values()
            .filter_map(|entry| entry.application.clone())
            .collect()
    }

    pub fn system_owner(&self) -> Option<(String, Application)> {
        self.entries().values().find_map(|entry| {
            let app = entry.application.as_ref()?;
            (app.status().routing_mode == Some(transmog_app::ProxyRoutingMode::System))
                .then(|| (entry.manifest.id.clone(), app.clone()))
        })
    }

    pub fn summaries(&self) -> (Option<String>, Vec<Summary>) {
        let entries = self.entries();
        let active = entries
            .values()
            .filter(|entry| entry.visible)
            .max_by_key(|entry| entry.focused_at)
            .map(|entry| entry.manifest.id.clone());
        let rows = entries
            .values()
            .map(|entry| {
                let status = entry.application.as_ref().map(Application::status);
                let recording = entry.application.as_ref().is_some_and(|app| {
                    matches!(
                        app.capture_status(),
                        transmog_app::CaptureReadModel::Active { .. }
                    )
                });
                Summary {
                    workspace_id: entry.manifest.id.clone(),
                    name: entry.manifest.name.clone(),
                    pinned: entry.manifest.pinned,
                    folder_name: entry
                        .root
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    recent_order: entry.manifest.recent_order,
                    archived: entry.manifest.archived,
                    state: if entry.visible {
                        "inWindow"
                    } else if entry.window.is_some()
                        || recording
                        || status
                            .as_ref()
                            .is_some_and(|status| status.routing_mode.is_some())
                    {
                        "background"
                    } else {
                        "closed"
                    },
                    routing: status.as_ref().and_then(|status| status.routing_mode),
                    port: status
                        .and_then(|status| status.listener)
                        .and_then(|listener| listener.parse::<std::net::SocketAddr>().ok())
                        .map(|listener| listener.port()),
                    recording,
                }
            })
            .collect();
        (active, rows)
    }

    pub async fn get_or_load(&self, id: &str, state: &DesktopState) -> Result<Application, String> {
        let _loading = self.loading.lock().await;
        let (root, retention, loaded) = {
            let entries = self.entries();
            let entry = entries.get(id).ok_or("Workspace is no longer available.")?;
            (
                entry.root.clone(),
                entry.retention.clone(),
                entry.application.clone(),
            )
        };
        if let Some(application) = loaded {
            retention.initialize(&root, &application).await;
            return Ok(application);
        }
        let controller = Arc::new(
            WindowsClientCertificateController::new(
                transmog_app::ClientCertificatePolicy::default(),
            )
            .await?,
        );
        let certificates = transmog_app::ClientCertificateManager::new(
            Arc::new(WindowsCurrentUserCertificateSource),
            controller.resolver(),
            controller.broker(),
        );
        let replay = SystemReplayExecutor::new(ProxyRoute::Auto)
            .and_then(|replay| {
                replay.with_client_certificate_resolver(
                    certificates.resolver(),
                    format!("composer:{id}"),
                )
            })
            .map_err(|error| error.to_string())?;
        let has_preferences = fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .any(|file| {
                file.file_name()
                    .to_str()
                    .is_some_and(super::is_owned_preference_generation)
            });
        let application = Application::new_with_shared_diagnostics(
            AppConfig {
                replay_executor: Some(Arc::new(replay)),
                extensions: Some(
                    state
                        .application
                        .extensions()
                        .for_workspace(root.join("extensions.json")),
                ),
                client_certificates: Some(certificates),
                ..config(&root)
            },
            &state.application,
        )
        .map_err(|error| error.message)?;
        if !has_preferences {
            application
                .save_proxy_routing(false)
                .map_err(|error| error.message)?;
        }
        retention.initialize(&root, &application).await;
        let mut entries = self.entries();
        let entry = entries
            .get_mut(id)
            .ok_or("Workspace is no longer available.")?;
        entry.application = Some(application.clone());
        entry.certificate_controller = Some(controller);
        Ok(application)
    }

    pub(super) fn create(&self, name: String) -> Result<String, String> {
        self.create_from(name, None)
    }

    fn create_from(&self, name: String, source: Option<&Path>) -> Result<String, String> {
        let name = valid_name(&name, "workspace")?;
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| "Could not create a workspace identifier.")?;
        let id = hex::encode(nonce);
        let root = self
            .root
            .join(format!("{}-{}", folder_name(&name), &id[..8]));
        let manifest = Manifest {
            version: 1,
            id: id.clone(),
            name,
            pinned: false,
            ask_to_save_on_close: false,
            recent_order: 0,
            archived: false,
        };
        fs::create_dir_all(&self.root).map_err(storage_error)?;
        let staged = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(&self.root)
            .map_err(storage_error)?;
        if let Some(source) = source {
            let files = setup_files(source).map_err(storage_error)?;
            copy_settings(source, staged.path(), &files).map_err(storage_error)?;
        }
        save_manifest(staged.path(), &manifest)?;
        fs::rename(staged.path(), &root).map_err(storage_error)?;
        self.entries().insert(
            id.clone(),
            Workspace {
                retention: Arc::default(),
                root,
                manifest,
                application: None,
                certificate_controller: None,
                window: None,
                visible: false,
                closing: false,
                close_generation: 0,
                composer_publication: Arc::default(),
                focused_at: 0,
            },
        );
        Ok(id)
    }

    fn change(
        &self,
        id: &str,
        name: Option<String>,
        pinned: Option<bool>,
        ask_to_save_on_close: Option<bool>,
    ) -> Result<Manifest, String> {
        let mut entries = self.entries();
        let latest = entries
            .values()
            .map(|entry| entry.manifest.recent_order)
            .max()
            .unwrap_or(0);
        let entry = entries
            .get_mut(id)
            .ok_or("Workspace is no longer available.")?;
        let mut manifest = entry.manifest.clone();
        if let Some(name) = name {
            manifest.name = valid_name(&name, "workspace")?;
            if entry.window.is_some() {
                manifest.recent_order = latest.saturating_add(1);
            }
        }
        if let Some(pinned) = pinned {
            manifest.pinned = pinned;
        }
        if let Some(ask) = ask_to_save_on_close {
            manifest.ask_to_save_on_close = ask;
        }
        if manifest.name.is_empty() {
            return Err("Name this workspace first.".into());
        }
        save_manifest(&entry.root, &manifest)?;
        entry.manifest = manifest.clone();
        Ok(manifest)
    }

    fn edit_library_entry(&self, id: &str, edit: LibraryEdit) -> Result<(), String> {
        let mut entries = self.entries();
        let entry = entries
            .get_mut(id)
            .ok_or("Workspace is no longer available.")?;
        if entry.manifest.name.is_empty() {
            return Err("Name this workspace first.".into());
        }
        if !matches!(edit, LibraryEdit::SetArchived(false))
            && (entry.closing
                || entry.window.is_some()
                || entry.application.as_ref().is_some_and(|app| {
                    app.status().routing_mode.is_some()
                        || matches!(
                            app.capture_status(),
                            transmog_app::CaptureReadModel::Active { .. }
                        )
                }))
        {
            return Err("Close this workspace and stop its listener and recording first.".into());
        }
        let mut manifest = entry.manifest.clone();
        match edit {
            LibraryEdit::Rename(name) => manifest.name = valid_name(&name, "workspace")?,
            LibraryEdit::SetArchived(archived) => manifest.archived = archived,
        }
        save_manifest(&entry.root, &manifest)?;
        entry.manifest = manifest;
        Ok(())
    }

    fn traffic_retention(&self, id: &str) -> Result<(Arc<TrafficRetention>, PathBuf), String> {
        let entries = self.entries();
        let entry = entries.get(id).ok_or("Workspace is no longer available.")?;
        Ok((entry.retention.clone(), entry.root.clone()))
    }

    pub(super) fn watch_retention(self: &Arc<Self>, id: &str, window: WebviewWindow) {
        use tauri::Emitter as _;
        let Ok((retention, _)) = self.traffic_retention(id) else {
            return;
        };
        let mut changes = retention.error_changes();
        let named = self.clone();
        tauri::async_runtime::spawn(async move {
            let removal = named.wait_for_window_removal(window.label());
            tokio::pin!(removal);
            loop {
                tokio::select! {
                    () = &mut removal => break,
                    notification = changes.changed() => {
                        if notification.is_err() || window.emit_to(window.label(), "workspace-retention-changed", ()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    pub(super) async fn checkpoint_after_clear(
        &self,
        label: &str,
        app: &Application,
    ) -> Result<(), String> {
        if let Some(id) = self.workspace_id(label)
            && let Ok((retention, root)) = self.traffic_retention(&id)
        {
            retention.flush(&root, app).await?;
        }
        Ok(())
    }

    // Called after stopping the listeners, before releasing any transient catalogs.
    pub(super) async fn flush_retained_traffic(
        &self,
        closing: Option<&str>,
    ) -> Result<Vec<Application>, String> {
        let targets: Vec<_> = self
            .entries()
            .values()
            .filter(|entry| closing.is_none() || entry.window.as_deref() == closing)
            .filter_map(|entry| {
                Some((
                    entry.retention.clone(),
                    entry.root.clone(),
                    entry.manifest.name.clone(),
                    entry.application.clone()?,
                ))
            })
            .collect();
        let mut transient = Vec::new();
        for (retention, root, name, application) in targets {
            if !retention
                .flush(&root, &application)
                .await
                .map_err(|e| format!("Could not keep traffic for “{name}”. {e}"))?
            {
                transient.push(application);
            }
        }
        Ok(transient)
    }

    fn location(&self, id: &str) -> Result<PathBuf, String> {
        self.entries()
            .get(id)
            .map(|entry| entry.root.clone())
            .ok_or_else(|| "Workspace is no longer available.".into())
    }

    fn named_location(&self, id: &str) -> Result<PathBuf, String> {
        let entries = self.entries();
        let entry = entries.get(id).ok_or("Workspace is no longer available.")?;
        if entry.manifest.name.is_empty() {
            return Err("Name this workspace first.".into());
        }
        Ok(entry.root.clone())
    }

    pub(super) fn saved_captures(&self, id: &str) -> Result<Vec<SavedCapture>, String> {
        saved_captures(&self.named_location(id)?).map_err(capture_storage_error)
    }

    pub(super) fn saved_capture_path(&self, id: &str, name: &str) -> Result<PathBuf, String> {
        let root = self.named_location(id)?;
        check_capture_storage(&root).map_err(capture_storage_error)?;
        let path = root.join(name);
        if !is_capture_name(name)
            || !fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_file() && !is_reparse_point(&metadata))
        {
            return Err("The saved capture is no longer available.".into());
        }
        Ok(path)
    }

    pub(super) fn open_saved_capture(
        &self,
        id: &str,
        capture: &SavedCapture,
    ) -> Result<fs::File, String> {
        let path = self.saved_capture_path(id, &capture.name)?;
        let (file, metadata) = open_workspace_file(&path).map_err(capture_storage_error)?;
        if metadata.len() != capture.size_bytes
            || SavedCapture::file_times(&metadata) != capture.file_times
        {
            return Err("The saved capture is no longer available.".into());
        }
        Ok(file)
    }
}

type SetupFiles = BTreeMap<PathBuf, (u64, std::time::SystemTime)>;

fn setup_files(source: &Path) -> io::Result<SetupFiles> {
    let mut files = BTreeMap::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        let in_assets = !folder.as_os_str().is_empty();
        for entry in fs::read_dir(source.join(&folder))? {
            let entry = entry?;
            let name = entry.file_name();
            let relative = folder.join(&name);
            let kind = entry.file_type()?;
            if kind.is_dir() && (in_assets || name == "assets") {
                folders.push(relative);
            } else if kind.is_file() && (in_assets || is_setup_document(&name, &relative)) {
                let metadata = entry.metadata()?;
                files.insert(relative, (metadata.len(), metadata.modified()?));
            }
        }
    }
    Ok(files)
}

fn is_setup_document(name: &std::ffi::OsStr, path: &Path) -> bool {
    let name = name.to_string_lossy();
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        && (name == "extensions.json"
            || name.starts_with("automation.")
            || name.starts_with("scripts.")
            || name.starts_with("preferences."))
}

fn copy_settings(source: &Path, destination: &Path, files: &SetupFiles) -> io::Result<()> {
    for relative in files.keys() {
        let target = destination.join(relative);
        fs::create_dir_all(target.parent().expect("a destination file has a parent"))?;
        fs::copy(source.join(relative), target)?;
    }
    // Publishing a new generation can add a document and its referenced assets
    // while the copy is running. Discard the staged copy if its sources changed.
    if &setup_files(source)? != files {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "The source setup changed during duplication. Try again.",
        ));
    }
    Ok(())
}

#[tauri::command]
pub(super) async fn duplicate_workspace(
    workspace_id: String,
    name: String,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DesktopState>();
        let source = state.named.location(&workspace_id)?;
        state.named.create_from(name, Some(&source))?;
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
}

pub(super) fn config(root: &Path) -> AppConfig {
    AppConfig {
        product_state_path: Some(root.join("preferences")),
        automation_path: Some(root.join("automation")),
        script_workspace_path: Some(root.join("scripts")),
        script_host_executable: packaged_script_host(),
        preview_worker_executable: packaged_preview_worker(),
        response_asset_root: Some(root.join("assets").join("responses")),
        saved_demo_root: Some(root.join("assets").join("demos")),
        body_store: Some(BodyStoreConfig::product_default(root.join("body-cache"))),
        ..AppConfig::default()
    }
}

fn valid_name(name: &str, kind: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(format!("Enter a {kind} name of up to 100 characters."));
    }
    Ok(name.to_owned())
}

fn folder_name(name: &str) -> String {
    let name: String = name
        .chars()
        .take(44)
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let upper = name.trim_end().to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|number| number.len() == 1 && number.as_bytes()[0].is_ascii_digit())
    {
        format!("_{name}")
    } else {
        name
    }
}

fn read_manifest(root: &Path) -> Result<Manifest, String> {
    let path = root.join("workspace.json");
    let file = fs::File::open(path).map_err(storage_error)?;
    if file.metadata().map_err(storage_error)?.len() > 16_384 {
        return Err("Workspace metadata is too large.".into());
    }
    let manifest: Manifest = serde_json::from_reader(file).map_err(|error| error.to_string())?;
    if manifest.version != 1
        || !(manifest.id == UNNAMED
            || manifest.id.len() == 32 && manifest.id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("Workspace metadata version or identity is unsupported.".into());
    }
    valid_name(&manifest.name, "workspace")?;
    Ok(manifest)
}

fn save_manifest(root: &Path, manifest: &Manifest) -> Result<(), String> {
    fs::create_dir_all(root).map_err(storage_error)?;
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
    write_atomic(&root.join("workspace.json"), &bytes).map_err(storage_error)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn storage_error(error: io::Error) -> String {
    format!("Workspace storage could not be updated. {error}")
}

pub(super) fn title(name: &str) -> String {
    if name.is_empty() {
        format!("Transmog {}", transmog_app::application_version())
    } else {
        format!("{name} — Transmog")
    }
}

#[tauri::command]
pub(super) fn show_workspace_folder(
    workspace_id: String,
    state: tauri::State<'_, DesktopState>,
) -> Result<(), String> {
    let root = state.named.location(&workspace_id)?;
    std::process::Command::new("explorer.exe")
        .arg(root)
        .spawn()
        .map_err(|_| "Could not show the workspace in File Explorer.".to_owned())?;
    Ok(())
}

#[tauri::command]
pub(super) fn list_workspaces(
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> serde_json::Value {
    let current = state.named.workspace_id(window.label());
    let (_, rows) = state.named.summaries();
    let current_capture_preferences = current.as_deref().and_then(|id| {
        let entries = state.named.entries();
        let entry = entries.get(id)?;
        (!entry.manifest.name.is_empty())
            .then(|| (entry.root.clone(), entry.manifest.ask_to_save_on_close))
    });
    let latest = current_capture_preferences
        .as_ref()
        .and_then(|(root, _)| latest_saved_capture(root).ok().flatten());
    let ask = current_capture_preferences.is_some_and(|(_, ask)| ask);
    let retention = current
        .as_deref()
        .and_then(|id| state.named.traffic_retention(id).ok());
    serde_json::json!({
        "current":current,"workspaces":rows,
        "latestCapture":latest,"askToSaveOnClose":ask,
        "keepTraffic":retention.as_ref().is_some_and(|(retention, _)| retention.enabled()),
        "retentionError":retention.and_then(|(retention, _)| retention.error())
    })
}

#[tauri::command]
pub(super) async fn set_workspace_traffic_retention(
    enabled: bool,
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Result<(), String> {
    let _operation = state.named.opening.lock().await;
    let id = state.named.workbench_id_for_action(window.label())?;
    let root = state.named.named_location(&id)?;
    let (retention, _) = state.named.traffic_retention(&id)?;
    let app = state
        .named
        .application(window.label())
        .ok_or("This workbench is closed.")?;
    retention.set(&root, &app, enabled).await
}

#[tauri::command]
pub(super) async fn set_workspace_close_prompt(
    enabled: bool,
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Result<(), String> {
    let _operation = state.named.opening.lock().await;
    let id = state.named.workbench_id_for_action(window.label())?;
    state.named.change(&id, None, None, Some(enabled))?;
    Ok(())
}

#[derive(Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(super) enum NameWorkspaceResult {
    Named,
    CaptureSaved {
        capture_name: String,
        name_error: String,
    },
}

#[tauri::command]
pub(super) async fn name_workspace(
    name: String,
    review_id: Option<String>,
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Result<NameWorkspaceResult, String> {
    let _operation = state.named.opening.lock().await;
    let id = state.named.workbench_id_for_action(window.label())?;
    let name = valid_name(&name, "workspace")?;
    let application = state
        .window_application(&window)
        .map_err(|error| error.message)?;
    let saved = match review_id {
        Some(review) => Some(
            keep_capture(
                &state.named.location(&id)?,
                &application,
                "Captured traffic",
                review,
            )
            .await?,
        ),
        None => None,
    };
    let manifest = match state.named.change(&id, Some(name), None, None) {
        Ok(manifest) => manifest,
        Err(name_error) => {
            return match saved {
                Some(capture_name) => Ok(NameWorkspaceResult::CaptureSaved {
                    capture_name,
                    name_error,
                }),
                None => Err(name_error),
            };
        }
    };
    if let Err(error) = window.set_title(&title(&manifest.name)) {
        application.record_diagnostic(
            transmog_app::DiagnosticLevel::Warning,
            "workspace",
            "window-title",
            &error.to_string(),
        );
    }
    Ok(NameWorkspaceResult::Named)
}

#[tauri::command]
pub(super) fn pin_workspace(
    workspace_id: String,
    pinned: bool,
    state: tauri::State<'_, DesktopState>,
) -> Result<(), String> {
    state
        .named
        .change(&workspace_id, None, Some(pinned), None)?;
    Ok(())
}

#[tauri::command]
pub(super) async fn rename_closed_workspace(
    workspace_id: String,
    name: String,
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Result<(), String> {
    let _operation = state.named.opening.lock().await;
    let _lifecycle = state.certificate_operation.lock().await;
    state.named.workbench_id_for_action(window.label())?;
    state
        .named
        .edit_library_entry(&workspace_id, LibraryEdit::Rename(name))
}

#[tauri::command]
pub(super) async fn set_workspace_archived(
    workspace_id: String,
    archived: bool,
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Result<(), String> {
    let _operation = state.named.opening.lock().await;
    let _lifecycle = state.certificate_operation.lock().await;
    state.named.workbench_id_for_action(window.label())?;
    state
        .named
        .edit_library_entry(&workspace_id, LibraryEdit::SetArchived(archived))
}

#[tauri::command]
pub(super) async fn open_workspace(
    workspace_id: Option<String>,
    name: Option<String>,
    new_window: bool,
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Result<(), String> {
    let _opening = state.named.opening.lock().await;
    if state.closing.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Transmog is closing for an update.".into());
    }
    state.named.workbench_id_for_action(window.label())?;
    let id = match (workspace_id, name) {
        (Some(id), None) => id,
        (None, Some(name)) => state.named.create(name)?,
        _ => return Err("Choose a workspace or enter a new name.".into()),
    };
    let app = window.app_handle().clone();
    let (id, application) = state.named.load_workbench(Some(id), &state).await?;
    let (label, visible, name) = {
        let entries = state.named.entries();
        let entry = entries
            .get(&id)
            .ok_or("Workspace is no longer available.")?;
        if entry.closing {
            return Err("That workbench is closing. Try again after it closes.".into());
        }
        (
            entry.window.clone(),
            entry.visible,
            entry.manifest.name.clone(),
        )
    };
    let switch_here = !new_window && !visible;
    let geometry = (!switch_here).then(|| application.product_state().window);
    let origin = window.clone();
    let target = tauri::async_runtime::spawn_blocking(move || {
        if let Some(existing) = label.and_then(|label| app.get_webview_window(&label)) {
            return Ok(existing);
        }
        let label = next_window_label();
        super::build_workbench_window(&app, &label, &id, &name, geometry.as_ref())
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    if switch_here && target.label() != origin.label() {
        let _ = target.unmaximize();
        if let Ok(position) = origin.outer_position() {
            let _ = target.set_position(position);
        }
        if let Ok(size) = origin.inner_size() {
            let _ = target.set_size(size);
        }
        if origin.is_maximized().unwrap_or(false) {
            let _ = target.maximize();
        }
    }
    target
        .show()
        .and_then(|()| target.unminimize())
        .and_then(|()| target.set_focus())
        .map_err(|error| error.to_string())?;
    if !state.named.focused(target.label()) {
        return Err("That workbench is closing. Try again after it closes.".into());
    }
    super::breakpoint_rules::restore_workbench_rules(&target, &application);
    if switch_here && target.label() != origin.label() {
        let outgoing = state.window_application(&origin).ok();
        if let Some(outgoing) = &outgoing {
            super::persist_window_state(outgoing, &origin.as_ref().window());
        }
        origin.hide().map_err(|error| error.to_string())?;
        state.named.hide(origin.label());
        if let Some(outgoing) = outgoing {
            outgoing.set_visualizers_visible(false);
        }
    }
    application.set_visualizers_visible(true);
    Ok(())
}

#[tauri::command]
pub(super) fn workspace_captures(
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Result<Vec<SavedCapture>, String> {
    let id = state.named.workbench_id_for_action(window.label())?;
    state.named.saved_captures(&id)
}

fn is_capture_name(name: &str) -> bool {
    !name
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':'))
        && Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("tmcap"))
}

fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn check_capture_storage(root: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(root)?;
    if metadata.is_dir() && !is_reparse_point(&metadata) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Workspace storage must be a local folder.",
        ))
    }
}

fn open_workspace_file(path: &Path) -> io::Result<(fs::File, fs::Metadata)> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_reparse_point(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected a regular workspace file.",
        ));
    }
    Ok((file, metadata))
}

fn capture_storage_error(error: io::Error) -> String {
    format!("Saved captures could not be read. {error}")
}

fn capture_saved_at_ms(modified: Option<std::time::SystemTime>) -> Option<u64> {
    modified
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
}

fn saved_captures(root: &Path) -> io::Result<Vec<SavedCapture>> {
    check_capture_storage(root)?;
    let mut files = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_capture_name(&name) {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || is_reparse_point(&metadata) {
            continue;
        }
        let modified = metadata.modified().ok();
        let saved_at_ms = capture_saved_at_ms(modified);
        files.push((
            modified,
            SavedCapture {
                name,
                saved_at_ms,
                size_bytes: metadata.len(),
                file_times: SavedCapture::file_times(&metadata),
            },
        ));
    }
    files.sort_by(|(left_time, left), (right_time, right)| {
        (Reverse(left_time), &left.name).cmp(&(Reverse(right_time), &right.name))
    });
    Ok(files.into_iter().map(|(_, capture)| capture).collect())
}

fn latest_saved_capture(root: &Path) -> io::Result<Option<SavedCapture>> {
    Ok(saved_captures(root)?
        .into_iter()
        .find(|capture| capture.saved_at_ms.is_some()))
}

#[tauri::command]
pub(super) async fn save_workspace_capture(
    name: String,
    review_id: String,
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Result<String, String> {
    let _save = state.named.opening.lock().await;
    let id = state.named.workbench_id_for_action(window.label())?;
    let application = state
        .window_application(&window)
        .map_err(|error| error.message)?;
    keep_capture(
        &state.named.named_location(&id)?,
        &application,
        &name,
        review_id,
    )
    .await
}

fn next_capture_name(root: &Path, name: &str) -> Result<String, String> {
    check_capture_storage(root).map_err(storage_error)?;
    let name = folder_name(&valid_name(name, "capture")?);
    for index in 1..10_000 {
        let filename = if index == 1 {
            format!("{name}.tmcap")
        } else {
            format!("{name} ({index}).tmcap")
        };
        match fs::symlink_metadata(root.join(&filename)) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(filename),
            Err(error) => return Err(format!("Saved captures could not be read. {error}")),
        }
    }
    Err("Choose another capture name.".into())
}

async fn keep_capture(
    root: &Path,
    app: &Application,
    name: &str,
    review_id: String,
) -> Result<String, String> {
    let filename = next_capture_name(root, name)?;
    app.save_workspace_capture(root.join(&filename), review_id)
        .await
        .map_err(|error| error.message)?;
    Ok(filename)
}

pub(super) async fn confirm_close_captures<'a>(
    window: &tauri::Window,
    state: &'a DesktopState,
    mut opening: tokio::sync::MutexGuard<'a, ()>,
) -> Option<CloseCaptures<'a>> {
    let mut decisions = BTreeMap::new();
    loop {
        let last = state.named.last_visible_workbench(window.label());
        if last
            && state
                .named
                .background_marker_review(window.label())
                .is_some()
        {
            return Some(CloseCaptures {
                _opening: opening,
                targets: Vec::new(),
                _composer_publications: Vec::new(),
            });
        }
        let publications = state
            .named
            .lock_closing_composer_publications(window.label(), last)
            .await;
        let eligible = state
            .named
            .capture_close_targets(window.label(), last, &decisions);
        if eligible
            .iter()
            .all(|target| decisions.contains_key(&target.id))
        {
            let targets = eligible
                .into_iter()
                .filter(|target| decisions.get(&target.id).is_some_and(Option::is_some))
                .collect();
            return Some(CloseCaptures {
                _opening: opening,
                targets,
                _composer_publications: publications,
            });
        }
        let pending: Vec<_> = eligible
            .into_iter()
            .filter(|target| !decisions.contains_key(&target.id))
            .collect();
        drop(publications);
        drop(opening);

        let names = pending
            .iter()
            .map(|target| target.name.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let answer = rfd::AsyncMessageDialog::new()
            .set_parent(window)
            .set_title("Save live traffic before closing?")
            .set_description(format!("Keep a snapshot of retained live traffic in these workspaces?\n\n{names}\n\nYes saves the traffic and closes the window. No discards the live traffic. Cancel keeps the window open."))
            .set_buttons(rfd::MessageButtons::YesNoCancel)
            .show()
            .await;
        let save = match answer {
            rfd::MessageDialogResult::Yes => true,
            rfd::MessageDialogResult::No => false,
            _ => return None,
        };
        for target in pending {
            decisions.insert(target.id, save.then_some(target.capture));
        }
        opening = state.named.opening.lock().await;
    }
}

#[tauri::command]
pub(super) fn open_workspace_capture(
    name: String,
    window: WebviewWindow,
    state: tauri::State<'_, DesktopState>,
) -> Result<PathBuf, String> {
    let id = state.named.workbench_id_for_action(window.label())?;
    state.named.saved_capture_path(&id, &name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn saved_capture_list_reports_missing_storage() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path();
        assert!(saved_captures(path).unwrap().is_empty());
        assert_eq!(
            saved_captures(&path.join("missing")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn saved_capture_open_rechecks_changes_within_the_same_millisecond() {
        let profile = tempfile::tempdir().unwrap();
        let store = NamedWorkspaces::load(
            profile.path(),
            Application::new(AppConfig::default()).unwrap(),
        );
        let id = store.create("Receipt".into()).unwrap();
        let path = store.location(&id).unwrap().join("Receipt.tmcap");
        let write = |bytes: &[u8], micros| {
            fs::write(&path, bytes).unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(UNIX_EPOCH + std::time::Duration::from_micros(micros)),
                )
                .unwrap();
        };
        write(b"first", 1_000_100);
        let initial = store.saved_captures(&id).unwrap().pop().unwrap();
        write(b"other", 1_000_200);
        let current = store.saved_captures(&id).unwrap().pop().unwrap();
        assert_eq!(initial.saved_at_ms, current.saved_at_ms);
        assert!(store.open_saved_capture(&id, &initial).is_err());
        assert!(store.open_saved_capture(&id, &current).is_ok());
    }

    #[test]
    fn latest_capture_uses_save_time_instead_of_filename_order() {
        let profile = tempfile::tempdir().unwrap();
        for (name, micros, bytes) in [
            ("A older.tmcap", 10_000_100, 41),
            ("Z newer.TMCAP", 10_000_900, 10),
            ("Unrelated.har", 30_000_000, 2),
        ] {
            let file = fs::File::create(profile.path().join(name)).unwrap();
            file.set_len(bytes).unwrap();
            file.set_times(
                fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_micros(micros)),
            )
            .unwrap();
        }
        fs::create_dir(profile.path().join("Folder.tmcap")).unwrap();
        let files = saved_captures(profile.path()).unwrap();
        assert_eq!(
            files
                .iter()
                .map(|file| (file.name.as_str(), file.size_bytes))
                .collect::<Vec<_>>(),
            [("Z newer.TMCAP", 10), ("A older.tmcap", 41)]
        );
        let latest = latest_saved_capture(profile.path()).unwrap().unwrap();
        assert_eq!(latest.name, "Z newer.TMCAP");
        assert_eq!(latest.saved_at_ms, Some(10_000));
    }

    #[tokio::test]
    async fn empty_workspace_saves_leave_the_capture_library_unchanged() {
        let profile = tempfile::tempdir().unwrap();
        let app = Application::new(config(profile.path())).unwrap();
        for selection in [
            None,
            Some(transmog_app::comparison::ComparisonScope::Selected { ids: Vec::new() }),
        ] {
            let review_id = app.review_traffic_export(selection).unwrap().id;
            assert!(
                keep_capture(profile.path(), &app, "Empty", review_id)
                    .await
                    .unwrap_err()
                    .contains("no retained traffic")
            );
        }
        assert!(saved_captures(profile.path()).unwrap().is_empty());
        assert!(latest_saved_capture(profile.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn startup_fallback_initializes_retention_and_skips_archived_workspaces() {
        let profile = tempfile::tempdir().unwrap();
        let state = super::super::tests::isolated_proxy_desktop(profile.path()).await;
        let store = &state.named;
        let broken = store.create("Unavailable".into()).unwrap();
        let fallback = store.create("Recent".into()).unwrap();
        let root = store.location(UNNAMED).unwrap();
        store
            .change(UNNAMED, Some("First".into()), None, None)
            .unwrap();
        fs::write(root.join(Application::WORKSPACE_TRAFFIC_CHECKPOINT), []).unwrap();
        let folder = store.location(&broken).unwrap();
        fs::rename(&folder, profile.path().join("original")).unwrap();
        fs::write(&folder, b"workspace folder unavailable").unwrap();
        write_atomic(&store.root.join("last-workspace"), broken.as_bytes()).unwrap();

        assert!(store.load_workbench(Some(broken), &state).await.is_err());
        assert_eq!(store.load_workbench(None, &state).await.unwrap().0, UNNAMED);
        assert!(store.traffic_retention(UNNAMED).unwrap().0.enabled());
        store
            .edit_library_entry(UNNAMED, LibraryEdit::SetArchived(true))
            .unwrap();
        assert!(
            store
                .load_workbench(Some(UNNAMED.into()), &state)
                .await
                .is_err()
        );
        assert_eq!(
            store.load_workbench(None, &state).await.unwrap().0,
            fallback
        );
    }

    #[tokio::test]
    async fn named_workspaces_share_the_desktop_diagnostics_log_and_build_identity() {
        use transmog_app::DiagnosticLevel;

        let profile = tempfile::tempdir().unwrap();
        let state = super::super::tests::isolated_proxy_desktop(profile.path()).await;
        let id = state.named.create("Checkout".into()).unwrap();
        let named = state.named.get_or_load(&id, &state).await.unwrap();
        named.record_diagnostic(
            DiagnosticLevel::Info,
            "desktop",
            "named-diagnostics-test",
            "Named workspace diagnostic",
        );
        let desktop = state
            .application
            .diagnostics(super::super::runtime_diagnostics());
        let workspace = named.diagnostics(super::super::runtime_diagnostics());
        assert_eq!(workspace.build, desktop.build);
        assert_eq!(workspace.events, desktop.events);
        assert!(
            workspace
                .events
                .iter()
                .any(|event| event.code == "named-diagnostics-test")
        );
        let log = fs::read_to_string(&state.diagnostics_path).unwrap();
        assert!(
            log.lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .any(|event| event["code"] == "named-diagnostics-test")
        );
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "Keep the two live listeners and recording assertions in one fixture lifetime."
    )]
    async fn background_workspace_retains_its_listener_rules_and_recording() {
        use transmog_app::{
            AutomationRuleSet, CaptureReadModel, CaptureStartRequest, ProxyStartRequest,
            SessionQueryInput,
        };
        use transmog_automation::{RequestActions, ResponseActions, Rule, RuleMatcher};

        let profile = tempfile::tempdir().unwrap();
        let state = super::super::tests::isolated_proxy_desktop(profile.path()).await;
        let a = state.application.clone();
        let id_b = state.named.create("Billing sandbox".into()).unwrap();
        let b = state.named.get_or_load(&id_b, &state).await.unwrap();
        state.named.bind("unnamed", "main").unwrap();
        state.named.focused("main");
        for (application, label) in [(&a, "checkout"), (&b, "billing")] {
            let mut document = AutomationRuleSet::default();
            document.rules.push(Rule {
                id: label.into(),
                display_name: None,
                enabled: true,
                revision: 1,
                priority: 0,
                matcher: RuleMatcher::default(),
                request: RequestActions::default(),
                response: ResponseActions {
                    replace_body: Some(label.as_bytes().to_vec()),
                    ..Default::default()
                },
            });
            let candidate = application.validate_automation(document).unwrap();
            application
                .activate_automation(&candidate.candidate_id)
                .unwrap();
        }
        let start = ProxyStartRequest {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        };
        let addr_a = a
            .start_https_tunnels(start.clone(), None)
            .await
            .unwrap()
            .listener
            .unwrap();
        let occupied = ProxyStartRequest {
            listen: addr_a.parse().unwrap(),
            ..start.clone()
        };
        assert!(b.start_https_tunnels(occupied, None).await.is_err());
        let addr_b = b
            .start_https_tunnels(start, None)
            .await
            .unwrap()
            .listener
            .unwrap();
        assert_ne!(addr_a, addr_b);
        let path = profile.path().join("background.tmcap");
        a.start_capture(CaptureStartRequest {
            path: path.clone(),
            password: None,
            max_file_bytes: u64::MAX,
            include_network_context: false,
            retain_body_samples: true,
            redact_sensitive_headers: false,
        })
        .await
        .unwrap();
        state.named.bind(&id_b, "workspace-b").unwrap();
        state.named.focused("workspace-b");
        state.named.hide("main");
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = origin.local_addr().unwrap();
        let upstream = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut stream, _) = origin.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                    )
                    .await
                    .unwrap();
            }
        });
        let request = async |listener: &str, label: &str| {
            let mut stream = tokio::net::TcpStream::connect(listener).await.unwrap();
            stream.write_all(format!("GET http://{addr}/cart HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = Vec::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                stream.read_to_end(&mut response),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(String::from_utf8_lossy(&response).contains(label));
        };
        request(&addr_a, "checkout").await;
        request(&addr_b, "billing").await;
        assert!(matches!(
            a.capture_status(),
            CaptureReadModel::Active { .. }
        ));
        assert_eq!(
            a.query_sessions(SessionQueryInput::default())
                .unwrap()
                .total_matched,
            1
        );
        let billing = b.query_sessions(SessionQueryInput::default()).unwrap();
        assert_eq!(billing.total_matched, 1);
        state
            .named
            .change("unnamed", Some("Checkout".into()), None, Some(true))
            .unwrap();
        state.named.change(&id_b, None, None, Some(true)).unwrap();
        let current = state
            .named
            .capture_close_targets("workspace-b", false, &BTreeMap::new());
        assert_eq!(
            current
                .iter()
                .map(|target| target.id.as_str())
                .collect::<Vec<_>>(),
            [id_b.as_str()]
        );
        let plan = CloseCaptures {
            _opening: state.named.opening.lock().await,
            targets: current,
            _composer_publications: Vec::new(),
        };
        let target = &plan.targets[0];
        b.save_workspace_live_capture(target.root.join("History.tmcap"))
            .await
            .unwrap();
        assert_eq!(
            saved_captures(&target.root)
                .unwrap()
                .into_iter()
                .map(|capture| capture.name)
                .collect::<Vec<_>>(),
            ["History.tmcap"]
        );
        b.import_trace(
            transmog_app::TraceImportRequest {
                path: target.root.join("History.tmcap"),
                password: None,
                operation_id: "history".into(),
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        assert_eq!(
            b.query_sessions(SessionQueryInput::default())
                .unwrap()
                .total_matched,
            2
        );
        request(&addr_b, "billing").await;
        upstream.await.unwrap();
        b.shutdown().await.unwrap();
        b.add_trace_marker(&billing.sessions[0].id, "request", "Check cart".into())
            .unwrap();
        plan.save_after_stop().await.unwrap();
        assert!(
            b.has_marker_changes(),
            "A close snapshot must not dismiss the marker review"
        );
        let snapshot = b
            .import_capture(transmog_app::ImportRequest {
                path: target.root.join("Saved on close.tmcap"),
                password: None,
                max_file_bytes: u64::MAX,
            })
            .await
            .unwrap();
        assert_eq!(
            snapshot.exchanges, 2,
            "Include traffic received between the prompt and shutdown, excluding imported copies"
        );
        drop(plan);
        let all = state
            .named
            .capture_close_targets("workspace-b", true, &BTreeMap::new());
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|target| target.id == "unnamed"));
        assert!(matches!(
            a.capture_status(),
            CaptureReadModel::Active { .. }
        ));
        a.shutdown().await.unwrap();
        let kept = a
            .import_capture(transmog_app::ImportRequest {
                path,
                password: None,
                max_file_bytes: u64::MAX,
            })
            .await
            .unwrap();
        assert!(kept.sealed);
        assert_eq!(kept.exchanges, 1);

        let mut both = CloseCaptures {
            _opening: state.named.opening.lock().await,
            targets: all,
            _composer_publications: Vec::new(),
        };
        let first_root = both.targets[0].root.clone();
        let count = saved_captures(&first_root).unwrap().len();
        let second_root =
            std::mem::replace(&mut both.targets[1].root, profile.path().join("missing"));
        assert!(both.save_after_stop().await.is_err());
        assert_eq!(saved_captures(&first_root).unwrap().len(), count);
        both.targets[1].root = second_root;
        both.save_after_stop().await.unwrap();
        assert_eq!(saved_captures(&first_root).unwrap().len(), count + 1);
    }

    #[tokio::test]
    async fn close_requests_are_claimed_per_workbench_and_can_retry() {
        let profile = tempfile::tempdir().unwrap();
        let store = NamedWorkspaces::load(
            profile.path(),
            Application::new(AppConfig::default()).unwrap(),
        );
        let other = store.create("Comparison".into()).unwrap();
        store.bind("unnamed", "main").unwrap();
        store.bind(&other, "workspace-comparison").unwrap();
        store.focused("main");
        store.focused("workspace-comparison");
        let main_send = store.composer_publication_lock("unnamed").unwrap();
        let other_send = store.composer_publication_lock(&other).unwrap();
        let close = store
            .lock_closing_composer_publications("workspace-comparison", false)
            .await;
        assert!(main_send.try_lock().is_ok());
        assert!(other_send.try_lock().is_err());
        drop(close);
        let last_close = store
            .lock_closing_composer_publications("workspace-comparison", true)
            .await;
        assert!(main_send.try_lock().is_err());
        assert!(other_send.try_lock().is_err());
        drop(last_close);
        assert!(store.can_publish_composer("workspace-comparison", &other));
        assert!(store.begin_close("workspace-comparison"));
        assert!(store.can_publish_composer("workspace-comparison", &other));
        assert!(store.begin_close("main"));
        assert!(!store.begin_close("workspace-comparison"));
        assert_eq!(
            store.workbench_id_for_action("main"),
            Err("This workbench is closing.")
        );
        store.hide("workspace-comparison");
        assert!(!store.can_publish_composer("workspace-comparison", &other));
        assert!(!store.focused("workspace-comparison"));
        assert_eq!(store.active_window().as_deref(), Some("main"));
        store.cancel_close("workspace-comparison");
        assert!(store.focused("workspace-comparison"));
        assert!(store.can_publish_composer("workspace-comparison", &other));
        assert_eq!(
            store.workbench_id_for_action("workspace-comparison"),
            Ok(other.clone())
        );
        assert_eq!(
            store.active_window().as_deref(),
            Some("workspace-comparison")
        );
        assert!(store.begin_close("workspace-comparison"));
        store.unbind("workspace-comparison");
        store.bind(&other, "workspace-next").unwrap();
        assert!(!store.can_publish_composer("workspace-comparison", &other));
    }

    #[test]
    fn a_workspace_binding_survives_a_second_open_until_removal() {
        let profile = tempfile::tempdir().unwrap();
        let store = NamedWorkspaces::load(
            profile.path(),
            Application::new(AppConfig::default()).unwrap(),
        );
        let comparison = store.create("Comparison".into()).unwrap();
        store.bind("unnamed", "main").unwrap();
        assert!(store.bind("unnamed", "workspace-next").is_err());
        assert!(store.bind(&comparison, "main").is_err());
        assert_eq!(
            store.window_for_workspace("unnamed"),
            Ok(Some("main".into()))
        );
        assert!(store.begin_close("main"));
        assert!(store.window_for_workspace("unnamed").is_err());
        assert!(store.bind("unnamed", "workspace-next").is_err());
        store.unbind("main");
        store.bind("unnamed", "workspace-next").unwrap();
        assert_eq!(
            store.window_for_workspace("unnamed"),
            Ok(Some("workspace-next".into()))
        );
    }

    #[test]
    fn hidden_workbench_still_blocks_an_update() {
        let profile = tempfile::tempdir().unwrap();
        let store = NamedWorkspaces::load(
            profile.path(),
            Application::new(AppConfig::default()).unwrap(),
        );
        let other = store.create("Comparison".into()).unwrap();
        store.bind("unnamed", "main").unwrap();
        store.focused("main");
        store.bind(&other, "comparison").unwrap();
        assert_eq!(store.active_window().as_deref(), Some("main"));
        assert_eq!(
            store.other_workbench_name("main").as_deref(),
            Some("Comparison")
        );
        store.unbind("comparison");
        assert!(store.other_workbench_name("main").is_none());
    }

    #[test]
    fn the_unnamed_workbench_can_be_the_last_used_workspace() {
        let profile = tempfile::tempdir().unwrap();
        let app = Application::new(AppConfig::default()).unwrap();
        let store = NamedWorkspaces::load(profile.path(), app.clone());
        let other = store.create("Comparison".into()).unwrap();
        store.bind(&other, "comparison").unwrap();
        store.focused("comparison");
        assert_eq!(store.startup_candidates()[0], other);
        store.bind("unnamed", "main").unwrap();
        store.focused("main");
        assert_eq!(
            NamedWorkspaces::load(profile.path(), app).startup_candidates()[0],
            "unnamed"
        );
    }

    #[tokio::test]
    async fn a_recording_without_a_window_or_listener_is_in_the_background() {
        let profile = tempfile::tempdir().unwrap();
        let app = Application::new(AppConfig::default()).unwrap();
        let store = NamedWorkspaces::load(profile.path(), app.clone());
        store
            .change(UNNAMED, Some("Background recording".into()), None, None)
            .unwrap();
        store
            .edit_library_entry(UNNAMED, LibraryEdit::SetArchived(true))
            .unwrap();
        app.start_capture(transmog_app::CaptureStartRequest {
            path: profile.path().join("background.tmcap"),
            password: None,
            max_file_bytes: u64::MAX,
            include_network_context: false,
            retain_body_samples: true,
            redact_sensitive_headers: false,
        })
        .await
        .unwrap();
        let (active, rows) = store.summaries();
        assert!(active.is_none());
        assert_eq!(rows[0].state, "background");
        assert!(rows[0].recording);
        assert!(rows[0].routing.is_none());
        assert!(rows[0].archived);
        assert!(store.window_for_workspace(UNNAMED).is_err());
        store
            .edit_library_entry(UNNAMED, LibraryEdit::SetArchived(false))
            .unwrap();
        assert_eq!(store.window_for_workspace(UNNAMED), Ok(None));
        assert!(store.summaries().1[0].recording);
        app.stop_capture().await.unwrap();
        assert_eq!(store.summaries().1[0].state, "closed");
    }

    #[tokio::test]
    async fn queued_reopen_waits_for_the_native_window_to_unbind() {
        let profile = tempfile::tempdir().unwrap();
        let app = Application::new(AppConfig::default()).unwrap();
        let store = NamedWorkspaces::load(profile.path(), app);
        store.bind("unnamed", "main").unwrap();
        assert!(store.begin_close("main"));
        let removal = store.wait_for_window_removal("main");
        tokio::pin!(removal);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                removal.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        store.unbind("main");
        tokio::time::timeout(std::time::Duration::from_secs(1), removal)
            .await
            .unwrap();
    }

    #[test]
    fn duplicating_workspace_copies_saved_setup_without_capture_or_lock_files() {
        let profile = tempfile::tempdir().unwrap();
        let app = Application::new(AppConfig::default()).unwrap();
        let store = NamedWorkspaces::load(profile.path(), app);
        let id = store.create("Checkout".into()).unwrap();
        let source = store.location(&id).unwrap();
        let asset_dir = source.join("assets/responses");
        fs::create_dir_all(&asset_dir).unwrap();
        fs::write(asset_dir.join("receipt"), b"receipt").unwrap();
        for name in [
            "automation.0.json",
            "scripts.0.json",
            "extensions.json",
            "scripts.lock",
            "Traffic.tmcap",
        ] {
            fs::write(source.join(name), name).unwrap();
        }
        let copy = store
            .create_from("Checkout copy".into(), Some(&source))
            .unwrap();
        let copy = store.location(&copy).unwrap();
        for name in ["automation.0.json", "scripts.0.json", "extensions.json"] {
            assert_eq!(fs::read_to_string(copy.join(name)).unwrap(), name);
        }
        assert_eq!(
            fs::read(copy.join("assets/responses/receipt")).unwrap(),
            b"receipt"
        );
        assert!(!copy.join("scripts.lock").exists());
        assert!(!copy.join("Traffic.tmcap").exists());
    }

    #[test]
    fn a_new_source_generation_invalidates_the_staged_setup() {
        let source = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        fs::write(source.path().join("automation.0.json"), b"first generation").unwrap();
        let files = setup_files(source.path()).unwrap();
        fs::write(source.path().join("automation.1.json"), b"new generation").unwrap();
        assert_eq!(
            copy_settings(source.path(), stage.path(), &files)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let files = setup_files(source.path()).unwrap();
        copy_settings(source.path(), stage.path(), &files).unwrap();
        assert_eq!(
            fs::read(stage.path().join("automation.1.json")).unwrap(),
            b"new generation"
        );
    }

    #[test]
    fn workspace_manifest_is_independent_of_older_canary_state() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        fs::write(
            root.join("preferences.00000000000000000001.json"),
            b"older invalid settings",
        )
        .unwrap();
        fs::write(root.join("original.tmcap"), b"untouched artifact").unwrap();
        let app = Application::new(AppConfig::default()).unwrap();
        let store = NamedWorkspaces::load(root, app.clone());
        assert_eq!(store.summaries().1.len(), 1);
        store.bind("unnamed", "main").unwrap();
        store
            .change(
                "unnamed",
                Some("Checkout staging".into()),
                Some(true),
                Some(true),
            )
            .unwrap();
        store.focused("main");
        let billing = store.create("Billing".into()).unwrap();
        store
            .change(&billing, Some("Billing QA".into()), None, None)
            .unwrap();
        let staged = store.root.join(".workspace-interrupted");
        save_manifest(
            &staged,
            &Manifest {
                version: 1,
                id: "1234567890abcdef1234567890abcdef".into(),
                name: "Interrupted copy".into(),
                pinned: false,
                ask_to_save_on_close: false,
                recent_order: 0,
                archived: false,
            },
        )
        .unwrap();
        let reopened = NamedWorkspaces::load(root, app);
        let rows = reopened.summaries().1;
        assert_eq!(rows.len(), 2);
        assert_eq!(reopened.startup_candidates()[0], "unnamed");
        assert!(rows.iter().any(|row| row.workspace_id == "unnamed"
            && row.name == "Checkout staging"
            && row.pinned));
        assert!(
            rows.iter()
                .any(|row| row.workspace_id == billing && row.name == "Billing QA")
        );
        assert_eq!(
            fs::read(root.join("original.tmcap")).unwrap(),
            b"untouched artifact"
        );
        assert_eq!(
            fs::read(root.join("preferences.00000000000000000001.json")).unwrap(),
            b"older invalid settings"
        );
    }

    #[test]
    fn closed_workspace_archive_and_rename_survive_restart_and_preserve_files() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let app = Application::new(AppConfig::default()).unwrap();
        let store = NamedWorkspaces::load(root, app.clone());
        let older = store.create("Checkout".into()).unwrap();
        let newer = store.create("Checkout".into()).unwrap();
        let folder = store.location(&newer).unwrap();
        let capture = folder.join("Checkout trace.tmcap");
        fs::write(&capture, b"saved evidence").unwrap();
        store.bind(&older, "workspace-a").unwrap();
        assert!(store.focused("workspace-a"));
        store.bind(&newer, "workspace-b").unwrap();
        assert!(store.focused("workspace-b"));
        store.hide("workspace-b");
        assert!(
            store
                .edit_library_entry(&newer, LibraryEdit::SetArchived(true))
                .is_err()
        );
        assert!(
            store
                .edit_library_entry(&newer, LibraryEdit::Rename("New name".into()))
                .is_err()
        );
        store.unbind("workspace-b");
        store
            .edit_library_entry(&newer, LibraryEdit::Rename("Checkout QA".into()))
            .unwrap();
        store
            .edit_library_entry(&newer, LibraryEdit::SetArchived(true))
            .unwrap();

        let reopened = NamedWorkspaces::load(root, app);
        let (_, rows) = reopened.summaries();
        let old_row = rows.iter().find(|row| row.workspace_id == older).unwrap();
        let new_row = rows.iter().find(|row| row.workspace_id == newer).unwrap();
        assert!(new_row.recent_order > old_row.recent_order);
        assert!(new_row.archived);
        assert_eq!(new_row.name, "Checkout QA");
        assert_ne!(new_row.folder_name, old_row.folder_name);
        assert!(!reopened.startup_candidates().contains(&newer));
        assert!(reopened.window_for_workspace(&newer).is_err());
        assert_eq!(
            reopened
                .saved_capture_path(&newer, "Checkout trace.tmcap")
                .unwrap(),
            capture
        );
        assert_eq!(fs::read(&capture).unwrap(), b"saved evidence");
        for name in [
            "../Checkout trace.tmcap",
            "a\\Checkout trace.tmcap",
            "a:Checkout trace.tmcap",
            "Checkout trace.tmcap.",
        ] {
            assert!(reopened.saved_capture_path(&newer, name).is_err());
        }
        reopened
            .edit_library_entry(&newer, LibraryEdit::SetArchived(false))
            .unwrap();
        assert_eq!(reopened.window_for_workspace(&newer), Ok(None));
        let manifest = read_manifest(&folder).unwrap();
        assert!(!manifest.archived);
        assert_eq!(manifest.id, newer);
        assert_eq!(manifest.recent_order, new_row.recent_order);
    }
}
