//! A workspace's automatic Traffic copy is independent of its explicitly saved captures.
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use transmog_app::{Application, DiagnosticLevel, PreparedTraceImport, TraceImportRequest};

#[derive(Default)]
pub(super) struct TrafficRetention {
    operation: tokio::sync::Mutex<Runtime>,
    enabled: AtomicBool,
    error: tokio::sync::watch::Sender<Option<String>>,
}

#[derive(Default)]
struct Runtime {
    initialized: bool,
    restored: bool,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

impl TrafficRetention {
    pub(super) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub(super) fn error(&self) -> Option<String> {
        self.error.borrow().clone()
    }

    pub(super) fn error_changes(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.error.subscribe()
    }

    fn report(&self, app: &Application, error: Option<String>) {
        self.error.send_if_modified(|last| {
            if *last == error {
                return false;
            }
            if let Some(message) = &error {
                app.record_diagnostic(
                    DiagnosticLevel::Error,
                    "workspace",
                    "traffic-retention",
                    message,
                );
            }
            *last = error;
            true
        });
    }

    pub(super) async fn initialize(self: &Arc<Self>, root: &Path, app: &Application) {
        let mut run = self.operation.lock().await;
        if run.initialized {
            return;
        }
        let path = root.join(Application::WORKSPACE_TRAFFIC_CHECKPOINT);
        let (file, metadata) = match super::check_capture_storage(root)
            .and_then(|()| super::open_workspace_file(&path))
        {
            Ok(opened) => opened,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                run.initialized = true;
                return;
            }
            Err(e) => {
                run.initialized = true;
                self.enabled.store(true, Ordering::Release);
                self.report(
                    app,
                    Some(format!("Retained traffic could not be read. {e}")),
                );
                return;
            }
        };
        self.enabled.store(true, Ordering::Release);
        let result = async {
            if metadata.len() != 0 {
                let source = tokio::task::spawn_blocking(move || prepare_restore(file, path))
                    .await
                    .map_err(|_| "The retained traffic reader stopped.".to_owned())??;
                app.import_prepared_trace(source.require_sealed_native(), None, Arc::new(|_| {}))
                    .await
                    .map_err(|error| error.message)?;
            }
            run.worker = Some(self.start_worker(root.to_owned(), app)?);
            run.restored = true;
            Ok::<_, String>(())
        }
        .await;
        run.initialized = true;
        if let Err(message) = result {
            self.report(
                app,
                Some(format!("Could not resume retained traffic. {message}")),
            );
        }
    }

    pub(super) async fn set(
        self: &Arc<Self>,
        root: &Path,
        app: &Application,
        enabled: bool,
    ) -> Result<(), String> {
        let mut run = self.operation.lock().await;
        if self.enabled() == enabled {
            return Ok(());
        }
        super::check_capture_storage(root).map_err(|e| e.to_string())?;
        if enabled {
            // Subscribe before snapshotting so arrivals during the first save are observed.
            let worker = self.start_worker(root.to_owned(), app)?;
            if let Err(error) = app.checkpoint_workspace_traffic(root).await {
                worker.abort();
                return Err(error.message);
            }
            run.worker = Some(worker);
        } else {
            match fs::remove_file(root.join(Application::WORKSPACE_TRAFFIC_CHECKPOINT)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!(
                        "The automatic traffic copy could not be removed. {e}"
                    ));
                }
            }
            if let Some(worker) = run.worker.take() {
                worker.abort();
            }
        }
        run.initialized = true;
        run.restored = true;
        self.enabled.store(enabled, Ordering::Release);
        self.report(app, None);
        Ok(())
    }

    fn start_worker(
        self: &Arc<Self>,
        root: PathBuf,
        app: &Application,
    ) -> Result<tokio::task::JoinHandle<()>, String> {
        let mut changes = app
            .session_service()
            .catalog()
            .subscribe()
            .map_err(|e| e.to_string())?;
        let owner = Arc::downgrade(self);
        let mut sources = app.subscribe_trace_source_changes();
        let app = app.clone();
        Ok(tokio::spawn(async move {
            loop {
                tokio::select! {
                    delta = changes.recv() => if delta.is_err() { return; },
                    source = sources.changed() => if source.is_err() { return; },
                }
                loop {
                    // Coalesce activity and retry storage errors even if capture has stopped.
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    changes.skip_pending();
                    sources.borrow_and_update();
                    let Some(owner) = owner.upgrade() else {
                        return;
                    };
                    match owner.flush(&root, &app).await {
                        Ok(true) => break,
                        Ok(false) => return,
                        Err(_) => {}
                    }
                }
            }
        }))
    }

    pub(super) async fn flush(&self, root: &Path, app: &Application) -> Result<bool, String> {
        let run = self.operation.lock().await;
        if !self.enabled() {
            return Ok(false);
        }
        if !run.restored {
            return Err(self
                .error()
                .unwrap_or_else(|| "The automatic traffic copy could not be restored.".into()));
        }
        let result = match super::check_capture_storage(root) {
            Ok(()) => app
                .checkpoint_workspace_traffic(root)
                .await
                .map_err(|error| error.message),
            Err(error) => Err(error.to_string()),
        };
        self.report(
            app,
            result
                .as_ref()
                .err()
                .map(|e| format!("Could not keep this workspace’s traffic. {e}")),
        );
        result.map(|()| true)
    }
}

fn prepare_restore(mut original: fs::File, path: PathBuf) -> Result<PreparedTraceImport, String> {
    // Lazy body reads can outlive many checkpoints. Give them an anonymous
    // file so Windows can replace or remove the workspace's automatic copy.
    let mut backing =
        tempfile::tempfile_in(path.parent().ok_or("Workspace folder is unavailable.")?)
            .map_err(|e| e.to_string())?;
    io::copy(&mut original, &mut backing).map_err(|e| e.to_string())?;
    PreparedTraceImport::from_file(
        TraceImportRequest {
            operation_id: "restore-workspace-traffic".into(),
            path,
            password: None,
            max_file_bytes: u64::MAX,
        },
        backing,
    )
    .map_err(|error| error.message)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn import_receipt(root: &Path, app: &Application) {
        let path = root.join("sample.har");
        let fixture = serde_json::json!({"log": {"version": "1.2", "entries": [{
            "startedDateTime": "2026-01-01T00:00:00Z",
            "time": 5,
            "request": {"method": "GET", "url": "https://example.test/receipt", "headers": []},
            "response": {"status": 200, "headers": [], "content": {"text": "receipt body"}}
        }]}});
        fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
        app.import_trace(
            TraceImportRequest {
                path,
                operation_id: "user-import".into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn retained_traffic_restarts_without_duplication_and_clear_and_opt_out_are_durable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let app = || Application::new(super::super::config(root)).unwrap();
        let retained = || Arc::new(TrafficRetention::default());
        let checkpoint = root.join(Application::WORKSPACE_TRAFFIC_CHECKPOINT);
        {
            let app = app();
            let retention = retained();
            retention.initialize(root, &app).await;
            import_receipt(root, &app).await;
            assert!(!retention.flush(root, &app).await.unwrap());
            assert!(!checkpoint.exists());
            retention.set(root, &app, true).await.unwrap();
        }
        let mut sources = None;
        for reopen in 0..3 {
            let app = app();
            let retention = retained();
            retention.initialize(root, &app).await;
            retention.initialize(root, &app).await;
            assert!(retention.enabled());
            assert_eq!(retention.error(), None);
            assert!(app.status().listener.is_none());
            let ids = app.session_service().catalog().ordered_visible_ids();
            assert_eq!(ids.len(), 1);
            let count = app.trace_metadata_list().len();
            assert_eq!(count, *sources.get_or_insert(count));
            if reopen == 2 {
                app.clear_traffic().await.unwrap();
            }
            assert!(retention.flush(root, &app).await.unwrap());
            if reopen < 2 {
                let body = app
                    .read_body_range(transmog_app::BodyRangeRequest {
                        session_id: format!("{:032x}", ids[0].0),
                        boundary: "client-response".into(),
                        offset: "0".into(),
                        max_bytes: None,
                    })
                    .await
                    .unwrap();
                assert_eq!(body.bytes, b"receipt body");
            }
        }
        let app = app();
        let retention = retained();
        retention.initialize(root, &app).await;
        assert_eq!(fs::metadata(&checkpoint).unwrap().len(), 0);
        assert!(app.trace_metadata_list().is_empty());
        assert_eq!(
            app.session_service().catalog().ordered_visible_ids().len(),
            0
        );
        retention.set(root, &app, false).await.unwrap();
        assert!(!checkpoint.exists());
    }

    #[tokio::test]
    async fn adding_a_marker_to_idle_traffic_updates_the_automatic_copy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let app = Application::new(super::super::config(root)).unwrap();
        import_receipt(root, &app).await;
        let owner = Arc::new(TrafficRetention::default());
        owner.set(root, &app, true).await.unwrap();
        let checkpoint = root.join(Application::WORKSPACE_TRAFFIC_CHECKPOINT);
        let initial = fs::read(&checkpoint).unwrap();
        let id = app.session_service().catalog().ordered_visible_ids()[0];
        app.add_trace_marker(
            &format!("{:032x}", id.0),
            "request",
            "Investigate receipt".into(),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(45), async {
            while fs::read(&checkpoint).unwrap() == initial {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("marker persisted without additional traffic or a close");
        drop(owner);
        drop(app);
        let reopened = Application::new(super::super::config(root)).unwrap();
        let owner = Arc::new(TrafficRetention::default());
        owner.initialize(root, &reopened).await;
        assert_eq!(owner.error(), None);
        assert!(
            reopened
                .trace_marker_reviews()
                .unwrap()
                .iter()
                .any(|review| {
                    review
                        .markers
                        .iter()
                        .any(|marker| marker.note == "Investigate receipt")
                })
        );
    }

    #[tokio::test]
    async fn a_recoverable_prefix_is_preserved_until_an_explicit_import() {
        use transmog_capture::{CaptureLimits, CaptureRecord, CaptureRecordKind, CaptureWriter};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join(Application::WORKSPACE_TRAFFIC_CHECKPOINT);
        let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
        writer
            .append(&CaptureRecord {
                exchange_id: 1,
                sequence: 1,
                kind: CaptureRecordKind::Unknown {
                    kind: "fixture".into(),
                    payload: serde_json::Value::Null,
                },
            })
            .unwrap();
        let partial = writer.into_inner().unwrap();
        fs::write(&path, &partial).unwrap();
        let app = Application::new(super::super::config(root)).unwrap();
        let retention = Arc::new(TrafficRetention::default());
        retention.initialize(root, &app).await;
        assert!(
            retention
                .flush(root, &app)
                .await
                .unwrap_err()
                .contains("complete native capture")
        );
        assert_eq!(fs::read(&path).unwrap(), partial);
        assert!(app.trace_metadata_list().is_empty());
        let recovered = app
            .import_trace(
                TraceImportRequest {
                    operation_id: "manual-recovery".into(),
                    path,
                    password: None,
                    max_file_bytes: u64::MAX,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        assert_eq!(recovered.trace.sessions, 1);
    }

    #[tokio::test]
    async fn unreadable_retained_traffic_survives_until_the_user_turns_retention_off() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join(Application::WORKSPACE_TRAFFIC_CHECKPOINT);
        fs::write(&path, b"unrecognized checkpoint").unwrap();
        let app = Application::new(super::super::config(root)).unwrap();
        let retention = Arc::new(TrafficRetention::default());
        retention.initialize(root, &app).await;
        assert!(retention.enabled());
        assert!(retention.flush(root, &app).await.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"unrecognized checkpoint");
        retention.set(root, &app, false).await.unwrap();
        assert!(!path.exists());
    }
}
