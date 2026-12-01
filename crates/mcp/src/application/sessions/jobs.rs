//! Bounded, idempotent capture operations. Passwords enter only through trusted desktop UI.
use super::*;
use std::fs::File;

type SavedSource = Box<dyn FnOnce() -> Result<(String, File), Error> + Send>;

enum CaptureRequest<'a> {
    InSession(&'a Arc<Record>),
    Saved(SavedSource),
}

pub(super) struct Job {
    owner: String,
    revision: u64,
    id: String,
    fingerprint: Vec<u8>,
    record: std::sync::Weak<Record>,
    session_id: String,
    name: String,
    native_id: String,
    path: Option<PathBuf>,
    archive_member: Option<String>,
    opens_session: bool,
    cancel: tokio::sync::watch::Sender<bool>,
    state: Mutex<JobState>,
}
struct JobState {
    status: &'static str,
    running: bool,
    source: Option<PreparedTraceImport>,
    capture_id: Option<String>,
    result: Option<Value>,
    error: Option<Error>,
    completed: u64,
    total: u64,
}
impl Job {
    async fn prepare_source(
        &self,
        application: &Application,
        saved: Option<SavedSource>,
    ) -> Result<Option<PreparedTraceImport>, Error> {
        let source = self.lock().source.clone();
        if let Some(source) = source {
            Ok(Some(source))
        } else if let Some(saved) = saved {
            let native_id = self.native_id.clone();
            tokio::task::spawn_blocking(move || {
                let (name, file) = saved()?;
                PreparedTraceImport::from_file(
                    TraceImportRequest {
                        path: PathBuf::from(name),
                        operation_id: native_id,
                        password: None,
                        max_file_bytes: 1024 * 1024 * 1024,
                    },
                    file,
                )
                .map(Some)
                .map_err(app_error)
            })
            .await
            .map_err(|_| invalid("Capture source worker failed."))?
        } else if let Some(path) = self.path.clone() {
            let application = application.clone();
            let native_id = self.native_id.clone();
            tokio::task::spawn_blocking(move || {
                application.prepare_trace_import(TraceImportRequest {
                    path,
                    operation_id: native_id,
                    password: None,
                    max_file_bytes: 1024 * 1024 * 1024,
                })
            })
            .await
            .map_err(|_| invalid("Capture source worker failed."))
            .and_then(|result| result.map(Some).map_err(app_error))
        } else {
            Ok(None)
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, JobState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn summary(&self) -> Value {
        let state = self.lock();
        json!({"name":self.name,"operationId":self.id,"sessionId":self.session_id,"state":state.status,"cancelRequested":*self.cancel.borrow(),"completed":state.completed,"total":state.total,"result":state.result,"error":state.error,"actionRequired":if state.status=="waiting-password" {Some("Enter the capture password in Transmog's agent activity panel.")}else{None}})
    }
    fn cancel(&self) {
        let mut state = self.lock();
        if !matches!(state.status, "pending" | "waiting-password") {
            return;
        }
        self.cancel.send_replace(true);
        if !state.running && state.status == "waiting-password" {
            state.status = "cancelled";
            state.source = None;
        }
    }
}
impl AgentApplication {
    /// Opens a trusted workspace capture in a new private session. The desktop
    /// resolves the authorized capture ID to a pinned source on a file worker.
    ///
    /// # Errors
    /// Rejects stale grants, inaccessible workspaces and conflicting or exhausted operations.
    pub fn open_workspace_capture(
        self: &Arc<Self>,
        grant: &Grant,
        input: &Value,
        source: impl FnOnce() -> Result<(String, File), Error> + Send + 'static,
    ) -> Result<Value, Error> {
        self.check_instance(input)?;
        self.check_current_grant(grant)?;
        grant.require_saved_workspace_captures()?;
        if !self.workspace_allowed(grant) {
            return Err(denied("This key no longer has access to the workspace."));
        }
        // Retrying through a replacement attachment still addresses the same operation.
        let arguments = json!({"operationId":input["operationId"],"captureId":input["captureId"]});
        self.admit_capture_job(
            grant,
            "transmog_workspace_capture_open",
            &arguments,
            CaptureRequest::Saved(Box::new(source)),
        )
    }

    fn remaining_capture_budget(&self) -> u64 {
        MAX_INDEX_BYTES.saturating_sub(
            self.sessions
                .lock()
                .records
                .values()
                .map(|record| record.adapter.application.imported_index_bytes())
                .sum::<u64>(),
        )
    }
    pub(super) fn start_capture_job(
        self: &Arc<Self>,
        grant: &Grant,
        record: &Arc<Record>,
        name: &str,
        input: &Value,
    ) -> Result<Value, Error> {
        grant.require(Permission::LoadCaptures)?;
        if matches!(grant.scope, Scope::Requests { .. }) {
            return Err(denied(
                "Selected-request access cannot load new capture identities. Choose an all-traffic or host scope in the app.",
            ));
        }
        self.admit_capture_job(grant, name, input, CaptureRequest::InSession(record))
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Idempotent job admission validates and reserves one operation under one registry lock."
    )]
    fn admit_capture_job(
        self: &Arc<Self>,
        grant: &Grant,
        name: &str,
        input: &Value,
        request: CaptureRequest<'_>,
    ) -> Result<Value, Error> {
        let id = string(input, "operationId")?.to_owned();
        let fingerprint = Sha256::digest(
            serde_json::to_vec(&(name, input))
                .map_err(|_| invalid("Operation inputs could not be encoded."))?,
        )
        .to_vec();
        let mut registry = self.sessions.lock();
        registry.prune_listener_operations(&self.access);
        if registry
            .listener_operations
            .contains_key(&(grant.id.clone(), id.clone()))
        {
            return Err(Error::new(
                "conflict",
                "That operationId already names a listener operation.",
            ));
        }
        if let Some(job) = registry.jobs.get(&(grant.id.clone(), id.clone())) {
            if job.revision != grant.revision || job.fingerprint != fingerprint {
                return Err(Error::new(
                    "conflict",
                    "Use a new operationId after changing the grant or capture arguments.",
                ));
            }
            return Ok(job.summary());
        }
        if registry.jobs.len() >= 128 {
            return Err(Error::new(
                "limit",
                "The capture operation ledger is full for this app run.",
            ));
        }
        if registry
            .jobs
            .values()
            .filter(|job| matches!(job.lock().status, "pending" | "waiting-password"))
            .count()
            >= 4
        {
            return Err(Error::new(
                "limit",
                "Finish or cancel a pending capture operation before starting another (maximum 4).",
            ));
        }
        if registry.jobs.values().any(|job| job.lock().running) {
            return Err(Error::new(
                "busy",
                "Another capture operation is running. Wait for it to finish before starting this operation.",
            ));
        }
        if let CaptureRequest::InSession(record) = &request
            && name == "transmog_capture_unload"
            && (record.lock().dirty || record.adapter.application.has_unsaved_session_changes())
        {
            return Err(Error::new(
                "needs_human_action",
                "Resolve unsaved edits in the review window before changing its captures.",
            ));
        }
        let native_id = format!("mcp-{}", random(18)?);
        if name != "transmog_capture_unload"
            && (matches!(&request, CaptureRequest::InSession(record) if record.adapter.application.loaded_capture_ids().len() >= 16)
                || registry
                    .records
                    .values()
                    .map(|record| record.adapter.application.loaded_capture_ids().len())
                    .sum::<usize>()
                    >= 64)
        {
            return Err(Error::new(
                "limit",
                "Unload a capture before loading another (16 per session, 64 total).",
            ));
        }
        let (record, path, capture_id, saved) = match request {
            CaptureRequest::Saved(source) => {
                let record = self.create_session_locked(
                    &mut registry,
                    grant,
                    "Saved workspace capture",
                    None,
                    true,
                )?;
                // Publish the session only after its capture opens successfully.
                record.ready.store(false, Ordering::Release);
                (record, None, None, Some(source))
            }
            CaptureRequest::InSession(record) if name == "transmog_capture_load" => (
                record.clone(),
                Some(PathBuf::from(string(input, "path")?)),
                None,
                None,
            ),
            CaptureRequest::InSession(record) => {
                let capture_id = string(input, "captureId")?.to_owned();
                if !record
                    .adapter
                    .application
                    .loaded_capture_ids()
                    .contains(&capture_id)
                {
                    return Err(Error::new(
                        "not_found",
                        "This capture is not loaded in this session.",
                    ));
                }
                (record.clone(), None, Some(capture_id), None)
            }
        };
        let opens_session = saved.is_some();
        let (cancel, _) = tokio::sync::watch::channel(false);
        let job = Arc::new(Job {
            name: format!(
                "{} · {}",
                grant.name,
                input["path"]
                    .as_str()
                    .and_then(|path| std::path::Path::new(path).file_name())
                    .map_or_else(
                        || if opens_session {
                            "Saved workspace capture".into()
                        } else {
                            "Capture unload".into()
                        },
                        |name| name.to_string_lossy().into_owned()
                    )
            ),
            owner: grant.id.clone(),
            revision: grant.revision,
            id: id.clone(),
            fingerprint,
            record: Arc::downgrade(&record),
            session_id: record.adapter.session_id.clone(),
            native_id,
            path,
            archive_member: input
                .get("archiveMember")
                .and_then(Value::as_str)
                .map(str::to_owned),
            opens_session,
            cancel,
            state: Mutex::new(JobState {
                status: "pending",
                running: true,
                source: None,
                capture_id,
                result: None,
                error: None,
                completed: 0,
                total: 0,
            }),
        });
        registry.jobs.insert((grant.id.clone(), id), job.clone());
        drop(registry);
        self.spawn_capture_job(job.clone(), None, saved);
        Ok(job.summary())
    }
    fn spawn_capture_job(
        self: &Arc<Self>,
        job: Arc<Job>,
        password: Option<String>,
        saved: Option<SavedSource>,
    ) {
        let root = Arc::downgrade(self);
        tokio::spawn(async move {
            let Some(root) = root.upgrade() else {
                return;
            };
            let Some(record) = job.record.upgrade() else {
                let mut state = job.lock();
                state.running = false;
                state.status = "cancelled";
                return;
            };
            let source = if *job.cancel.borrow() || record.closed.load(Ordering::Acquire) {
                Err(Error::new("cancelled", "Capture operation cancelled."))
            } else {
                job.prepare_source(&record.adapter.application, saved).await
            };
            let result = match source {
                Err(error) => Err(error),
                Ok(Some(source)) => {
                    root.import_capture_job(&job, &record, source, password)
                        .await
                }
                Ok(None) => {
                    let capture_id = job.lock().capture_id.clone().unwrap_or_default();
                    if *job.cancel.borrow() {
                        Err(Error::new("cancelled", "Capture operation cancelled."))
                    } else {
                        record
                            .adapter
                            .application
                            .unload_capture(&capture_id)
                            .map_err(app_error)
                            .map(|()| {
                                record.lock().captures.remove(&capture_id);
                                root.invalidate_session_evidence(&job.session_id);
                                json!({"captureId":capture_id,"unloaded":true})
                            })
                    }
                }
            };
            let mut state = job.lock();
            state.running = false;
            match result {
                Ok(result) => {
                    if job.opens_session {
                        record.ready.store(true, Ordering::Release);
                    }
                    state.status = "completed";
                    state.result = Some(result);
                    state.source = None;
                }
                Err(error)
                    if matches!(error.code, "password_required" | "invalid_password")
                        && !record.closed.load(Ordering::Acquire)
                        && !*job.cancel.borrow() =>
                {
                    state.status = "waiting-password";
                    state.error = Some(Error::new(
                        error.code,
                        "Enter the capture password in Transmog.",
                    ));
                }
                Err(error) => {
                    state.status = if *job.cancel.borrow() {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    state.error = Some(error);
                    state.source = None;
                }
            }
            drop(state);
            root.discard_failed_capture_session(&job);
            root.changes
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        });
    }

    async fn import_capture_job(
        &self,
        job: &Arc<Job>,
        record: &Record,
        source: PreparedTraceImport,
        password: Option<String>,
    ) -> Result<Value, Error> {
        let source = source.with_index_limit(self.remaining_capture_budget());
        let source = match &job.archive_member {
            Some(member) => source.with_archive_member(member.clone()),
            None => source,
        };
        job.lock().source = Some(source.clone());
        let password = password
            .map(|password| parse(json!(password)))
            .transpose()?;
        let mut cancellation = job.cancel.subscribe();
        if *cancellation.borrow() {
            return Err(Error::new("cancelled", "Capture operation cancelled."));
        }
        let progress_job = job.clone();
        let progress = Arc::new(move |progress: transmog_app::TraceImportProgress| {
            let mut state = progress_job.lock();
            state.completed = progress.completed;
            state.total = progress.total;
        });
        let application = &record.adapter.application;
        let import = application.import_prepared_trace(source, password, progress);
        tokio::pin!(import);
        let imported = tokio::select! {
            result = &mut import => result,
            _ = cancellation.changed() => {
                application.cancel_trace_import(&job.native_id);
                import.await
            }
        }
        .map_err(|error| {
            if job.lock().source.as_ref().is_some_and(PreparedTraceImport::archive_member_required) {
                Error::new("archive_member_required", "Choose a browser log by passing its full path inside the ZIP as archiveMember with a new operationId.")
            } else {
                app_error(error)
            }
        })?;
        self.finish_import(job, record, &imported)
    }

    fn discard_failed_capture_session(&self, job: &Job) {
        if job.opens_session && matches!(job.lock().status, "failed" | "cancelled") {
            self.sessions.lock().records.remove(&job.session_id);
        }
    }

    /// Identifies a saved-capture operation for routing even before its private session
    /// is ready or after a failed import has released that session.
    pub fn has_workspace_capture_operation(
        &self,
        grant: &Grant,
        session_id: &str,
        operation_id: &str,
    ) -> bool {
        self.workspace_allowed(grant)
            && self
                .sessions
                .lock()
                .jobs
                .get(&(grant.id.clone(), operation_id.into()))
                .is_some_and(|job| {
                    job.opens_session
                        && job.revision == grant.revision
                        && job.session_id == session_id
                })
    }
    fn finish_import(
        &self,
        job: &Job,
        record: &Record,
        result: &transmog_app::TraceImportResult,
    ) -> Result<Value, Error> {
        let authority = self.access.session_authority(&job.owner);
        let index_bytes = self
            .sessions
            .lock()
            .records
            .values()
            .map(|record| record.adapter.application.imported_index_bytes())
            .sum::<u64>();
        if record.closed.load(Ordering::Acquire)
            || authority.as_ref().is_none_or(|grant| {
                grant.revision != job.revision
                    || grant.require(Permission::LoadCaptures).is_err()
                    || !record.workspace_allowed(grant)
            })
            || index_bytes > MAX_INDEX_BYTES
        {
            let _ = record.adapter.application.unload_capture(&result.trace.id);
            return Err(Error::new(
                "cancelled",
                "Capture load ended because access changed, the session ended, or the shared import budget was reached.",
            ));
        }
        let capture = json!({"captureId":result.trace.id,"name":result.trace.name,"format":result.trace.format,"hasWarnings":!result.issues.is_empty()||!result.trace.notes.is_empty()});
        record
            .lock()
            .captures
            .insert(result.trace.id.clone(), capture.clone());
        // Source contexts remain in the session backend and obey current disclosure rules on read.
        Ok(capture)
    }
    fn invalidate_session_evidence(&self, id: &str) {
        self.context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|context| context.realm != id);
        self.snapshot_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|snapshot| snapshot.realm != id);
    }
    pub(super) fn job_operation(
        &self,
        grant: &Grant,
        name: &str,
        input: &Value,
    ) -> Result<Value, Error> {
        let job = self
            .sessions
            .lock()
            .jobs
            .get(&(grant.id.clone(), string(input, "operationId")?.into()))
            .filter(|job| {
                job.revision == grant.revision
                    && input["sessionId"]
                        .as_str()
                        .is_none_or(|id| id == job.session_id)
            })
            .cloned()
            .ok_or_else(|| Error::new("not_found", "This key has no operation with that ID."))?;
        if name == "transmog_operation_cancel" {
            job.cancel();
            self.discard_failed_capture_session(&job);
        }
        Ok(job.summary())
    }
    pub(super) fn cancel_session_jobs(&self, id: &str) {
        for job in self
            .sessions
            .lock()
            .jobs
            .values()
            .filter(|job| job.session_id == id)
        {
            job.cancel();
        }
    }
    pub(super) fn maintain_jobs(&self) {
        let invalid: Vec<_> = self
            .sessions
            .lock()
            .jobs
            .values()
            .filter(|job| {
                self.access
                    .session_authority(&job.owner)
                    .is_none_or(|grant| {
                        grant.revision != job.revision
                            || grant.require(Permission::LoadCaptures).is_err()
                    })
            })
            .cloned()
            .collect();
        for job in invalid {
            job.cancel();
            self.discard_failed_capture_session(&job);
        }
    }
    /// Pending encrypted imports for the trusted desktop; contains no secrets or file contents.
    pub fn pending_capture_passwords(&self) -> Vec<Value> {
        self.sessions
            .lock()
            .jobs
            .values()
            .filter(|job| job.lock().status == "waiting-password")
            .map(|job| job.summary())
            .collect()
    }
    /// Checks whether this backend owns a pending password prompt, including an
    /// open whose private session has yet to be published.
    #[must_use]
    pub fn has_capture_password_prompt(&self, session_id: &str, operation_id: &str) -> bool {
        self.sessions.lock().jobs.values().any(|job| {
            job.session_id == session_id
                && job.id == operation_id
                && job.lock().status == "waiting-password"
        })
    }
    /// Resumes a pinned import after a password was entered in the app.
    /// # Errors
    /// Rejects changed permissions, concurrent operations and stale prompts.
    pub fn supply_capture_password(
        self: &Arc<Self>,
        session_id: &str,
        operation_id: &str,
        password: String,
    ) -> Result<Value, Error> {
        let registry = self.sessions.lock();
        let job = registry
            .jobs
            .values()
            .find(|job| job.session_id == session_id && job.id == operation_id)
            .cloned()
            .ok_or_else(|| invalid("This password request ended."))?;
        if registry.jobs.values().any(|job| job.lock().running) {
            return Err(Error::new(
                "busy",
                "Wait for the current capture operation to finish.",
            ));
        }
        if self
            .access
            .session_authority(&job.owner)
            .is_none_or(|grant| {
                grant.revision != job.revision || grant.require(Permission::LoadCaptures).is_err()
            })
            || job
                .record
                .upgrade()
                .is_none_or(|record| record.closed.load(Ordering::Acquire))
        {
            return Err(denied("This capture load no longer has access."));
        }
        let mut state = job.lock();
        if state.status != "waiting-password" || *job.cancel.borrow() {
            return Err(invalid("This password request ended."));
        }
        state.running = true;
        state.status = "pending";
        state.error = None;
        drop(state);
        drop(registry);
        self.spawn_capture_job(job.clone(), Some(password), None);
        Ok(job.summary())
    }
}
