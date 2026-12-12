//! Retain a browser log while a ZIP member choice is pending.

use super::{
    AppError, Arc, AtomicBool, BodyStore, Duration, ErrorCategory, ImportData, ImportOperation,
    Ordering, PathBuf, PreparedTraceImport, SourceReader, TraceImportProgress, TraceImportRequest,
    TraceImportResult, TraceInspection, TraceMetadataView, TraceRegistry, invalid, json,
    unavailable,
};
use std::time::Instant;
use transmog_session::ApplicationSessionService;

const MAX_PENDING_CHOICES: usize = 4;
const CHOICE_LIFETIME: Duration = Duration::from_mins(5);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Import,
    Inspect,
}

pub(super) struct ArchiveChoice {
    source: SourceReader,
    path: PathBuf,
    members: Vec<json::ValidatedArchiveMember>,
    purpose: Purpose,
    generation: Arc<AtomicBool>,
    expires: Instant,
}

struct PickerOperation {
    operation: ImportOperation,
    canceled: Arc<AtomicBool>,
    selection: Option<(SourceReader, json::ValidatedArchiveMember)>,
    purpose: Purpose,
}

struct PickerAwait {
    registry: TraceRegistry,
    id: String,
    generation: Arc<AtomicBool>,
    finished: bool,
}

impl Drop for PickerAwait {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut state = self.registry.lock();
        self.generation.store(true, Ordering::Release);
        if state
            .archive_choices
            .get(&self.id)
            .is_some_and(|choice| Arc::ptr_eq(&choice.generation, &self.generation))
        {
            state.archive_choices.remove(&self.id);
        }
    }
}

fn choice_expired() -> AppError {
    unavailable("This browser ZIP selection has expired. Open the archive again.")
}

fn check_source(source: &SourceReader) -> Result<(), AppError> {
    source
        .check_file_unchanged()
        .map_err(|_| unavailable("The browser log changed. Open it again."))
}

impl TraceRegistry {
    pub(crate) fn archive_members(
        &self,
        operation_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<String>, bool), AppError> {
        self.lock()
            .archive_choices
            .get(operation_id)
            .filter(|choice| choice.expires > Instant::now())
            .map(|choice| {
                let remaining = choice.members.get(offset..).unwrap_or_default();
                let names = remaining
                    .iter()
                    .take(limit)
                    .map(|member| member.name.clone())
                    .collect();
                (names, remaining.len() > limit)
            })
            .ok_or_else(choice_expired)
    }

    pub(crate) fn archive_choice_pending(&self, operation_id: &str) -> bool {
        self.lock()
            .archive_choices
            .get(operation_id)
            .is_some_and(|choice| choice.expires > Instant::now())
    }

    fn begin_archive_picker(
        &self,
        request: &mut TraceImportRequest,
        purpose: Purpose,
        member: Option<&str>,
    ) -> Result<PickerOperation, AppError> {
        let path = std::path::absolute(&request.path);
        let mut state = self.lock();
        if state.viewer_closed {
            return Err(unavailable("The capture viewer is closed"));
        }
        let now = Instant::now();
        state
            .archive_choices
            .retain(|_, choice| choice.expires > now);
        if request.operation_id.is_empty()
            || request.operation_id.len() > 128
            || request.max_file_bytes == 0
        {
            return Err(invalid("Choose a bounded trace file and import operation"));
        }
        request.path = path.map_err(|_| invalid("Trace path could not be resolved"))?;
        if state.operations.len() >= 4 || state.operations.contains_key(&request.operation_id) {
            return Err(invalid(
                "Another import already uses this operation or the import limit was reached",
            ));
        }
        let selection = if let Some(member) = member {
            let choice = state
                .archive_choices
                .remove(&request.operation_id)
                .ok_or_else(choice_expired)?;
            let unavailable_member =
                || invalid("The selected browser log is unavailable for this operation");
            if choice.purpose != purpose || choice.path != request.path {
                return Err(unavailable_member());
            }
            let member = choice
                .members
                .into_iter()
                .find(|entry| entry.name == member)
                .ok_or_else(unavailable_member)?;
            Some((choice.source, member))
        } else {
            if state.archive_choices.contains_key(&request.operation_id) {
                return Err(invalid("Choose a browser log from this ZIP."));
            }
            None
        };
        let canceled = Arc::new(AtomicBool::new(false));
        state
            .operations
            .insert(request.operation_id.clone(), canceled.clone());
        drop(state);
        Ok(PickerOperation {
            operation: ImportOperation {
                registry: self.clone(),
                id: request.operation_id.clone(),
            },
            canceled,
            selection,
            purpose,
        })
    }

    pub(crate) async fn import_with_archive_picker(
        &self,
        mut request: TraceImportRequest,
        member: Option<String>,
        temporary_files: bool,
        service: ApplicationSessionService,
        store: BodyStore,
        progress: Arc<dyn Fn(TraceImportProgress) + Send + Sync>,
    ) -> Result<TraceImportResult, AppError> {
        self.begin_archive_picker(&mut request, Purpose::Import, member.as_deref())?
            .run("Trace import worker failed", move |picker| {
                let (data, trace, _) = picker.read(&request, temporary_files, progress.as_ref())?;
                picker.operation.registry.publish_import(
                    data,
                    &service,
                    &store,
                    trace,
                    &picker.canceled,
                )
            })
            .await
    }

    pub(crate) async fn inspect_with_archive_picker(
        &self,
        request: crate::ImportRequest,
        operation_id: String,
        member: Option<String>,
    ) -> Result<TraceInspection, AppError> {
        let mut request = TraceImportRequest {
            operation_id,
            path: request.path,
            password: request.password,
            max_file_bytes: request.max_file_bytes,
        };
        self.begin_archive_picker(&mut request, Purpose::Inspect, member.as_deref())?
            .run("Trace metadata inspection failed", move |picker| {
                let (data, trace, bytes) = picker.read(&request, false, &|_| {})?;
                Ok(TraceInspection::from_import(data, trace, bytes))
            })
            .await
    }
}

impl PickerOperation {
    async fn run<T: Send + 'static>(
        self,
        worker_error: &'static str,
        worker: impl FnOnce(Self) -> Result<T, AppError> + Send + 'static,
    ) -> Result<T, AppError> {
        let mut waiting = PickerAwait {
            registry: self.operation.registry.clone(),
            id: self.operation.id.clone(),
            generation: self.canceled.clone(),
            finished: false,
        };
        let result = tokio::task::spawn_blocking(move || worker(self))
            .await
            .map_err(|_| unavailable(worker_error))?;
        waiting.finished = true;
        result
    }

    fn read(
        &self,
        request: &TraceImportRequest,
        netlog_temporary_files: bool,
        progress: &(dyn Fn(TraceImportProgress) + Send + Sync),
    ) -> Result<(ImportData, TraceMetadataView, u64), AppError> {
        let source = if let Some((source, _)) = &self.selection {
            check_source(source)?;
            source.clone()
        } else {
            PreparedTraceImport::open(request.clone())?.reader
        };
        let member = self.selection.as_ref().map(|(_, member)| member);
        let mut choices = Vec::new();
        let result = TraceRegistry::read_source(
            request,
            source.clone(),
            request.path.clone(),
            json::SourceOptions {
                member: member.map(|member| member.name.as_str()),
                expected_digest: member.map(|member| &member.digest),
                choices: Some(&mut choices),
                required: None,
                netlog_disk_allowed: netlog_temporary_files,
                ..Default::default()
            },
            &self.canceled,
            progress,
        );
        if !choices.is_empty() {
            check_source(&source)?;
            self.park(source, request.path.clone(), choices)?;
        } else if self.selection.is_some() {
            check_source(&source)?;
        }
        result
    }

    fn park(
        &self,
        source: SourceReader,
        path: PathBuf,
        members: Vec<json::ValidatedArchiveMember>,
    ) -> Result<(), AppError> {
        let registry = &self.operation.registry;
        let id = &self.operation.id;
        let mut state = registry.lock();
        if self.canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        if state.archive_choices.len() >= MAX_PENDING_CHOICES {
            return Err(AppError::new(
                ErrorCategory::Limit,
                "Close an open browser log choice and retry.",
                false,
            ));
        }
        let expires = Instant::now() + CHOICE_LIFETIME;
        state.archive_choices.insert(
            id.clone(),
            ArchiveChoice {
                source,
                path,
                members,
                purpose: self.purpose,
                generation: self.canceled.clone(),
                expires,
            },
        );
        drop(state);
        // The timer must not keep a closed workspace or a cancelled source alive.
        let state = Arc::downgrade(&registry.state);
        let generation = Arc::downgrade(&self.canceled);
        let id = id.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(expires.into()).await;
            if let (Some(state), Some(generation)) = (state.upgrade(), generation.upgrade()) {
                let mut state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state
                    .archive_choices
                    .get(&id)
                    .is_some_and(|choice| Arc::ptr_eq(&choice.generation, &generation))
                {
                    state.archive_choices.remove(&id);
                }
            }
        });
        Ok(())
    }
}
