use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{Read as _, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use transmog_core::intercept::{
    ExchangeMetadata, HookInitError, InterceptorRegistration, InterceptorRegistrationProvider,
};
use transmog_script::{
    BoxScriptFuture, CompiledScript, ScriptCapabilities, ScriptFailure, ScriptHandler,
    ScriptInvocation, ScriptLimits, ScriptManifest, ScriptPrefilter, ScriptResponseAssetResolver,
    ScriptRunner, compile_typescript, registration_with_assets, source_hash, validate_javascript,
};
use transmog_script_supervisor::{
    IsolationPolicy, MAX_ACTIVE_SCRIPT_HOSTS, ScriptHostConfig, SupervisedScriptRunner,
};

use crate::{AppError, ErrorCategory};

const SCRIPT_WORKSPACE_SCHEMA_VERSION: u32 = 2;
const MAX_SCRIPT_WORKSPACE_BYTES: u64 = 40 * 1024 * 1024;
const MAX_CANDIDATES: usize = 16;
const MAX_HISTORY: usize = 32;
const MAX_SAVED_DRAFTS: usize = 64;

/// Preferred authoring language; execution always uses saved JavaScript.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptLanguage {
    /// Default typed authoring experience.
    #[default]
    TypeScript,
    /// Direct JavaScript authoring.
    JavaScript,
}

/// Editable source and explicit authority for one script revision.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScriptDraft {
    /// Declared parameters and saved overrides.
    #[serde(default)]
    pub parameters: std::collections::BTreeMap<String, transmog_script::ScriptParameter>,
    /// Request body admission before buffering.
    #[serde(default)]
    pub request_body_filter: transmog_script::ScriptBodyFilter,
    /// Response body admission before buffering.
    #[serde(default)]
    pub response_body_filter: transmog_script::ScriptBodyFilter,
    /// Stable script identity.
    pub id: String,
    /// Monotonic caller-owned revision.
    pub revision: u64,
    /// Editable ES module source.
    pub source: String,
    /// Whether the source was authored. Unedited drafts use the current starter view.
    #[serde(default)]
    pub source_edited: bool,
    /// Current authoring language.
    #[serde(default)]
    pub language: ScriptLanguage,
    /// Preserved source from the other authoring language.
    #[serde(default)]
    pub retained_source: Option<String>,
    /// Explicitly recoverable earlier JavaScript drafts, newest first.
    #[serde(default)]
    pub javascript_history: Vec<String>,
    /// Named synchronous handlers.
    pub handlers: std::collections::BTreeSet<ScriptHandler>,
    /// Native prefilter.
    pub prefilter: ScriptPrefilter,
    /// Explicit read/write authority.
    pub capabilities: ScriptCapabilities,
    /// Finite runtime limits.
    pub limits: ScriptLimits,
    /// Hook ordering priority.
    pub priority: i32,
}

/// Durable immutable script source and generated manifest.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScriptRevision {
    /// Validated manifest including exact source hash.
    pub manifest: ScriptManifest,
    /// Exact source used for this build.
    pub source: String,
    /// Source provenance retained with the immutable build.
    #[serde(default)]
    pub source_edited: bool,
    /// Source authoring language.
    pub language: ScriptLanguage,
    /// Other-language draft retained through activation.
    pub retained_source: Option<String>,
    /// Explicitly recoverable earlier JavaScript drafts, newest first.
    #[serde(default)]
    pub javascript_history: Vec<String>,
    /// Executable bytes, never regenerated during loading or activation.
    pub javascript: String,
    /// Map belonging to these exact executable bytes and source.
    pub source_map: Vec<u8>,
    /// SHA-256 of executable bytes.
    pub javascript_hash: String,
    /// SHA-256 of the separate map.
    pub source_map_hash: String,
    /// Versioned emission recipe for provenance, not a load requirement.
    pub compiler: String,
    /// API declaration identity at build time.
    pub declarations_hash: String,
}

/// Non-active validated candidate token.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptCandidate {
    /// Content-addressed activation token.
    pub candidate_id: String,
    /// Stable script ID.
    pub script_id: String,
    /// Immutable revision.
    pub revision: u64,
    /// Exact source hash.
    pub source_hash: String,
}

/// Availability of one exact applied JavaScript build.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptRuntimeStatus {
    /// An explicit local controller owns this worker; commands remain window scoped.
    pub debugging: bool,
    /// Older operation streams evicted from the finite worker history.
    pub log_runs_omitted: u64,
    /// Bounded initializer/recent operation output, local authoring only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<transmog_script::LogRun>,
    /// Stable script identity.
    pub script_id: String,
    /// Applied revision, independently of newer drafts or builds.
    pub revision: u64,
    /// Whether the initialized sandbox is available for invocations.
    pub available: bool,
    /// Bounded failure and recovery detail when unavailable.
    pub error: Option<String>,
    /// Ephemeral startup details for local script authoring, never persisted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exception: Option<Box<transmog_script::ExceptionDiagnostic>>,
}

/// Source-free registry snapshot for authorized diagnostic inspection.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptInspectionStatus {
    /// Registry generation at this snapshot.
    pub generation: u64,
    /// Saved and applied scripts without source or unrelated callback output.
    pub scripts: Vec<ScriptInspectionItem>,
}

/// Source-free script configuration and initialized worker health.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptInspectionItem {
    /// Stable script identity.
    pub script_id: String,
    /// Applied, paused, or draft revision described by these settings.
    pub revision: u64,
    /// Latest saved draft, which may differ from the applied revision.
    pub saved_revision: Option<u64>,
    /// Active, paused, or draft; availability is independent of activation.
    pub state: &'static str,
    /// Whether this active worker can execute; absent for paused scripts and drafts.
    pub available: Option<bool>,
    /// Declared callbacks in this revision.
    pub handlers: std::collections::BTreeSet<ScriptHandler>,
    /// Native request admission settings.
    pub prefilter: ScriptPrefilter,
    /// Native request body admission settings.
    pub request_body_filter: transmog_script::ScriptBodyFilter,
    /// Native response body admission settings.
    pub response_body_filter: transmog_script::ScriptBodyFilter,
    /// Initializer output only; live callback output belongs to its exchange.
    pub logs: Vec<transmog_script::LogRun>,
    /// Startup or worker availability explanation, subject to diagnostic disclosure.
    pub error: Option<String>,
    /// Startup exception, subject to diagnostic disclosure.
    pub exception: Option<Box<transmog_script::ExceptionDiagnostic>>,
}

/// Current atomic script registry status.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptStatus {
    /// Monotonic activation generation.
    pub generation: u64,
    /// Exact active revisions.
    pub active: Vec<ScriptRevision>,
    /// Saved drafts, including drafts that have not validated yet.
    pub saved: Vec<ScriptDraft>,
    /// Last successful authoring build per script, independently of activation.
    pub built: Vec<ScriptRevision>,
    /// Last applied versions retained while paused.
    pub paused: Vec<ScriptRevision>,
    /// Actual sandbox availability, separate from configured activation.
    pub runtimes: Vec<ScriptRuntimeStatus>,
    /// Validated candidates awaiting activation.
    pub candidate_count: usize,
    /// Retained prior active snapshots.
    pub history_count: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScriptWorkspace {
    schema_version: u32,
    generation: u64,
    active: Vec<ScriptRevision>,
    #[serde(default)]
    saved: Vec<ScriptDraft>,
    #[serde(default)]
    built: Vec<ScriptRevision>,
    #[serde(default)]
    paused: Vec<ScriptRevision>,
}

impl ScriptWorkspace {
    fn advance_generation(&mut self) -> Result<(), AppError> {
        self.generation = self.generation.checked_add(1).ok_or_else(|| {
            AppError::new(
                ErrorCategory::Limit,
                "script generation is exhausted",
                false,
            )
        })?;
        Ok(())
    }

    fn add_active(&mut self, revision: ScriptRevision) -> Result<(), AppError> {
        if self.active.len() >= MAX_ACTIVE_SCRIPT_HOSTS {
            return Err(AppError::new(
                ErrorCategory::Limit,
                "active script process limit exceeded",
                false,
            ));
        }
        self.active.push(revision);
        self.active.sort_by(|left, right| {
            left.manifest
                .priority
                .cmp(&right.manifest.priority)
                .then_with(|| left.manifest.id.cmp(&right.manifest.id))
        });
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum ScriptTransition {
    Activate,
    Disable,
    Resume,
}

#[derive(Clone)]
struct ActiveScript {
    startup_logs: Vec<transmog_script::LogRun>,
    registration: InterceptorRegistration,
    runner: Option<Arc<SupervisedScriptRunner>>,
    startup_error: Option<String>,
    startup_exception: Option<Box<transmog_script::ExceptionDiagnostic>>,
}

#[derive(Clone)]
struct ActiveSnapshot {
    workspace: ScriptWorkspace,
    scripts: Vec<ActiveScript>,
}

#[derive(Clone)]
struct CandidateEntry {
    id: String,
    revision: ScriptRevision,
    generation: u64,
}

/// Crash-safe validate/start/activate registry and registration provider.
#[derive(Clone)]
pub struct ScriptRegistry {
    debug_factory: Arc<Mutex<Option<DebugFactory>>>,
    mutation: Arc<Mutex<()>>,
    active: Arc<RwLock<Arc<ActiveSnapshot>>>,
    candidates: Arc<Mutex<VecDeque<CandidateEntry>>>,
    history: Arc<Mutex<VecDeque<Arc<ActiveSnapshot>>>>,
    path: Option<Arc<PathBuf>>,
    host: Option<Arc<PathBuf>>,
    assets: Arc<dyn ScriptResponseAssetResolver>,
}
pub(crate) type DebugFactory = Arc<
    dyn Fn(
            &CompiledScript,
        )
            -> Result<Option<Arc<transmog_script_diagnostics::supervision::Session>>, AppError>
        + Send
        + Sync,
>;

impl ScriptRegistry {
    pub(crate) fn host_config(&self) -> Result<ScriptHostConfig, AppError> {
        Ok(ScriptHostConfig {
            executable: self
                .host
                .as_deref()
                .ok_or_else(|| {
                    AppError::new(
                        ErrorCategory::Unavailable,
                        "Packaged script host is unavailable",
                        true,
                    )
                })?
                .clone(),
            isolation: IsolationPolicy::RequireSandbox,
        })
    }
    pub(crate) fn debug_generation(&self) -> u64 {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace
            .generation
    }
    pub(crate) fn debug_sources(&self) -> (Vec<ScriptRevision>, Vec<ScriptDraft>) {
        let active = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            active
                .workspace
                .built
                .iter()
                .chain(&active.workspace.active)
                .chain(&active.workspace.paused)
                .cloned()
                .collect(),
            active.workspace.saved.clone(),
        )
    }
    pub(crate) fn debug_factory(&self, factory: Option<DebugFactory>) {
        *self
            .debug_factory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = factory;
    }
    pub(crate) fn debug_runners(&self) -> Vec<(ScriptRevision, Arc<SupervisedScriptRunner>)> {
        let active = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active
            .workspace
            .active
            .iter()
            .zip(&active.scripts)
            .filter_map(|(revision, script)| {
                script
                    .runner
                    .clone()
                    .map(|runner| (revision.clone(), runner))
            })
            .collect()
    }
    pub(crate) fn with_debug_revision<T>(
        &self,
        request: &crate::debugging::DebugLiveRequest,
        attach: impl FnOnce(&ScriptRevision, Arc<SupervisedScriptRunner>) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = self.snapshot();
        check_generation(&current.workspace, Some(request.expected_generation))?;
        let index = current
            .workspace
            .active
            .iter()
            .position(|revision| {
                revision.manifest.id == request.script_id
                    && revision.manifest.revision == request.revision
                    && revision.javascript_hash == request.javascript_hash
            })
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Conflict,
                    "Applied script changed or is paused. Refresh before arming its debugger.",
                    false,
                )
            })?;
        let runner = current.scripts[index]
            .runner
            .clone()
            .filter(|runner| !runner.has_failed())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "The applied script is unavailable. Retry it before arming.",
                    true,
                )
            })?;
        attach(&current.workspace.active[index], runner)
    }
    pub(crate) fn debug_candidate(
        &self,
        candidate_id: &str,
    ) -> Result<(ScriptRevision, ScriptHostConfig), AppError> {
        let revision = self
            .candidates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|candidate| candidate.id == candidate_id)
            .map(|candidate| candidate.revision.clone())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Conflict,
                    "Script candidate is unknown or expired",
                    false,
                )
            })?;
        let executable = self
            .host
            .as_deref()
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "Packaged script host is unavailable",
                    true,
                )
            })?
            .clone();
        Ok((
            revision,
            ScriptHostConfig {
                executable,
                isolation: IsolationPolicy::RequireSandbox,
            },
        ))
    }
    pub(crate) fn load(
        path: Option<PathBuf>,
        host: Option<PathBuf>,
        assets: Arc<dyn ScriptResponseAssetResolver>,
    ) -> Result<Self, AppError> {
        let loaded = path.as_deref().map(load_latest).transpose()?.flatten();
        if loaded.is_none()
            && path
                .as_deref()
                .is_some_and(|path| (0..=1).any(|slot| slot_path(path, slot).exists()))
        {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "saved script workspace is unsupported or damaged; original files have been preserved",
                false,
            ));
        }
        let workspace = loaded.unwrap_or(ScriptWorkspace {
            schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
            ..ScriptWorkspace::default()
        });
        validate_workspace(&workspace)?;
        let registry = Self {
            debug_factory: Arc::default(),
            mutation: Arc::new(Mutex::new(())),
            active: Arc::new(RwLock::new(Arc::new(ActiveSnapshot {
                workspace: ScriptWorkspace {
                    schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
                    ..ScriptWorkspace::default()
                },
                scripts: Vec::new(),
            }))),
            candidates: Arc::new(Mutex::new(VecDeque::new())),
            history: Arc::new(Mutex::new(VecDeque::new())),
            path: path.map(Arc::new),
            host: host.map(Arc::new),
            assets,
        };
        let snapshot = registry.build_snapshot(workspace, false)?;
        *registry
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(snapshot);
        Ok(registry)
    }

    pub(crate) fn validate(&self, draft: ScriptDraft) -> Result<ScriptCandidate, AppError> {
        self.validate_checked(draft, None)
    }

    pub(crate) fn validate_checked(
        &self,
        draft: ScriptDraft,
        expected_generation: Option<u64>,
    ) -> Result<ScriptCandidate, AppError> {
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut snapshot = self.snapshot();
        check_generation(&snapshot.workspace, expected_generation)?;
        validate_draft_shape(&draft)?;
        let revision = build_revision(draft)?;
        // Authoring builds are durable, but never alter live registrations or drafts.
        let workspace = &mut Arc::make_mut(&mut snapshot).workspace;
        workspace
            .built
            .retain(|item| item.manifest.id != revision.manifest.id);
        workspace.built.push(revision.clone());
        if workspace.built.len() > MAX_SAVED_DRAFTS {
            return Err(AppError::new(
                ErrorCategory::Limit,
                "script build limit exceeded",
                false,
            ));
        }
        workspace.advance_generation()?;
        let generation = workspace.generation;
        self.commit_snapshot(snapshot)?;
        let encoded = serde_json::to_vec(&revision).map_err(|_| {
            AppError::new(
                ErrorCategory::Internal,
                "script candidate serialization failed",
                false,
            )
        })?;
        // A token belongs to the exact workspace against which it was checked.
        let id = format!("{generation}-{}", hex_sha256(&encoded));
        let result = ScriptCandidate {
            candidate_id: id.clone(),
            script_id: revision.manifest.id.clone(),
            revision: revision.manifest.revision,
            source_hash: revision.manifest.source_hash.clone(),
        };
        let mut candidates = self
            .candidates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        candidates.retain(|candidate| candidate.id != id);
        candidates.push_back(CandidateEntry {
            id,
            revision,
            generation,
        });
        while candidates.len() > MAX_CANDIDATES {
            candidates.pop_front();
        }
        Ok(result)
    }

    pub(crate) fn save(&self, draft: ScriptDraft) -> Result<ScriptStatus, AppError> {
        self.save_checked(draft, None)
    }

    pub(crate) fn save_checked(
        &self,
        draft: ScriptDraft,
        expected_generation: Option<u64>,
    ) -> Result<ScriptStatus, AppError> {
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        validate_draft_shape(&draft)?;
        let mut snapshot = self.snapshot();
        check_generation(&snapshot.workspace, expected_generation)?;
        let workspace = &mut Arc::make_mut(&mut snapshot).workspace;
        if workspace
            .active
            .iter()
            .chain(&workspace.paused)
            .any(|active| {
                active.manifest.id == draft.id && active.manifest.revision >= draft.revision
            })
        {
            return Err(AppError::new(
                ErrorCategory::Conflict,
                "script draft revision must increase after activation",
                false,
            ));
        }
        workspace.saved.retain(|saved| saved.id != draft.id);
        workspace.saved.push(draft);
        workspace.saved.sort_by(|left, right| {
            left.id
                .cmp(&right.id)
                .then_with(|| left.revision.cmp(&right.revision))
        });
        if workspace.saved.len() > MAX_SAVED_DRAFTS {
            return Err(AppError::new(
                ErrorCategory::Limit,
                "saved script draft limit exceeded",
                false,
            ));
        }
        workspace.advance_generation()?;
        self.commit_snapshot(snapshot)?;
        Ok(self.status())
    }

    pub(crate) async fn test(
        &self,
        candidate_id: &str,
        mut invocation: ScriptInvocation,
    ) -> Result<transmog_script::ScriptResult, AppError> {
        let revision = self
            .candidates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|candidate| candidate.id == candidate_id)
            .map(|candidate| candidate.revision.clone())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Conflict,
                    "script candidate is unknown or expired",
                    false,
                )
            })?;
        invocation.context.source = transmog_script::ScriptSource::Sandbox;
        let compiled = executable(&revision)?;
        let runner = self.start_runner(compiled)?;
        runner.invoke(invocation).await.map_err(|failure| {
            let location = failure
                .line
                .map_or_default(|line| format!(":{line}:{}", failure.column.unwrap_or(1)));
            AppError::new(
                match failure.category {
                    transmog_script::ScriptFailureCategory::InvalidAction
                    | transmog_script::ScriptFailureCategory::Exception
                    | transmog_script::ScriptFailureCategory::Protocol => {
                        ErrorCategory::InvalidInput
                    }
                    _ => ErrorCategory::Unavailable,
                },
                format!("script test failed{location}: {}", failure.message),
                matches!(
                    failure.category,
                    transmog_script::ScriptFailureCategory::Crash
                        | transmog_script::ScriptFailureCategory::Unavailable
                ),
            )
            .with_exception(failure.exception)
            .with_logs(failure.logs)
        })
    }

    pub(crate) async fn test_scenario(
        &self,
        candidate_id: &str,
        scenario: transmog_script::ScriptScenario,
    ) -> Result<transmog_script::ScriptScenarioResult, AppError> {
        let revision = self
            .candidates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|entry| entry.id == candidate_id)
            .map(|entry| entry.revision.clone())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Conflict,
                    "script candidate is unknown or expired",
                    false,
                )
            })?;
        let compiled = executable(&revision)?;
        let manifest = compiled.manifest.clone();
        let runner = self.start_runner(compiled)?;
        transmog_script::test_scenario(manifest, runner, scenario)
            .await
            .map_err(|e| AppError::new(ErrorCategory::InvalidInput, e.to_string(), false))
    }

    pub(crate) fn activate(&self, candidate_id: &str) -> Result<ScriptStatus, AppError> {
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let candidate = {
            let candidates = self
                .candidates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            candidates
                .iter()
                .find(|candidate| candidate.id == candidate_id)
                .cloned()
                .ok_or_else(|| {
                    AppError::new(
                        ErrorCategory::Conflict,
                        "script candidate is unknown or expired",
                        false,
                    )
                })?
        };
        let current = self.snapshot();
        if current
            .workspace
            .active
            .iter()
            .chain(&current.workspace.paused)
            .any(|revision| {
                revision.manifest.id == candidate.revision.manifest.id
                    && revision.manifest.revision >= candidate.revision.manifest.revision
            })
        {
            return Err(AppError::new(
                ErrorCategory::Conflict,
                "script revision must increase before activation",
                false,
            ));
        }
        check_generation(&current.workspace, Some(candidate.generation))?;
        let mut workspace = current.workspace.clone();
        workspace.advance_generation()?;
        workspace
            .active
            .retain(|revision| revision.manifest.id != candidate.revision.manifest.id);
        save_activated_draft(&mut workspace, &candidate.revision)?;
        workspace
            .paused
            .retain(|item| item.manifest.id != candidate.revision.manifest.id);
        workspace.add_active(candidate.revision)?;
        self.commit_transition(workspace, ScriptTransition::Activate)
    }

    pub(crate) fn disable(&self, id: &str) -> Result<ScriptStatus, AppError> {
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut workspace = self.snapshot().workspace.clone();
        let revision = workspace
            .active
            .iter()
            .find(|item| item.manifest.id == id)
            .cloned()
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::InvalidInput,
                    "active script was not found",
                    false,
                )
            })?;
        // Older workspaces could contain an active revision without a saved
        // editing baseline. Pausing must not make that source disappear.
        if !workspace
            .saved
            .iter()
            .any(|draft| draft.id == id && draft.revision > revision.manifest.revision)
        {
            save_activated_draft(&mut workspace, &revision)?;
        }
        workspace.paused.retain(|item| item.manifest.id != id);
        workspace.paused.push(revision);
        workspace
            .active
            .retain(|revision| revision.manifest.id != id);
        workspace.advance_generation()?;
        self.commit_transition(workspace, ScriptTransition::Disable)
    }

    pub(crate) fn resume(
        &self,
        id: &str,
        expected_generation: u64,
    ) -> Result<ScriptStatus, AppError> {
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut workspace = self.snapshot().workspace.clone();
        check_generation(&workspace, Some(expected_generation))?;
        let index = workspace
            .paused
            .iter()
            .position(|item| item.manifest.id == id)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Conflict,
                    "paused script is unavailable",
                    false,
                )
            })?;
        let revision = workspace.paused.remove(index);
        workspace.add_active(revision)?;
        workspace.advance_generation()?;
        self.commit_transition(workspace, ScriptTransition::Resume)
    }

    fn snapshot(&self) -> Arc<ActiveSnapshot> {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    // Writers hold the mutation lock from reading the workspace through publication.
    // Keep the active write lock out of disk I/O and debugger shutdown.
    fn commit_snapshot(
        &self,
        snapshot: Arc<ActiveSnapshot>,
    ) -> Result<Arc<ActiveSnapshot>, AppError> {
        if let Some(path) = self.path.as_deref() {
            persist(path, &snapshot.workspace)?;
        }
        let mut active = self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(std::mem::replace(&mut *active, snapshot))
    }

    fn commit_transition(
        &self,
        workspace: ScriptWorkspace,
        transition: ScriptTransition,
    ) -> Result<ScriptStatus, AppError> {
        // Start every requested host before persisting or retiring the old snapshot.
        let snapshot = self.build_snapshot(workspace, true)?;
        let previous = self.commit_snapshot(Arc::new(snapshot))?;
        retire_debuggers(&previous);
        if matches!(
            transition,
            ScriptTransition::Activate | ScriptTransition::Disable
        ) {
            let mut history = self
                .history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            history.push_back(previous);
            while history.len() > MAX_HISTORY {
                history.pop_front();
            }
        }
        if matches!(
            transition,
            ScriptTransition::Activate | ScriptTransition::Resume
        ) {
            self.candidates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
        Ok(self.status())
    }

    pub(crate) fn status(&self) -> ScriptStatus {
        let active = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ScriptStatus {
            generation: active.workspace.generation,
            active: active.workspace.active.clone(),
            saved: active.workspace.saved.clone(),
            built: active.workspace.built.clone(),
            paused: active.workspace.paused.clone(),
            runtimes: snapshot_runtimes(&active),
            candidate_count: self
                .candidates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            history_count: self
                .history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
        }
    }

    pub(crate) fn activity_hint(&self) -> (u64, usize) {
        let active = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (active.workspace.generation, active.workspace.active.len())
    }

    pub(crate) fn inspection_status(&self) -> ScriptInspectionStatus {
        let active = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut scripts = Vec::new();
        for (revision, script) in active.workspace.active.iter().zip(&active.scripts) {
            let available = script
                .runner
                .as_ref()
                .is_some_and(|runner| !runner.has_failed());
            scripts.push(ScriptInspectionItem {
                script_id: revision.manifest.id.clone(), revision: revision.manifest.revision,
                saved_revision: active.workspace.saved.iter().find(|draft| draft.id == revision.manifest.id).map(|draft| draft.revision),
                state: "active", available: Some(available), handlers: revision.manifest.handlers.clone(),
                prefilter: revision.manifest.prefilter.clone(),
                request_body_filter: revision.manifest.request_body_filter.clone(), response_body_filter: revision.manifest.response_body_filter.clone(),
                logs: script.runner.as_ref().map_or_else(|| script.startup_logs.clone(), |runner| runner.startup_logs()),
                error: (!available).then(|| script.startup_error.clone().unwrap_or_else(|| "The script host stopped after a runtime failure. Retry the applied build or pause this script.".into())),
                exception: script.startup_exception.clone(),
            });
        }
        for revision in &active.workspace.paused {
            scripts.push(ScriptInspectionItem {
                script_id: revision.manifest.id.clone(),
                revision: revision.manifest.revision,
                saved_revision: active
                    .workspace
                    .saved
                    .iter()
                    .find(|draft| draft.id == revision.manifest.id)
                    .map(|draft| draft.revision),
                state: "paused",
                available: None,
                handlers: revision.manifest.handlers.clone(),
                prefilter: revision.manifest.prefilter.clone(),
                request_body_filter: revision.manifest.request_body_filter.clone(),
                response_body_filter: revision.manifest.response_body_filter.clone(),
                logs: Vec::new(),
                error: None,
                exception: None,
            });
        }
        for draft in &active.workspace.saved {
            if !scripts.iter().any(|script| script.script_id == draft.id) {
                scripts.push(ScriptInspectionItem {
                    script_id: draft.id.clone(),
                    revision: draft.revision,
                    saved_revision: Some(draft.revision),
                    state: "draft",
                    available: None,
                    handlers: draft.handlers.clone(),
                    prefilter: draft.prefilter.clone(),
                    request_body_filter: draft.request_body_filter.clone(),
                    response_body_filter: draft.response_body_filter.clone(),
                    logs: Vec::new(),
                    error: None,
                    exception: None,
                });
            }
        }
        scripts.sort_by(|left, right| left.script_id.cmp(&right.script_id));
        ScriptInspectionStatus {
            generation: active.workspace.generation,
            scripts,
        }
    }

    fn build_snapshot(
        &self,
        workspace: ScriptWorkspace,
        strict: bool,
    ) -> Result<ActiveSnapshot, AppError> {
        let scripts = workspace
            .active
            .iter()
            .map(|revision| self.build_active(revision, strict))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ActiveSnapshot { workspace, scripts })
    }

    fn build_active(
        &self,
        revision: &ScriptRevision,
        strict: bool,
    ) -> Result<ActiveScript, AppError> {
        let (runner, startup_error, startup_exception, startup_logs) =
            match executable(revision).and_then(|compiled| self.start_runner(compiled)) {
                Ok(runner) => (Some(runner), None, None, Vec::new()),
                Err(error) if !strict => (None, Some(error.message), error.exception, error.logs),
                Err(error) => return Err(error),
            };
        let invocation_runner: Arc<dyn ScriptRunner> = match &runner {
            Some(runner) => runner.clone(),
            // Startup evidence is global, so keep it in registry diagnostics.
            // An exchange may be inspected with a narrower traffic scope.
            None => Arc::new(UnavailableRunner),
        };
        let registration = registration_with_assets(
            revision.manifest.clone(),
            invocation_runner,
            Some(self.assets.clone()),
        )
        .map_err(script_compile_error)?;
        Ok(ActiveScript {
            startup_logs,
            registration,
            runner,
            startup_error,
            startup_exception,
        })
    }

    pub(crate) fn runtime_status(&self) -> Vec<ScriptRuntimeStatus> {
        snapshot_runtimes(
            &self
                .active
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub(crate) fn retry(
        &self,
        id: &str,
        expected_generation: u64,
    ) -> Result<ScriptStatus, AppError> {
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = self.snapshot();
        check_generation(&current.workspace, Some(expected_generation))?;
        let index = current
            .workspace
            .active
            .iter()
            .position(|item| item.manifest.id == id)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Conflict,
                    "applied script changed; refresh before retrying",
                    false,
                )
            })?;
        let replacement = self.build_active(&current.workspace.active[index], true)?;
        let mut scripts = current.scripts.clone();
        scripts[index] = replacement;
        *self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(ActiveSnapshot {
            workspace: current.workspace.clone(),
            scripts,
        });
        if let Some(runner) = &current.scripts[index].runner {
            runner.end_debugger();
        }
        Ok(self.status())
    }

    fn start_runner(
        &self,
        compiled: CompiledScript,
    ) -> Result<Arc<SupervisedScriptRunner>, AppError> {
        let executable = self.host.as_deref().ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "packaged script host is unavailable",
                true,
            )
        })?;
        let debug = self
            .debug_factory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .map(|factory| factory(&compiled))
            .transpose()?
            .flatten();
        SupervisedScriptRunner::start_debug(
            &ScriptHostConfig {
                executable: executable.clone(),
                isolation: IsolationPolicy::RequireSandbox,
            },
            compiled,
            debug,
        )
        .map_err(|error| {
            AppError::new(ErrorCategory::Unavailable, error.message, true)
                .with_exception(error.exception)
                .with_logs(error.logs)
        })
    }
}

impl InterceptorRegistrationProvider for ScriptRegistry {
    fn registrations(
        &self,
        _metadata: &ExchangeMetadata,
    ) -> Result<Vec<InterceptorRegistration>, HookInitError> {
        Ok(self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scripts
            .iter()
            .map(|script| script.registration.clone())
            .collect())
    }
}

fn snapshot_runtimes(snapshot: &ActiveSnapshot) -> Vec<ScriptRuntimeStatus> {
    snapshot.workspace.active.iter().zip(&snapshot.scripts).map(|(revision, script)| {
        let available = script.runner.as_ref().is_some_and(|runner| !runner.has_failed());
        ScriptRuntimeStatus { debugging:script.runner.as_ref().is_some_and(|runner|runner.debugger_attached()), log_runs_omitted:script.runner.as_ref().map_or(0,|runner|runner.log_runs_omitted()), logs:script.runner.as_ref().map_or_else(||script.startup_logs.clone(),|runner|runner.logs()), exception: script.startup_exception.clone(), script_id: revision.manifest.id.clone(), revision: revision.manifest.revision,
            available, error: if available { None } else { Some(script.startup_error.clone().unwrap_or_else(|| "The script host stopped after a runtime failure. Retry the applied build or pause this script.".to_owned())) } }
    }).collect()
}

fn retire_debuggers(snapshot: &ActiveSnapshot) {
    for script in &snapshot.scripts {
        if let Some(runner) = &script.runner {
            runner.end_debugger();
        }
    }
}

struct UnavailableRunner;

impl ScriptRunner for UnavailableRunner {
    fn invoke(&self, _invocation: ScriptInvocation) -> BoxScriptFuture<'_> {
        Box::pin(async {
            Err(ScriptFailure {
                logs: Vec::new(),
                category: transmog_script::ScriptFailureCategory::Unavailable,
                message: "The applied script host is unavailable. Inspect startup diagnostics in Automation > Scripts, then retry or pause the script.".into(),
                line: None,
                column: None,
                exception: None,
            })
        })
    }
}

fn build_revision(draft: ScriptDraft) -> Result<ScriptRevision, AppError> {
    let manifest = ScriptManifest {
        parameters: draft.parameters.clone(),
        request_body_filter: draft.request_body_filter.clone(),
        response_body_filter: draft.response_body_filter.clone(),
        id: draft.id,
        revision: draft.revision,
        api_revision: transmog_script::SCRIPT_API_REVISION,
        source_hash: source_hash(draft.source.as_bytes()),
        handlers: draft.handlers,
        prefilter: draft.prefilter,
        capabilities: draft.capabilities,
        limits: draft.limits,
        priority: draft.priority,
    };
    let compiled = match draft.language {
        ScriptLanguage::TypeScript => compile_typescript(manifest.clone(), &draft.source),
        ScriptLanguage::JavaScript => validate_javascript(manifest.clone(), &draft.source),
    }
    .map_err(script_compile_error)?;
    let mut javascript_manifest = manifest.clone();
    javascript_manifest.source_hash = source_hash(compiled.javascript.as_bytes());
    validate_javascript(javascript_manifest, &compiled.javascript).map_err(script_compile_error)?;
    let revision = ScriptRevision {
        manifest,
        source: draft.source,
        language: draft.language,
        retained_source: draft.retained_source,
        source_edited: draft.source_edited,
        javascript_history: draft.javascript_history,
        javascript_hash: source_hash(compiled.javascript.as_bytes()),
        source_map_hash: source_hash(&compiled.source_map),
        javascript: compiled.javascript,
        source_map: compiled.source_map,
        compiler: format!(
            "swc;recipe=1;lock={}",
            source_hash(include_bytes!("../../../Cargo.lock"))
        ),
        declarations_hash: source_hash(transmog_script::typescript_declarations().as_bytes()),
    };
    Ok(revision)
}

// This path validates stored JavaScript only; TypeScript is inert provenance.
fn executable(revision: &ScriptRevision) -> Result<CompiledScript, AppError> {
    if source_hash(revision.source.as_bytes()) != revision.manifest.source_hash
        || source_hash(revision.javascript.as_bytes()) != revision.javascript_hash
        || source_hash(&revision.source_map) != revision.source_map_hash
    {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "saved script build integrity check failed",
            false,
        ));
    }
    let mut manifest = revision.manifest.clone();
    manifest.source_hash.clone_from(&revision.javascript_hash);
    let mut compiled =
        validate_javascript(manifest, &revision.javascript).map_err(script_compile_error)?;
    compiled.manifest = revision.manifest.clone();
    compiled.source_map.clone_from(&revision.source_map);
    Ok(compiled)
}

fn validate_workspace(workspace: &ScriptWorkspace) -> Result<(), AppError> {
    if workspace.schema_version != SCRIPT_WORKSPACE_SCHEMA_VERSION
        || workspace.active.len() > MAX_ACTIVE_SCRIPT_HOSTS
        || workspace.saved.len() > MAX_SAVED_DRAFTS
        || workspace.built.len() > MAX_SAVED_DRAFTS
        || workspace.paused.len() > MAX_SAVED_DRAFTS
    {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "script workspace is unsupported",
            false,
        ));
    }
    for draft in &workspace.saved {
        validate_draft_shape(draft)?;
    }
    for revision in workspace
        .active
        .iter()
        .chain(&workspace.paused)
        .chain(&workspace.built)
    {
        validate_javascript_history(&revision.javascript_history)?;
        if revision.source.len() > transmog_script::MAX_SCRIPT_SOURCE_BYTES
            || revision.javascript.len() > transmog_script::MAX_SCRIPT_SOURCE_BYTES
            || revision.source_map.len() > 8 * transmog_script::MAX_SCRIPT_SOURCE_BYTES
            || revision
                .retained_source
                .as_ref()
                .is_some_and(|source| source.len() > transmog_script::MAX_SCRIPT_SOURCE_BYTES)
        {
            return Err(AppError::new(
                ErrorCategory::Limit,
                "saved script build exceeds limits",
                false,
            ));
        }
    }
    Ok(())
}

fn check_generation(workspace: &ScriptWorkspace, expected: Option<u64>) -> Result<(), AppError> {
    if expected.is_some_and(|expected| expected != workspace.generation) {
        return Err(AppError::new(
            ErrorCategory::Conflict,
            "script workspace changed; retry with the current draft",
            false,
        ));
    }
    Ok(())
}

fn save_activated_draft(
    workspace: &mut ScriptWorkspace,
    revision: &ScriptRevision,
) -> Result<(), AppError> {
    let manifest = &revision.manifest;
    if workspace
        .saved
        .iter()
        .any(|draft| draft.id == manifest.id && draft.revision > manifest.revision)
    {
        return Err(AppError::new(
            ErrorCategory::Conflict,
            "a newer script draft is saved; activate the current draft",
            false,
        ));
    }
    workspace.saved.retain(|draft| draft.id != manifest.id);
    workspace.saved.push(ScriptDraft {
        parameters: revision.manifest.parameters.clone(),
        request_body_filter: revision.manifest.request_body_filter.clone(),
        response_body_filter: revision.manifest.response_body_filter.clone(),
        id: manifest.id.clone(),
        revision: manifest.revision,
        source: revision.source.clone(),
        language: revision.language,
        retained_source: revision.retained_source.clone(),
        source_edited: revision.source_edited,
        javascript_history: revision.javascript_history.clone(),
        handlers: manifest.handlers.clone(),
        prefilter: manifest.prefilter.clone(),
        capabilities: manifest.capabilities.clone(),
        limits: manifest.limits,
        priority: manifest.priority,
    });
    if workspace.saved.len() > MAX_SAVED_DRAFTS {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "saved script draft limit exceeded",
            false,
        ));
    }
    Ok(())
}

fn validate_javascript_history(history: &[String]) -> Result<(), AppError> {
    if history.len() > 8
        || history
            .iter()
            .any(|source| source.len() > transmog_script::MAX_SCRIPT_SOURCE_BYTES)
    {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "previous JavaScript drafts exceed limits; remove a draft before retaining another",
            false,
        ));
    }
    Ok(())
}

fn validate_draft_shape(draft: &ScriptDraft) -> Result<(), AppError> {
    if draft.id.is_empty()
        || draft.id.len() > 128
        || !draft
            .id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        || draft.revision == 0
    {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "script draft identity or revision is invalid",
            false,
        ));
    }
    validate_javascript_history(&draft.javascript_history)?;
    if draft.source.len() > transmog_script::MAX_SCRIPT_SOURCE_BYTES
        || draft
            .retained_source
            .as_ref()
            .is_some_and(|source| source.len() > transmog_script::MAX_SCRIPT_SOURCE_BYTES)
    {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "script source exceeds one MiB",
            false,
        ));
    }
    Ok(())
}

fn slot_path(path: &Path, slot: u64) -> PathBuf {
    let mut value = path.as_os_str().to_owned();
    value.push(format!(".{slot}.json"));
    PathBuf::from(value)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceSchema {
    schema_version: u32,
}

fn load_latest(path: &Path) -> Result<Option<ScriptWorkspace>, AppError> {
    let observed = scan_workspace_slots(path, false);
    if !observed.obsolete {
        return Ok(observed.latest);
    }
    cleanup_and_load(path, observed.latest)
}

fn cleanup_and_load(
    path: &Path,
    fallback: Option<ScriptWorkspace>,
) -> Result<Option<ScriptWorkspace>, AppError> {
    let _lease = match workspace_lease(path) {
        Ok(lease) => lease,
        Err(error) => return fallback.map(Some).ok_or(error),
    };
    // A save may have completed since the first scan. Decide what to remove
    // from fresh bytes while holding the same lease used by persistence.
    let scanned = scan_workspace_slots(path, true);
    if scanned.latest.is_none()
        && let Some(error) = scanned.cleanup_error
    {
        return Err(error);
    }
    Ok(scanned.latest)
}

#[derive(Default)]
struct WorkspaceScan {
    latest: Option<ScriptWorkspace>,
    obsolete: bool,
    cleanup_error: Option<AppError>,
}

fn scan_workspace_slots(path: &Path, discard_obsolete: bool) -> WorkspaceScan {
    let mut scanned = WorkspaceScan::default();
    let mut workspaces = Vec::new();
    for slot in 0..=1 {
        let candidate = slot_path(path, slot);
        let Ok(metadata) = std::fs::metadata(&candidate) else {
            continue;
        };
        if metadata.len() > MAX_SCRIPT_WORKSPACE_BYTES {
            continue;
        }
        let Ok(file) = File::open(&candidate) else {
            continue;
        };
        let mut bytes = Vec::new();
        if file
            .take(MAX_SCRIPT_WORKSPACE_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_SCRIPT_WORKSPACE_BYTES
        {
            continue;
        }
        // Only discard a complete JSON document declaring an older schema.
        // Current, future and unrecognizable files retain the existing recovery
        // behavior rather than being mistaken for disposable legacy state.
        if serde_json::from_slice::<WorkspaceSchema>(&bytes)
            .is_ok_and(|schema| schema.schema_version < SCRIPT_WORKSPACE_SCHEMA_VERSION)
        {
            scanned.obsolete = true;
            if discard_obsolete
                && let Err(error) = std::fs::remove_file(&candidate)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                scanned.cleanup_error = Some(AppError::new(
                    ErrorCategory::Unavailable,
                    "An older script workspace could not be removed. Close other Transmog instances and check access to the application state directory.",
                    true,
                ));
            }
            continue;
        }
        if let Ok(workspace) = serde_json::from_slice::<ScriptWorkspace>(&bytes)
            && validate_workspace(&workspace).is_ok()
        {
            workspaces.push(workspace);
        }
    }
    workspaces.sort_by_key(|workspace| workspace.generation);
    scanned.latest = workspaces.pop();
    scanned
}

fn workspace_lease(path: &Path) -> Result<File, AppError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "script workspace directory is unavailable",
                true,
            )
        })?;
    }
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    // Keep the lock file in place: removing it could give another process a
    // different lock inode while the original lease is still held.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(lock_path))
        .map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "script workspace lock is unavailable",
                true,
            )
        })?;
    file.try_lock().map_err(|_| {
        AppError::new(ErrorCategory::Conflict, "Script workspace is busy in another process. Retry after its save or startup finishes.", true)
    })?;
    Ok(file)
}

fn persist(path: &Path, workspace: &ScriptWorkspace) -> Result<(), AppError> {
    validate_workspace(workspace)?;
    let bytes = serde_json::to_vec_pretty(workspace).map_err(|_| {
        AppError::new(
            ErrorCategory::Internal,
            "script workspace serialization failed",
            false,
        )
    })?;
    if bytes.len() as u64 > MAX_SCRIPT_WORKSPACE_BYTES {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "script workspace exceeds forty MiB",
            false,
        ));
    }
    let _lease = workspace_lease(path)?;
    let destination = slot_path(path, workspace.generation % 2);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(destination)
        .map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "script workspace cannot be opened",
                true,
            )
        })?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "script workspace could not be persisted",
                true,
            )
        })
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            let _ = std::fmt::Write::write_fmt(&mut output, format_args!("{byte:02x}"));
            output
        })
}

#[allow(clippy::needless_pass_by_value)]
fn script_compile_error(error: transmog_script::ScriptCompileError) -> AppError {
    AppError::new(ErrorCategory::InvalidInput, error.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response_assets::ResponseAssetStore;

    fn draft(revision: u64) -> ScriptDraft {
        ScriptDraft {
            parameters: std::collections::BTreeMap::new(),
            request_body_filter: transmog_script::ScriptBodyFilter::default(),
            response_body_filter: transmog_script::ScriptBodyFilter::default(),
            id: "user-script".to_owned(),
            revision,
            source:
                "export function onRequestHead() { return { decision: { action: 'continue' } }; }"
                    .to_owned(),
            language: ScriptLanguage::TypeScript,
            retained_source: None,
            source_edited: true,
            javascript_history: Vec::new(),
            handlers: [ScriptHandler::RequestHead].into_iter().collect(),
            prefilter: ScriptPrefilter::default(),
            capabilities: ScriptCapabilities::default(),
            limits: ScriptLimits::default(),
            priority: 0,
        }
    }

    fn registry(path: Option<PathBuf>) -> ScriptRegistry {
        ScriptRegistry::load(
            path,
            None,
            Arc::new(ResponseAssetStore::load(None).unwrap()),
        )
        .unwrap()
    }

    fn revision(registry: &ScriptRegistry, draft: ScriptDraft) -> ScriptRevision {
        let candidate = registry.validate(draft).unwrap();
        registry
            .candidates
            .lock()
            .unwrap()
            .iter()
            .find(|item| item.id == candidate.candidate_id)
            .unwrap()
            .revision
            .clone()
    }

    #[tokio::test]
    async fn unavailable_exchange_reports_do_not_copy_global_startup_evidence() {
        use transmog_core::{
            ConnectionId, HeaderBlock, HttpLegVersion, RequestHead, SessionId, SessionMetadata,
            StreamId, Target,
            intercept::{
                HookEffectAction, HookLimits, InterceptorChainFactory, RequestHeadOutcome,
            },
        };
        let mut registry = registry(None);
        registry.host = Some(Arc::new(PathBuf::from("unused-script-host")));
        registry.debug_factory(Some(Arc::new(|_| {
            Err(AppError::new(ErrorCategory::Unavailable, "global-startup-secret", true)
                .with_logs(serde_json::from_value(serde_json::json!([{
                    "context":{"revision":"user-script@1","callback":"initialize","invocation":0,"exchangeId":null},
                    "records":[{"sequence":1,"timeUnixMs":1,"level":"error","text":"global-startup-log","frames":[],"truncated":false}],
                    "dropped":0,"incomplete":true
                }])).unwrap())
                .with_exception(Some(serde_json::from_value(serde_json::json!({
                    "exception":{"name":"Error","message":"global-startup-exception","frames":[],"unavailable":false},
                    "causes":[],"truncated":false
                })).unwrap())))
        })));
        let applied = revision(&registry, draft(1));
        let snapshot = registry
            .build_snapshot(
                ScriptWorkspace {
                    schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
                    active: vec![applied],
                    ..ScriptWorkspace::default()
                },
                false,
            )
            .unwrap();
        let registration = snapshot.scripts[0].registration.clone();
        *registry.active.write().unwrap() = Arc::new(snapshot);
        let global = serde_json::to_string(&registry.inspection_status()).unwrap();
        for needle in [
            "global-startup-secret",
            "global-startup-log",
            "global-startup-exception",
        ] {
            assert!(global.contains(needle));
        }
        let request = RequestHead {
            method: "GET".into(),
            target: Target {
                scheme: "https".into(),
                authority: "example.test".into(),
                host: "example.test".into(),
                port: 443,
                path: "/".into(),
                query: None,
            },
            headers: HeaderBlock::new(),
            source_version: HttpLegVersion::Http2,
        };
        let metadata = ExchangeMetadata::from_session(
            &SessionMetadata {
                session_id: SessionId(1),
                downstream_connection_id: ConnectionId(2),
                stream_id: StreamId(3),
                client_addr: "127.0.0.1:1".parse().unwrap(),
                client_identity: transmog_core::ClientIdentity::default(),
                proxy_addr: "127.0.0.1:2".parse().unwrap(),
                ingress_version: HttpLegVersion::Http2,
                egress_version: None,
            },
            request.target.clone(),
        );
        let mut chain = InterceptorChainFactory::new(vec![registration], HookLimits::default())
            .create_exchange(metadata)
            .unwrap();
        assert!(matches!(
            chain.request_head(request).await.unwrap(),
            RequestHeadOutcome::Abort(_)
        ));
        let reports = chain
            .hook_effects()
            .into_iter()
            .filter_map(|effect| match effect.action {
                HookEffectAction::ScriptReport(report) => Some(report),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reports.len(), 1);
        let exchange = serde_json::to_string(&reports).unwrap();
        assert!(!exchange.contains("global-startup"));
        assert!(exchange.contains("unavailable"));
    }

    #[test]
    fn startup_discards_older_schema_slots_without_compiling_or_restoring_scripts() {
        for version in 0..SCRIPT_WORKSPACE_SCHEMA_VERSION {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("scripts");
            for slot in 0..=1 {
                std::fs::write(
                    slot_path(&path, slot),
                    serde_json::to_vec(&serde_json::json!({
                        "schemaVersion":version, "generation":slot + 10,
                        "active":[{"source":"old executable source must not be evaluated"}],
                        "saved":[{"source":"obsolete draft"}]
                    }))
                    .unwrap(),
                )
                .unwrap();
            }
            let status = registry_with_path(path.clone()).status();
            assert_eq!(status.generation, 0);
            assert_eq!(status.saved.len(), 0);
            assert_eq!(status.active.len(), 0);
            assert_eq!(status.built.len(), 0);
            assert_eq!(status.paused.len(), 0);
            assert_eq!(status.runtimes.len(), 0);
            assert!(!slot_path(&path, 0).exists());
            assert!(!slot_path(&path, 1).exists());
        }
    }

    #[test]
    fn startup_preserves_current_workspace_when_other_slot_is_obsolete() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let workspace = ScriptWorkspace {
            schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
            generation: 4,
            saved: vec![draft(1)],
            ..ScriptWorkspace::default()
        };
        persist(&path, &workspace).unwrap();
        let current = std::fs::read(slot_path(&path, 0)).unwrap();
        std::fs::write(
            slot_path(&path, 1),
            br#"{"schemaVersion":1,"generation":999,"active":[]}"#,
        )
        .unwrap();
        let loaded = registry_with_path(path.clone()).status();
        assert_eq!(loaded.generation, 4);
        assert_eq!(loaded.saved[0].source, workspace.saved[0].source);
        assert_eq!(std::fs::read(slot_path(&path, 0)).unwrap(), current);
        assert!(!slot_path(&path, 1).exists());
    }

    #[test]
    fn cleanup_reloads_slots_after_an_intervening_save() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        std::fs::write(
            slot_path(&path, 0),
            br#"{"schemaVersion":1,"generation":2,"active":[]}"#,
        )
        .unwrap();
        let observed = scan_workspace_slots(&path, false);
        assert!(observed.obsolete);
        let current = ScriptWorkspace {
            schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
            generation: 4,
            saved: vec![draft(1)],
            ..ScriptWorkspace::default()
        };
        persist(&path, &current).unwrap();
        let bytes = std::fs::read(slot_path(&path, 0)).unwrap();
        let loaded = cleanup_and_load(&path, observed.latest).unwrap().unwrap();
        assert_eq!(loaded.generation, current.generation);
        assert_eq!(std::fs::read(slot_path(&path, 0)).unwrap(), bytes);
    }

    #[test]
    fn cleanup_and_saves_respect_another_workspace_lease() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let slot = slot_path(&path, 0);
        let old = br#"{"schemaVersion":1,"generation":2,"active":[]}"#;
        std::fs::write(&slot, old).unwrap();
        let held = workspace_lease(&path).unwrap();
        assert_eq!(
            load_latest(&path).unwrap_err().category,
            ErrorCategory::Conflict
        );
        let current = ScriptWorkspace {
            schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
            generation: 4,
            saved: vec![draft(1)],
            ..ScriptWorkspace::default()
        };
        assert_eq!(
            persist(&path, &current).unwrap_err().category,
            ErrorCategory::Conflict
        );
        assert_eq!(std::fs::read(&slot).unwrap(), old);
        drop(held);
        persist(&path, &current).unwrap();
        assert_eq!(
            load_latest(&path).unwrap().unwrap().generation,
            current.generation
        );
    }

    #[test]
    fn current_workspace_loads_when_the_cleanup_lease_is_unavailable() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let current = ScriptWorkspace {
            schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
            generation: 4,
            saved: vec![draft(1)],
            ..ScriptWorkspace::default()
        };
        persist(&path, &current).unwrap();
        let lock = root.path().join("scripts.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        assert_eq!(registry_with_path(path.clone()).status().generation, 4);
        let old = slot_path(&path, 1);
        std::fs::write(&old, br#"{"schemaVersion":1,"generation":3,"active":[]}"#).unwrap();
        assert_eq!(registry_with_path(path).status().generation, 4);
        assert!(old.exists());
    }

    #[test]
    fn startup_preserves_unusable_current_future_and_unrecognizable_files() {
        let current = serde_json::to_vec(&serde_json::json!({
            "schemaVersion":SCRIPT_WORKSPACE_SCHEMA_VERSION, "active":[]
        }))
        .unwrap();
        let future = serde_json::to_vec(&serde_json::json!({
            "schemaVersion":SCRIPT_WORKSPACE_SCHEMA_VERSION + 1, "generation":1, "active":[]
        }))
        .unwrap();
        for bytes in [
            current.as_slice(),
            future.as_slice(),
            br#"{"schemaVersion":1,"#.as_slice(),
            br#"{"generation":1,"active":[]}"#.as_slice(),
        ] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("scripts");
            std::fs::write(slot_path(&path, 0), bytes).unwrap();
            let error = ScriptRegistry::load(
                Some(path.clone()),
                None,
                Arc::new(ResponseAssetStore::load(None).unwrap()),
            )
            .err()
            .unwrap();
            assert_eq!(error.category, ErrorCategory::InvalidInput);
            assert_eq!(std::fs::read(slot_path(&path, 0)).unwrap(), bytes);
        }
    }

    #[cfg(windows)]
    #[test]
    fn locked_obsolete_slot_does_not_hide_a_valid_current_workspace() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let current = ScriptWorkspace {
            schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
            generation: 3,
            saved: vec![draft(1)],
            ..ScriptWorkspace::default()
        };
        persist(&path, &current).unwrap();
        let old = slot_path(&path, 0);
        std::fs::write(&old, br#"{"schemaVersion":1,"generation":2,"active":[]}"#).unwrap();
        let _held = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&old)
            .unwrap();
        let loaded = registry_with_path(path).status();
        assert_eq!(loaded.generation, current.generation);
        assert_eq!(loaded.saved[0].source, current.saved[0].source);
        assert!(old.exists());
    }

    #[cfg(windows)]
    #[test]
    fn obsolete_workspace_delete_failure_preserves_bytes_and_can_be_retried() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let slot = slot_path(&path, 0);
        let bytes = br#"{"schemaVersion":1,"generation":1,"active":[]}"#;
        std::fs::write(&slot, bytes).unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&slot)
            .unwrap();
        let error = load_latest(&path).unwrap_err();
        assert_eq!(error.category, ErrorCategory::Unavailable);
        assert!(error.retryable);
        assert_eq!(std::fs::read(&slot).unwrap(), bytes);
        drop(held);
        assert_eq!(registry_with_path(path).status().generation, 0);
        assert!(!slot.exists());
    }

    #[test]
    fn stored_execution_never_recompiles_typescript_and_detects_modified_artifacts() {
        let registry = registry(None);
        let mut built = revision(&registry, draft(1));
        // Simulate a future compiler that cannot parse the retained authored source.
        built.source = "future TypeScript syntax not understood by this version".to_owned();
        built.manifest.source_hash = source_hash(built.source.as_bytes());
        assert!(executable(&built).is_ok());
        built.javascript.push_str("// changed outside authoring");
        assert!(
            executable(&built)
                .unwrap_err()
                .message
                .contains("integrity")
        );
    }

    #[test]
    fn successful_build_survives_restart_and_failed_authoring_with_retained_source() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let registry = registry(Some(path.clone()));
        let mut javascript = draft(1);
        javascript.language = ScriptLanguage::JavaScript;
        javascript.retained_source = Some("const bad: number = 'draft';".to_owned());
        let built = revision(&registry, javascript.clone());
        assert_eq!(built.javascript, javascript.source);
        assert_eq!(built.source_map, [] as [u8; 0]);
        let mut broken = javascript;
        broken.source = "export function {".to_owned();
        assert!(registry.validate(broken).is_err());
        let reopened = registry_with_path(path);
        assert_eq!(reopened.status().built[0].javascript, built.javascript);
        assert_eq!(
            reopened.status().built[0].retained_source,
            built.retained_source
        );
        assert!(reopened.status().active.is_empty());
    }

    #[test]
    fn paused_applied_revision_cannot_be_reused_for_new_edits() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let registry = registry(None);
        let applied = revision(&registry, draft(4));
        persist(
            &path,
            &ScriptWorkspace {
                schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
                generation: 1,
                paused: vec![applied],
                saved: vec![draft(4)],
                ..ScriptWorkspace::default()
            },
        )
        .unwrap();
        let reopened = registry_with_path(path);
        assert!(
            reopened
                .save(draft(4))
                .unwrap_err()
                .message
                .contains("revision must increase")
        );
        let candidate = reopened.validate(draft(4)).unwrap();
        assert!(
            reopened
                .activate(&candidate.candidate_id)
                .unwrap_err()
                .message
                .contains("revision must increase")
        );
        reopened.save(draft(5)).unwrap();
        assert_eq!(reopened.status().saved[0].revision, 5);
        assert_eq!(reopened.status().paused[0].manifest.revision, 4);
    }

    #[test]
    fn source_provenance_survives_save_and_restart_without_a_source_heuristic() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let registry = registry(Some(path.clone()));
        let mut input = draft(1);
        input.source_edited = false;
        input.source.clear();
        input.handlers.clear();
        registry.save(input.clone()).unwrap();
        let reopened = registry_with_path(path.clone());
        assert!(!reopened.status().saved[0].source_edited);
        input.source_edited = true;
        reopened.save(input.clone()).unwrap();
        let reopened = registry_with_path(path);
        assert!(reopened.status().saved[0].source_edited);
        assert_eq!(reopened.status().saved[0].source, "");
        let mut legacy = serde_json::to_value(input).unwrap();
        legacy.as_object_mut().unwrap().remove("sourceEdited");
        assert!(
            !serde_json::from_value::<ScriptDraft>(legacy)
                .unwrap()
                .source_edited
        );
    }

    #[test]
    fn javascript_recovery_history_survives_build_save_and_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let registry = registry(Some(path.clone()));
        let mut input = draft(1);
        input.javascript_history = vec!["// earlier authored JavaScript".to_owned()];
        registry.validate(input.clone()).unwrap();
        registry.save(input.clone()).unwrap();
        let reopened = registry_with_path(path);
        assert_eq!(
            reopened.status().saved[0].javascript_history,
            input.javascript_history
        );
        assert_eq!(
            reopened.status().built[0].javascript_history,
            input.javascript_history
        );
        let mut over_limit = draft(2);
        over_limit.javascript_history = vec![String::new(); 9];
        assert!(reopened.save(over_limit).is_err());
        assert_eq!(
            reopened.status().saved[0].javascript_history,
            input.javascript_history
        );
    }

    #[test]
    fn unavailable_applied_build_exposes_health_and_failed_retry_preserves_drafts() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let registry = registry(None);
        let active = revision(&registry, draft(1));
        persist(
            &path,
            &ScriptWorkspace {
                schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
                generation: 1,
                active: vec![active],
                saved: vec![draft(2)],
                ..ScriptWorkspace::default()
            },
        )
        .unwrap();
        let reopened = registry_with_path(path);
        let before = reopened.status();
        let inspected = reopened.inspection_status();
        assert_eq!(inspected.generation, before.generation);
        assert_eq!(inspected.scripts.len(), 1);
        assert_eq!(inspected.scripts[0].state, "active");
        assert_eq!(inspected.scripts[0].available, Some(false));
        assert_eq!(inspected.scripts[0].revision, 1);
        assert_eq!(inspected.scripts[0].saved_revision, Some(2));
        assert!(
            inspected.scripts[0]
                .error
                .as_ref()
                .unwrap()
                .contains("unavailable")
        );
        assert!(
            !serde_json::to_string(&inspected)
                .unwrap()
                .contains("export function")
        );
        assert!(!before.runtimes[0].available);
        assert_eq!(before.runtimes[0].revision, 1);
        assert!(
            before.runtimes[0]
                .error
                .as_ref()
                .unwrap()
                .contains("unavailable")
        );
        assert!(reopened.retry("user-script", before.generation).is_err());
        assert_eq!(reopened.status().generation, before.generation);
        assert_eq!(reopened.status().saved[0].revision, 2);
        assert_eq!(reopened.status().active[0].manifest.revision, 1);
    }

    #[test]
    fn activation_baseline_round_trips_exact_source_and_authority() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let registry = registry(None);
        let mut input = draft(7);
        input.prefilter.host = Some("example.test".to_owned());
        input
            .capabilities
            .write_headers
            .insert("user-agent".to_owned());
        let active = revision(&registry, input.clone());
        let mut workspace = ScriptWorkspace {
            schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
            generation: 1,
            active: vec![active.clone()],
            saved: vec![draft(6)],
            ..ScriptWorkspace::default()
        };
        save_activated_draft(&mut workspace, &active).unwrap();
        persist(&path, &workspace).unwrap();
        let reopened = registry_with_path(path);
        let status = reopened.status();
        assert_eq!(status.saved.len(), 1);
        assert_eq!(
            serde_json::to_value(&status.saved[0]).unwrap(),
            serde_json::to_value(input).unwrap()
        );
        assert_eq!(status.active[0].source, status.saved[0].source);
    }

    fn registry_with_path(path: PathBuf) -> ScriptRegistry {
        registry(Some(path))
    }

    #[test]
    fn an_intervening_save_invalidates_activation_and_old_save_requests() {
        let registry = registry(None);
        let candidate = registry.validate(draft(1)).unwrap();
        let mut newer = draft(2);
        newer.source.push_str("\n// newer saved work");
        registry
            .save_checked(newer.clone(), Some(registry.status().generation))
            .unwrap();
        let error = registry.activate(&candidate.candidate_id).unwrap_err();
        assert!(error.message.contains("workspace changed"));
        assert!(
            registry
                .save_checked(draft(3), Some(0))
                .unwrap_err()
                .message
                .contains("workspace changed")
        );
        assert_eq!(registry.status().saved[0].source, newer.source);
        assert!(registry.status().active.is_empty());
    }

    #[test]
    fn validation_rejects_a_save_since_the_editor_read_the_workspace() {
        let registry = registry(None);
        let observed_generation = registry.status().generation;
        let stale = draft(1);
        let mut replacement = stale.clone();
        replacement
            .source
            .push_str("\n// another window saved this revision");
        registry.save(replacement.clone()).unwrap();
        let error = registry
            .validate_checked(stale, Some(observed_generation))
            .unwrap_err();
        assert!(error.message.contains("workspace changed"));
        assert_eq!(registry.status().candidate_count, 0);
        assert_eq!(registry.status().saved[0].source, replacement.source);
    }

    #[test]
    fn concurrent_saves_do_not_overwrite_unrelated_drafts() {
        let registry = registry(None);
        std::thread::scope(|scope| {
            for index in 0..8 {
                let registry = registry.clone();
                scope.spawn(move || {
                    let mut input = draft(1);
                    input.id = format!("script-{index}");
                    registry.save(input).unwrap();
                });
            }
        });
        assert_eq!(registry.status().saved.len(), 8);
        assert_eq!(registry.status().generation, 8);
    }

    #[test]
    fn failed_host_start_preserves_saved_and_active_versions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let registry = registry(None);
        let active = revision(&registry, draft(1));
        let workspace = ScriptWorkspace {
            schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
            generation: 1,
            active: vec![active.clone()],
            saved: vec![draft(1)],
            ..ScriptWorkspace::default()
        };
        persist(&path, &workspace).unwrap();
        let reopened = registry_with_path(path.clone());
        let mut changed = draft(2);
        changed.source.push_str("\n// unapplied edit");
        let candidate = reopened.validate(changed).unwrap();
        assert!(
            reopened
                .activate(&candidate.candidate_id)
                .unwrap_err()
                .message
                .contains("host is unavailable")
        );
        assert_eq!(reopened.status().active[0].source, active.source);
        assert_eq!(reopened.status().saved[0].revision, 1);
        assert_eq!(
            load_latest(&path).unwrap().unwrap().generation,
            reopened.status().generation
        );
        assert_eq!(
            reopened.status().candidate_count,
            1,
            "a failed start should remain retryable"
        );
    }

    #[test]
    fn script_registry_orders_active_revisions_by_priority_then_id_and_limits_hosts() {
        let mut workspace = ScriptWorkspace::default();
        let mut revision = build_revision(draft(1)).unwrap();
        for (id, priority) in [("b", 1), ("a", 1), ("c", 0)] {
            revision.manifest.id = id.to_owned();
            revision.manifest.priority = priority;
            workspace.add_active(revision.clone()).unwrap();
        }
        let ids: Vec<_> = workspace
            .active
            .iter()
            .map(|r| r.manifest.id.as_str())
            .collect();
        assert_eq!(ids, ["c", "a", "b"]);

        workspace
            .active
            .resize(MAX_ACTIVE_SCRIPT_HOSTS, revision.clone());
        assert_eq!(
            workspace.add_active(revision).unwrap_err().category,
            ErrorCategory::Limit
        );
        assert_eq!(workspace.active.len(), MAX_ACTIVE_SCRIPT_HOSTS);
    }

    #[test]
    fn script_registry_failed_pause_and_resume_leave_the_snapshot_and_candidates_intact() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        persist(
            &path,
            &ScriptWorkspace {
                schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
                active: vec![build_revision(draft(1)).unwrap()],
                ..ScriptWorkspace::default()
            },
        )
        .unwrap();
        let registry = registry(Some(path.clone()));
        let candidate = registry.validate(draft(2)).unwrap();
        let before = registry.snapshot();
        let lease = workspace_lease(&path).unwrap();
        assert_eq!(
            registry.disable("user-script").unwrap_err().category,
            ErrorCategory::Conflict
        );
        assert!(Arc::ptr_eq(&registry.snapshot(), &before));
        let unchanged = registry.status();
        assert_eq!((unchanged.history_count, unchanged.candidate_count), (0, 1));
        drop(lease);

        let paused = registry.disable("user-script").unwrap();
        assert_eq!((paused.history_count, paused.candidate_count), (1, 1));
        assert!(Arc::ptr_eq(
            registry.history.lock().unwrap().back().unwrap(),
            &before
        ));
        let current = registry.snapshot();
        for (generation, expected) in [
            (unchanged.generation, ErrorCategory::Conflict),
            (paused.generation, ErrorCategory::Unavailable),
        ] {
            assert_eq!(
                registry
                    .resume("user-script", generation)
                    .unwrap_err()
                    .category,
                expected
            );
            assert!(Arc::ptr_eq(&registry.snapshot(), &current));
            assert_eq!(registry.status().history_count, 1);
            assert_eq!(
                registry.candidates.lock().unwrap()[0].id,
                candidate.candidate_id
            );
        }
        let stored = load_latest(&path).unwrap().unwrap();
        assert_eq!(stored.generation, paused.generation);
        assert_eq!(stored.paused[0].manifest.revision, 1);
    }

    #[test]
    fn pausing_legacy_active_source_keeps_it_for_reopening() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let registry = registry(None);
        let active = revision(&registry, draft(4));
        persist(
            &path,
            &ScriptWorkspace {
                schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
                generation: 1,
                active: vec![active],
                saved: Vec::new(),
                ..ScriptWorkspace::default()
            },
        )
        .unwrap();
        let reopened = registry_with_path(path.clone());
        reopened.disable("user-script").unwrap();
        let status = registry_with_path(path).status();
        assert!(status.active.is_empty());
        assert_eq!(status.saved[0].revision, 4);
    }

    #[test]
    fn pausing_keeps_a_newer_saved_draft_and_persistence_failure_keeps_active() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("scripts");
        let registry = registry(None);
        let active = revision(&registry, draft(1));
        persist(
            &path,
            &ScriptWorkspace {
                schema_version: SCRIPT_WORKSPACE_SCHEMA_VERSION,
                generation: 1,
                active: vec![active],
                saved: vec![draft(2)],
                ..ScriptWorkspace::default()
            },
        )
        .unwrap();
        let reopened = registry_with_path(path.clone());
        std::fs::create_dir(slot_path(&path, 0)).unwrap();
        assert!(reopened.disable("user-script").is_err());
        assert_eq!(reopened.status().active.len(), 1);
        assert_eq!(reopened.status().generation, 1);
        std::fs::remove_dir(slot_path(&path, 0)).unwrap();
        assert_eq!(
            reopened.disable("user-script").unwrap().saved[0].revision,
            2
        );
    }
}
