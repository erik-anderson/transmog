#![deny(missing_docs)]

//! UI-neutral product operations and bounded presentation read models.
//!
//! This crate is the application boundary shared by the desktop shell and
//! future command-line frontends. It deliberately has no Tauri, `WebUI`,
//! `WebView` dependency. Portable system information resolves memory budgets.

mod artifacts;
/// Window-scoped offline authentication evidence inspection.
pub mod auth;
mod automation;
mod autoresponse_batch;
mod body_buffer;
mod body_ranges;
mod body_store;
/// Saved interactive breakpoint rules and matching previews.
pub mod breakpoint_rules;
mod breakpoints;
mod build_info;
mod capture_text;
mod captured_page;
mod captured_page_choices;
mod captured_page_overlay;
mod captured_page_report;
mod certificates;
mod classifications;
mod client_certificates;
pub use classifications::{
    ClassificationFacetInput, ClassificationFacetPage, ClassificationFilter, TrafficClassification,
};
mod agent_replay;
pub mod comparison;
mod composer;
mod composer_response;
mod context;
mod inspection_sessions;
mod replay_context;
pub use context::{CompleteBodyContext, MAX_CONTEXT_DECODE_BYTES};
mod debugging;
mod diagnostics;
pub use debugging::{
    DebugConfiguration, DebugLiveRequest, DebugOutcome, DebugRequest, DebugSessionInfo,
    DebugSessionView, DebugTestRequest,
};
pub use transmog_script_diagnostics::SourceLocation;
pub use transmog_script_diagnostics::debugger::DebugAction;
mod debugger_workspace;
mod traffic_favorites;
pub use traffic_favorites::{
    TrafficFavorite, TrafficFavoritesChange, TrafficFavoritesPage, TrafficFavoritesResult,
};
mod experiment_pages;
mod export_privacy;
pub mod export_review;
pub mod format_converter;
pub mod incidents;
mod inspector;
mod lifecycle;
pub mod netlog_evidence;
mod network_profiles;
mod preview;
mod product_state;
mod request_actions;
mod response_assets;
mod response_file;
mod response_filename;
mod scripts;
pub use debugger_workspace::{
    DebuggerFile, DebuggerWorkspaceView, ScratchContext, WorkspaceBreakpoint,
};
mod search;
mod sessions;
mod streams;
pub use streams::save_stream_content;
pub use streams::{StreamLifetime, StreamPage, StreamQuery, StreamRow, StreamSummary};
pub use transmog_core::stream::StreamMessage;
mod tls_negotiation;
mod trace_body;
mod trace_format;
mod trace_har;
mod traffic_clear;
mod traffic_header_columns;
pub use trace_format::{TraceFormat, detect_trace_format};
pub use traffic_clear::{TrafficClearResult, TrafficRemovalResult};
mod trace_save;
mod traces;
mod version;
mod visualizers;
pub use transmog_extension_registry as extensions;
pub use transmog_extensions::ReadRequest as VisualizerReadRequest;
pub use visualizers::{
    DebugVisualizerRequest, VisualizerActivation, VisualizerChoice, VisualizerHandle,
    VisualizerLiveStatus, VisualizerLiveUpdate, VisualizerReload, VisualizerSelection,
    VisualizerSourceInfo, VisualizerSourcePage, VisualizerView,
};
mod workspace;

pub use network_profiles::{
    CHROMIUM_154, CHROMIUM_REFERENCE_VERSION, NetworkProfileSettings, NetworkProfileSnapshot,
    NetworkProfiles, RootStore, TlsGrease, TlsVersions, WEBVIEW2_154,
};
use std::{path::PathBuf, sync::Arc};

pub use artifacts::{
    CaptureReadModel, CaptureStartRequest, CaptureSummaryView, ExportFormat, ExportRequest,
    ExportResult, ImportRequest,
};
pub use rule_interchange::{
    PreparedRuleImport, RuleExportRequest, RuleImportItem, RuleImportReview,
};
pub use transmog_automation::{HeaderRuleTest, TextTransformTest};
pub use transmog_portable as portable;
mod investigations;
mod rule_interchange;
mod saved_demo_application;
mod saved_demos;
pub use investigations::{
    CaseEvidenceLink, CaseExportChoice, CaseExportChoices, CaseExportRequest, CaseNoteInput,
    CasePreviewOptions, OpenedCaseEvidence,
};
pub use saved_demos::{
    SaveDemoInput, SavedDemo, SavedDemoPreparation, SavedDemoRevision, SavedDemoSource,
};

pub use automation::{
    AutoResponseTestInput, AutoResponseTestResult, AutomationCandidate, AutomationRuleSet,
    AutomationStatus, ExampleResult, ExperimentSelection, HeaderRuleChange, HeaderRulePlacement,
    HeaderRuleTestInput, ResponseSet, ResponseSetApplyUndo, ResponseSetChange,
    ResponseSetIntakeDestination, ResponseSetIntakeInput, ResponseSetIntakeMode,
    ResponseSetIntakeResult, ResponseSetIntakeReview, ResponseSetIntakeRow,
    ResponseSetIntakeSource, ResponseSetIntakeTrafficPage, ResponseSetIntakeTrafficQuery,
    ResponseSetIntakeTrafficRow, ResponseSetSnapshot, ResponseSetVersion, RuleDiagnostic,
    RuleUsage, TextTransformTestInput,
};
pub use autoresponse_batch::{AutoResponseBatchInput, AutoResponseBatchResult};
pub use body_ranges::{BodyBytePage, BodyRangeRequest};
pub use body_store::{
    BodyAvailability, BodyRange, BodyReadLease, BodyStore, BodyStoreConfig, BodyStoreCounters,
    BodyStoreError, BufferLimit, BufferStatus, BufferStorage, DEFAULT_BODY_READ_BYTES,
    RetentionMode, StoredBodyMetadata,
};
pub use breakpoints::{
    BreakpointCorrelation, BreakpointDecision, BreakpointDetail, BreakpointOutcome,
    BreakpointOutcomeKind, BreakpointPhaseInput, BreakpointQueueStatus, BreakpointRearm,
    BreakpointSettings, BreakpointSkip, BreakpointStatus, PausedExchange, PausedSummary,
};
pub use build_info::{BuildDependency, BuildIdentity, BuildInfo, BundledSource, HostBuildInfo};
pub use capture_text::CaptureTextPage;
pub use captured_page::{CapturedPage, CapturedResource};
pub use captured_page_choices::{CapturedPageChoice, CapturedPageChoices};
pub use captured_page_report::PreviewRuleSnapshot;
pub use captured_page_report::{
    CapturedPageDiagnostics, CapturedPageOptions, CapturedPageReport, CapturedPageScope,
    CapturedPreviewRequest, CapturedResourceDecision,
};
pub use certificates::{
    AlpsContents, CertificateConnection, CertificateField, CertificateInspection, CertificateView,
};
pub use client_certificates::{
    ClientCertificateDecision, ClientCertificateIdentity, ClientCertificateManager,
    ClientCertificatePending, ClientCertificateRequestDetail, ClientCertificateStatus,
};
pub use composer::{
    ComposerBodySource, ComposerHeader, ComposerHistoryRequest, ComposerOrigin, ComposerRequest,
    ComposerResult, ComposerSentRequest, ComposerSnapshot, SystemReplayExecutor,
};
pub use diagnostics::{
    DiagnosticEvent, DiagnosticLevel, DiagnosticsReport, RuntimeDiagnostics, SupportBundleRequest,
    SupportBundleResult,
};
pub use experiment_pages::{ExperimentPreviewPage, ExperimentPreviewPages};
pub use inspector::{
    AutoResponseMatchView, BodyEditView, BodyInspection, BodyInspectionRequest, BodyRepresentation,
    BodyView, HeadView, HeaderCopy, HeaderEffectView, HeaderPage, HeaderSummary, HeaderView,
    ScriptExecutionView, ScriptReportView, SessionDetail,
};
pub use lifecycle::{
    CaCreateRequest, CaIdentity, ProxyRoute, ProxyStartRequest,
    interception_certificate_thumbprint, protect_ca_private_key, validate_ca_private_key,
};
pub use product_state::{
    ArtifactKind, PrivacySettings, ProductPreferences, ProductSettingsSection, ProductState,
    RecentArtifact, ThemePreference, WindowState,
};
pub use request_actions::{ComposerSource, RequestCommand, RequestCommandFormat, RequestFile};
pub use response_assets::{
    AuthoredResponseAsset, ImportResponseAsset, LinkedResponseBody, ResponseAsset,
    ResponseAssetEdit, ResponseAssetHeaders, ResponseAssetInspection, ResponseAssetProvenance,
    ResponseBodyFileInfo, ResponseBodyFileMode, SessionResponseAsset,
};
pub use response_file::{ResponseFile, ResponseFileResult};
pub use scripts::{
    ScriptCandidate, ScriptDraft, ScriptInspectionItem, ScriptInspectionStatus, ScriptLanguage,
    ScriptRevision, ScriptRuntimeStatus, ScriptStatus,
};
pub use search::{
    TrafficSearchEntry, TrafficSearchMatch, TrafficSearchMode, TrafficSearchProgress,
    TrafficSearchRequest, TrafficSearchResult,
};
use serde::Serialize;
pub use sessions::{
    ClientIdentityView, FilterOperator, SessionColumnFilter, SessionHint, SessionPage,
    SessionQueryInput, SessionSort, SessionSummary, SessionUpdateSubscription, SortDirection,
    TrafficDimension, TrafficFacet, TrafficFacetInput, TrafficFacetOption, TrafficFacetPage,
    TrafficFilterGroup, TrafficFilterValue, TrafficSelectionMode, TrafficTimelineRow, TrafficView,
};
use thiserror::Error;
pub use trace_save::{TraceSaveFormat, TraceSaveOptions, TraceSaveProgress, TraceSaveResult};
pub use traces::{
    PreparedTraceImport, TraceImportProgress, TraceImportRequest, TraceImportResult,
    TraceInspection, TraceMetadataView,
};
pub use traffic_header_columns::{
    HeaderColumn, HeaderColumnSearch, HeaderColumnSide, TrafficHeaderCell, TrafficHeaderValue,
};
pub use transmog_control_model::DecisionAction as BreakpointAction;
pub use transmog_core::client_authentication::ClientCertificatePolicy;
pub use transmog_core::connection_policy::AllowedHttpProtocols;
pub use transmog_core::process_inspection::{ProcessInspectionMode, ProcessInspectionPolicy};
pub use transmog_script::diagnostic_sources::SourcePage as ScriptSourcePage;
pub use transmog_script::{
    ExceptionDiagnostic, LogRun, ScriptAction, ScriptInvocation, ScriptResult, ScriptScenario,
    ScriptScenarioResult,
};
use transmog_session::{
    ApplicationSessionService, HostIntegration, ReplayExecutor, ServiceConfig, ServiceError,
    ServiceStatus,
};
pub use version::application_version;
pub use workspace::{
    ColumnPreference, ExtensionHighlight, HighlightColor, ResponseSetGuideAction,
    ResponseSetGuideHistory, ResponseSetGuideUpdate, TrafficColumn, TrafficLayout,
    WorkspacePreferences,
};

/// Stable application failure category suitable for presentation boundaries.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorCategory {
    /// Encrypted input needs a transient password.
    PasswordRequired,
    /// The supplied input password was rejected.
    InvalidPassword,
    /// Caller input failed validation.
    InvalidInput,
    /// A requested file semantic or capability is not implemented by this build.
    Unsupported,
    /// An explicit operation was canceled before publication.
    Canceled,
    /// Requested operation conflicts with current application state.
    Conflict,
    /// A finite resource or result limit was reached.
    Limit,
    /// An external resource was unavailable.
    Unavailable,
    /// An operation failed but may be retried without changing its meaning.
    Retryable,
    /// An internal operation failed with a redaction-safe description.
    Internal,
}

/// Bounded, redaction-safe application error.
#[derive(Clone, Eq, Error, PartialEq, Serialize)]
#[error("{message}")]
#[serde(rename_all = "camelCase")]
pub struct AppError {
    /// Stable machine-readable category.
    pub category: ErrorCategory,
    /// Operator-safe message.
    pub message: String,
    /// Whether retrying the same action can be useful.
    pub retryable: bool,
    /// Ephemeral authored evidence. Generic error serializers must not disclose it.
    #[serde(skip)]
    pub exception: Option<Box<transmog_script::ExceptionDiagnostic>>,
    /// Accepted console evidence. Only explicit local authoring DTOs may disclose it.
    #[serde(skip)]
    pub logs: Vec<LogRun>,
}

impl std::fmt::Debug for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppError")
            .field("category", &self.category)
            .field("message", &self.message)
            .field("retryable", &self.retryable)
            .field("exception_available", &self.exception.is_some())
            .field("log_runs", &self.logs.len())
            .finish()
    }
}

impl AppError {
    pub(crate) fn new(
        category: ErrorCategory,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        let message = message.into().chars().take(512).collect();
        Self {
            category,
            message,
            retryable,
            exception: None,
            logs: Vec::new(),
        }
    }

    pub(crate) fn with_exception(
        mut self,
        exception: Option<Box<transmog_script::ExceptionDiagnostic>>,
    ) -> Self {
        self.exception = exception.filter(|diagnostic| diagnostic.is_bounded());
        self
    }

    pub(crate) fn with_logs(mut self, logs: Vec<LogRun>) -> Self {
        if logs.len() <= 9 && logs.iter().all(LogRun::is_bounded) {
            self.logs = logs;
        }
        self
    }
}

impl From<transmog_capture::CaptureError> for AppError {
    fn from(error: transmog_capture::CaptureError) -> Self {
        let category = match error {
            transmog_capture::CaptureError::PasswordRequired => ErrorCategory::PasswordRequired,
            transmog_capture::CaptureError::InvalidPassword => ErrorCategory::InvalidPassword,
            _ => ErrorCategory::InvalidInput,
        };
        Self::new(category, error.to_string(), false)
    }
}
impl From<transmog_saz::SazError> for AppError {
    fn from(error: transmog_saz::SazError) -> Self {
        let category = match error {
            transmog_saz::SazError::PasswordRequired => ErrorCategory::PasswordRequired,
            transmog_saz::SazError::InvalidPassword => ErrorCategory::InvalidPassword,
            _ => ErrorCategory::InvalidInput,
        };
        Self::new(category, error.to_string(), false)
    }
}

impl From<ServiceError> for AppError {
    fn from(error: ServiceError) -> Self {
        let (category, retryable) = match error {
            ServiceError::AlreadyRunning | ServiceError::FailedRunNeedsStop => {
                (ErrorCategory::Conflict, false)
            }
            ServiceError::HostRestore(_) | ServiceError::HostRestorePending => {
                (ErrorCategory::Retryable, true)
            }
            ServiceError::ListenerAddress(_)
            | ServiceError::Runtime(_)
            | ServiceError::Capture(_)
            | ServiceError::HostApply(_) => (ErrorCategory::Unavailable, true),
        };
        Self::new(category, error.to_string(), retryable)
    }
}

/// Public application lifecycle state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppLifecycle {
    /// No proxy run is active.
    Stopped,
    /// The proxy listener is active.
    Running,
    /// Host proxy settings are restored while admitted work finishes.
    Draining,
    /// Graceful shutdown is in progress.
    Stopping,
    /// The last proxy run failed.
    Failed,
}

/// How clients reach an owned proxy run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ProxyRoutingMode {
    /// Windows routes traffic through this listener.
    System,
    /// Clients are configured individually.
    Manual,
}

/// Bounded status read model returned to every presentation layer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    /// Current lifecycle category.
    pub lifecycle: AppLifecycle,
    /// Bound listener endpoint, when one exists.
    pub listener: Option<String>,
    /// Routing selected when the owned run started.
    pub routing_mode: Option<ProxyRoutingMode>,
    /// Operator-safe status summary.
    pub summary: String,
    /// Whether exact host restoration remains pending.
    pub host_restore_pending: bool,
    /// Policy applied to newly accepted connections, or saved policy while stopped.
    pub process_inspection: transmog_core::process_inspection::ProcessInspectionPolicy,
    /// Effective HTTPS decryption for the owned run; absent while stopped.
    pub https_decryption: Option<bool>,
    /// Connections bypassed because their executable name could not be resolved.
    pub unresolved_process_connections: u64,
}

/// Construction settings for the application facade.
#[derive(Clone, Default)]
pub struct AppConfig {
    /// Optional immutable embedding trust snapshot; None uses operating-system roots.
    pub upstream_trust: Option<Arc<transmog_tls::TrustSnapshot>>,
    /// Optional shared request-driven certificate controller for this owning application.
    pub client_certificates: Option<ClientCertificateManager>,
    /// Session-service limits and same-build identity.
    pub service: ServiceConfig,
    /// Route-aware executor shared by composer/replay operations.
    pub replay_executor: Option<Arc<dyn ReplayExecutor>>,
    /// Optional prefix for crash-safe product-state generations.
    pub product_state_path: Option<PathBuf>,
    /// Optional bounded JSON-lines operational log.
    pub diagnostics_log_path: Option<PathBuf>,
    /// Optional immutable build metadata supplied by the embedding executable.
    pub host_build_info: Option<HostBuildInfo>,
    /// Optional product-layer on-disk response-body cache.
    pub body_store: Option<BodyStoreConfig>,
    /// Optional crash-recoverable built-in automation workspace prefix.
    pub automation_path: Option<PathBuf>,
    /// Optional durable content-addressed response asset directory.
    pub response_asset_root: Option<PathBuf>,
    /// Optional durable captured-demo storage, independent of Traffic retention.
    pub saved_demo_root: Option<PathBuf>,
    /// Optional crash-safe script workspace prefix.
    pub script_workspace_path: Option<PathBuf>,
    /// Exact packaged isolated script-host executable.
    pub script_host_executable: Option<PathBuf>,
    /// Exact packaged isolated raster preview worker executable.
    pub preview_worker_executable: Option<PathBuf>,
    /// Shared extension installations and workers across owning windows.
    pub extensions: Option<transmog_extension_registry::Registry>,
}

impl std::fmt::Debug for AppConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppConfig")
            .field(
                "upstream_trust",
                &self.upstream_trust.as_ref().map(|trust| trust.generation()),
            )
            .field("client_certificates", &self.client_certificates.is_some())
            .field("service", &self.service)
            .field("replay_executor", &self.replay_executor.is_some())
            .field("product_state_path", &self.product_state_path)
            .field("diagnostics_log_path", &self.diagnostics_log_path)
            .field("host_build_info", &self.host_build_info)
            .field("body_store", &self.body_store)
            .field("automation_path", &self.automation_path)
            .field("response_asset_root", &self.response_asset_root)
            .field("saved_demo_root", &self.saved_demo_root)
            .field("script_workspace_path", &self.script_workspace_path)
            .field("script_host_executable", &self.script_host_executable)
            .field("preview_worker_executable", &self.preview_worker_executable)
            .field("extensions", &self.extensions.is_some())
            .finish()
    }
}

struct ProductSettingsStartGuard(Arc<std::sync::atomic::AtomicBool>);

#[derive(Clone)]
struct ProxyCertificateSettings {
    request: ProxyStartRequest,
    host_integration: bool,
}

#[derive(Clone, Copy)]
struct HttpsSettingsValidation<'a> {
    fallback_request: &'a ProxyStartRequest,
    validate_trust: &'a dyn Fn(&str, bool, &ProxyStartRequest) -> Result<(), String>,
}

impl Drop for ProductSettingsStartGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Holds the published Composer evidence selected for a workspace close snapshot.
#[derive(Clone)]
pub struct WorkspaceLiveCapture {
    application: Application,
    composer_responses: WorkspaceComposerResponses,
}

type WorkspaceComposerResponses = std::collections::HashMap<
    transmog_core::intercept::ExchangeId,
    Arc<composer_response::ComposerResponse>,
>;

impl WorkspaceLiveCapture {
    fn retain_current_composer_responses(&mut self) {
        let catalog = self.application.service.catalog();
        self.composer_responses.extend(
            self.application
                .composer
                .published_responses()
                .into_iter()
                .filter_map(|response| {
                    let id = response.traffic_exchange()?;
                    catalog.with_heads(id, |_| ())?;
                    Some((id, response))
                }),
        );
    }

    /// Also holds the Composer responses published since the close prompt opened.
    #[must_use]
    pub fn with_current_composer_responses(&self) -> Self {
        let mut capture = self.clone();
        capture.retain_current_composer_responses();
        capture
    }

    /// Whether this run has visible proxy or Composer traffic to save.
    pub fn has_traffic(&self) -> bool {
        self.application
            .service
            .catalog()
            .has_visible_live_entries()
            || !self.composer_responses.is_empty()
    }

    /// Saves the selected Composer exchanges and the proxy traffic retained after shutdown.
    ///
    /// # Errors
    /// Returns an error if there is no evidence, the export fails, or the destination exists.
    pub async fn save(&self, destination: PathBuf) -> Result<TraceSaveResult, AppError> {
        trace_save::save(
            self.application.clone(),
            destination,
            TraceSaveOptions::default(),
            trace_save::DestinationPolicy::CreateNew,
            trace_save::SaveScope::LiveWorkspace(self.composer_responses.clone()),
            Arc::new(|_| {}),
        )
        .await
    }
}

/// Cloneable owner of authoritative application state.
#[derive(Clone)]
pub struct Application {
    live_parent: Option<Arc<Application>>,
    preview_capture: String,
    upstream_trust: Option<Arc<transmog_tls::TrustSnapshot>>,
    proxy_certificate: Arc<std::sync::Mutex<Option<boring::x509::X509>>>,
    proxy_certificate_settings: Arc<std::sync::Mutex<Option<ProxyCertificateSettings>>>,
    client_certificates: Option<ClientCertificateManager>,
    certificate_policy_operation: Arc<std::sync::Mutex<()>>,
    network_profile_operation: Arc<tokio::sync::Mutex<()>>,
    response_set_operation: Arc<std::sync::Mutex<()>>,
    service: ApplicationSessionService,
    runtime_ids: Arc<transmog_runtime::AtomicRuntimeIdGenerator>,
    runtime_limits: Option<transmog_runtime::RuntimeLimits>,
    cursors: Arc<std::sync::Mutex<sessions::CursorRegistry>>,
    breakpoints: breakpoints::BreakpointManager,
    breakpoint_rules: breakpoint_rules::Library,
    composer: composer::ComposerManager,
    product_state: product_state::ProductStateManager,
    product_settings_operation: Arc<std::sync::Mutex<()>>,
    product_settings_starting: Arc<std::sync::atomic::AtomicBool>,
    diagnostics: diagnostics::DiagnosticLog,
    body_store: Option<BodyStore>,
    buffer_preferences: bool,
    entry_preferences: bool,
    automation: automation::AutomationRegistry,
    response_assets: response_assets::ResponseAssetStore,
    saved_demos: saved_demos::SavedDemoRegistry,
    scripts: scripts::ScriptRegistry,
    debuggers: debugging::Debuggers,
    debugger_workspace: debugger_workspace::Workspace,
    traffic_favorites: traffic_favorites::Library,
    previews: preview::PreviewService,
    traces: traces::TraceRegistry,
    inspection: Arc<std::sync::Mutex<capture_text::InspectionCache>>,
    searches: search::SearchRegistry,
    traffic_views: Arc<std::sync::Mutex<sessions::TrafficViews>>,
    ca_keys: Arc<classifications::CurveCache>,
    traffic_clear_expirations: Arc<std::sync::Mutex<traffic_clear::UndoExpirations>>,
    comparisons: comparison::ComparisonRegistry,
    export_reviews: export_review::ReviewRegistry,
    visualizers: Arc<visualizers::Service>,
    auth: Arc<auth::Service>,
}

impl std::fmt::Debug for Application {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Application")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl Application {
    /// Creates an idle application with finite service state.
    ///
    /// # Errors
    ///
    /// Returns a bounded application error if the owned service cannot start.
    pub fn new(config: AppConfig) -> Result<Self, AppError> {
        Self::with_diagnostics(config, None)
    }

    /// Creates an independent workspace with the host application's operational log
    /// and build metadata. Uses the host's diagnostics configuration.
    ///
    /// # Errors
    /// Returns a bounded application error if the workspace cannot initialize.
    pub fn new_with_shared_diagnostics(config: AppConfig, host: &Self) -> Result<Self, AppError> {
        Self::with_diagnostics(config, Some(host.diagnostics.clone()))
    }

    #[allow(clippy::too_many_lines)]
    fn with_diagnostics(
        config: AppConfig,
        shared: Option<diagnostics::DiagnosticLog>,
    ) -> Result<Self, AppError> {
        let traffic_favorites =
            traffic_favorites::Library::load(config.script_workspace_path.as_deref());
        let debugger_workspace =
            debugger_workspace::Workspace::load(config.script_workspace_path.as_deref());
        let breakpoint_rules =
            breakpoint_rules::Library::new(config.script_workspace_path.as_deref());
        let (product_state, mut warning) =
            product_state::ProductStateManager::load(config.product_state_path);
        let initial_state = product_state.snapshot();
        if let Some(executor) = &config.replay_executor {
            let profile = &initial_state.preferences.network_profiles.active_profile;
            match executor.prepare_network_profile(profile.clone()) {
                Ok(apply) => apply(),
                Err(error) if executor.defer_unavailable_network_profile(profile, &error) => {
                    let message = format!(
                        "Network profile unavailable: {error}. Repair the PKI metadata file or choose another profile in Settings."
                    );
                    warning = Some(
                        warning.map_or_else(|| message.clone(), |old| format!("{old}; {message}")),
                    );
                }
                Err(error) => {
                    return Err(AppError::new(
                        ErrorCategory::Unavailable,
                        error.to_string(),
                        true,
                    ));
                }
            }
        }
        if let Some(manager) = &config.client_certificates {
            manager.replace_policy(initial_state.preferences.client_certificate_policy.clone())?;
        }
        let composer = composer::ComposerManager::with_protocols(
            config.replay_executor,
            initial_state.preferences.allowed_outbound_protocols,
            initial_state.preferences.reuse_server_connections,
        );
        composer.set_buffer_limit(initial_state.privacy.buffer_limit);
        let apply_buffer_preferences = config
            .body_store
            .as_ref()
            .is_some_and(|config| config.use_product_preferences);
        let body_store = config
            .body_store
            .map(BodyStore::new)
            .transpose()
            .map_err(|error| AppError::new(ErrorCategory::Unavailable, error.to_string(), true))?;
        let response_assets =
            response_assets::ResponseAssetStore::load(config.response_asset_root)?;
        let automation = automation::AutomationRegistry::load(
            config.automation_path,
            Arc::new(response_assets.clone()),
        )?;
        let saved_demos = saved_demos::SavedDemoRegistry::load_available(config.saved_demo_root);
        let saved_demo_warning = saved_demos
            .reconcile_owners(
                &automation
                    .status()
                    .response_sets
                    .iter()
                    .map(|set| (set.id.clone(), set.incarnation.clone()))
                    .collect(),
            )
            .err();
        let scripts = scripts::ScriptRegistry::load(
            config.script_workspace_path,
            config.script_host_executable,
            Arc::new(response_assets.clone()),
        )?;
        let previews = preview::PreviewService::new(config.preview_worker_executable);
        let build_id = Arc::clone(&config.service.control_build_id);
        let entry_preferences = config.service.sessions.max_sessions.is_none();
        let service = ApplicationSessionService::with_body_observer(
            config.service,
            body_store.as_ref().map(|store| {
                (
                    Arc::new(store.clone()) as Arc<dyn transmog_core::observe::Observer>,
                    store.observer_config(),
                )
            }),
        )
        .map_err(AppError::from)?;
        let searches = search::SearchRegistry::default();
        service
            .catalog()
            .set_release_handler(searches.deferred_forget());
        let diagnostics = shared.unwrap_or_else(|| {
            diagnostics::DiagnosticLog::new(config.diagnostics_log_path)
                .with_host_build_info(config.host_build_info)
        });
        if let Some(failure) = saved_demo_warning {
            diagnostics.record(
                diagnostics::DiagnosticLevel::Warning,
                "saved-demos",
                "storage-unavailable",
                &failure.message,
            );
        }
        diagnostics.record(
            diagnostics::DiagnosticLevel::Info,
            "application",
            "startup",
            "Transmog application initialized",
        );
        service.set_redact_sensitive_headers(initial_state.privacy.redact_sensitive_headers);
        service.catalog().set_stream_content_retention(
            initial_state.privacy.retain_request_bodies,
            initial_state.privacy.retain_response_bodies,
        );
        if entry_preferences {
            service.catalog().set_live_entry_limit(
                initial_state
                    .privacy
                    .max_live_entries
                    .and_then(std::num::NonZeroUsize::new),
            );
        }
        if let Some(store) = &body_store {
            let privacy = initial_state.privacy;
            store
                .track_live_history(service.catalog())
                .map_err(|error| {
                    AppError::new(ErrorCategory::Unavailable, error.to_string(), true)
                })?;
            if apply_buffer_preferences {
                store
                    .set_buffer_limit(privacy.buffer_limit)
                    .map_err(|error| {
                        AppError::new(ErrorCategory::Unavailable, error.to_string(), true)
                    })?;
            }
            store.set_request_body_limit(privacy.request_body_limit);
            store.set_privacy(
                privacy.retain_request_bodies,
                privacy.retain_response_bodies,
                privacy.redact_sensitive_headers,
            );
            store.set_mode(
                if privacy.retain_response_bodies || privacy.retain_request_bodies {
                    RetentionMode::Circular
                } else {
                    RetentionMode::Off
                },
            );
        }
        if let Some(warning) = warning {
            diagnostics.record(
                diagnostics::DiagnosticLevel::Warning,
                "product-state",
                "state-recovered",
                &warning,
            );
        }
        let mut capture_nonce = [0_u8; 16];
        getrandom::fill(&mut capture_nonce).map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Capture identity could not be created",
                true,
            )
        })?;
        let preview_capture = format!("{:032x}", u128::from_le_bytes(capture_nonce));
        let visualizers = Arc::new(visualizers::Service::new(
            config.extensions.unwrap_or_default(),
            preview_capture.clone(),
        ));
        Ok(Self {
            live_parent: None,
            preview_capture,
            upstream_trust: config.upstream_trust,
            proxy_certificate: Arc::new(std::sync::Mutex::new(None)),
            proxy_certificate_settings: Arc::new(std::sync::Mutex::new(None)),
            client_certificates: config.client_certificates,
            certificate_policy_operation: Arc::new(std::sync::Mutex::new(())),
            network_profile_operation: Arc::new(tokio::sync::Mutex::new(())),
            response_set_operation: Arc::new(std::sync::Mutex::new(())),
            service: service.clone(),
            runtime_ids: Arc::new(transmog_runtime::AtomicRuntimeIdGenerator::new()),
            runtime_limits: None,
            cursors: Arc::new(std::sync::Mutex::new(sessions::CursorRegistry::default())),
            breakpoints: breakpoints::BreakpointManager::new(service, build_id),
            breakpoint_rules,
            composer,
            product_state,
            product_settings_operation: Arc::new(std::sync::Mutex::new(())),
            product_settings_starting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            diagnostics,
            body_store,
            buffer_preferences: apply_buffer_preferences,
            entry_preferences,
            automation,
            response_assets,
            saved_demos,
            scripts,
            debuggers: debugging::Debuggers::default(),
            debugger_workspace,
            traffic_favorites,
            previews,
            traces: traces::TraceRegistry::default(),
            inspection: Arc::default(),
            searches,
            traffic_views: Arc::new(std::sync::Mutex::new(sessions::TrafficViews::default())),
            ca_keys: Arc::default(),
            traffic_clear_expirations: Arc::default(),
            comparisons: comparison::ComparisonRegistry::default(),
            export_reviews: export_review::ReviewRegistry::default(),
            visualizers,
            auth: Arc::new(auth::Service::default()),
        })
    }

    /// Returns validated product preferences and window/artifact state.
    pub fn product_state(&self) -> ProductState {
        self.product_state.snapshot()
    }

    /// Prepares this window's Composer transport without changing captured evidence or preferences.
    /// # Errors
    /// Returns an adapter construction failure, preserving the current pools.
    pub fn prepare_replay_network_profile(
        &self,
        profile: NetworkProfileSnapshot,
    ) -> Result<Box<dyn FnOnce() + Send>, AppError> {
        self.composer.prepare_network_profile(profile)
    }

    /// Resolves canonical revisions for review and transport preparation without saving.
    /// # Errors
    /// Returns invalid or stale profile edits.
    pub fn preview_network_profiles(
        &self,
        expected_revision: u64,
        profiles: Vec<NetworkProfileSnapshot>,
        use_profile: Option<&str>,
    ) -> Result<NetworkProfiles, AppError> {
        self.product_state
            .edit_network_profiles(expected_revision, profiles, use_profile)
    }

    /// Saves definitions and optionally activates a recipe with fresh pools for new work.
    /// # Errors
    /// Returns validation, construction or persistence failures without activating partial settings.
    pub async fn save_network_profiles(
        &self,
        expected_revision: u64,
        profiles: Vec<NetworkProfileSnapshot>,
        use_profile: Option<String>,
    ) -> Result<NetworkProfiles, AppError> {
        let _operation = self.network_profile_operation.lock().await;
        let next = self.product_state.edit_network_profiles(
            expected_revision,
            profiles,
            use_profile.as_deref(),
        )?;
        if next.active_profile
            == self
                .product_state
                .snapshot()
                .preferences
                .network_profiles
                .active_profile
            && use_profile.is_none()
        {
            return self
                .product_state
                .save_network_profiles(expected_revision, next);
        }
        let replay = self.prepare_replay_network_profile(next.active_profile.clone())?;
        let control = self.service.proxy_control();
        let runtime = if let Some(control) = &control {
            Some(
                control
                    .prepare_network_profile(next.active_profile.clone())
                    .await
                    .map_err(|error| {
                        AppError::new(ErrorCategory::Unavailable, error.to_string(), true)
                    })?,
            )
        } else {
            None
        };
        let saved = self
            .product_state
            .save_network_profiles(expected_revision, next)?;
        replay();
        if let Some(runtime) = runtime {
            runtime.commit();
        }
        Ok(saved)
    }

    /// Saves custom network profile definitions without changing active transport settings.
    /// # Errors
    /// Returns validation, stale revision or persistence failures, preserving the active recipe.
    pub fn save_network_profile_definitions(
        &self,
        expected_revision: u64,
        profiles: Vec<NetworkProfileSnapshot>,
    ) -> Result<NetworkProfiles, AppError> {
        let next = self
            .product_state
            .edit_network_profiles(expected_revision, profiles, None)?;
        self.product_state
            .save_network_profiles(expected_revision, next)
    }

    /// Shared public decision controller, when supported by the desktop host.
    #[must_use]
    pub fn client_certificates(&self) -> Option<&ClientCertificateManager> {
        self.client_certificates.as_ref()
    }

    /// Crash-safely saves only client-certificate host authorization and applies it to new admissions.
    /// # Errors
    /// Returns validation/persistence errors without replacing live policy on a failed save.
    pub fn save_client_certificate_policy(
        &self,
        policy: ClientCertificatePolicy,
    ) -> Result<ClientCertificatePolicy, AppError> {
        let manager = self.client_certificates.as_ref().ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Client certificates are unavailable in this application",
                false,
            )
        })?;
        let _operation = self
            .certificate_policy_operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = self.product_state.save_client_certificate_policy(policy)?;
        manager.replace_policy(policy.clone())?;
        Ok(policy)
    }

    /// Updates connection reuse in built-in Composer transports.
    pub fn set_replay_server_connection_reuse(&self, enabled: bool) {
        self.composer.set_reuse_server_connections(enabled);
    }

    /// Applies the owning desktop's protocol policy to this window's replay
    /// executor without replacing its independent workspace preferences.
    /// Existing connections remain usable until close.
    pub fn set_replay_outbound_protocols(
        &self,
        allowed: transmog_core::connection_policy::AllowedHttpProtocols,
    ) {
        self.composer.set_outbound_protocols(allowed);
    }
    /// Cancels this window's admitted Composer work, including certificate waits.
    /// Later requests from a reopened owning window remain usable.
    pub fn cancel_composer_requests(&self) {
        self.composer.cancel_all();
    }

    /// Saves the routing preference for the next fresh listener.
    ///
    /// # Errors
    /// Returns a persistence failure without changing the previous preference.
    pub fn save_proxy_routing(&self, configure_system_proxy: bool) -> Result<(), AppError> {
        let _operation = self
            .product_settings_operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.product_state
            .save_proxy_routing(configure_system_proxy)
    }

    /// Saves window geometry without republishing proxy settings or other desktop state.
    ///
    /// # Errors
    /// Returns a bounded validation or persistence error.
    pub fn save_window_state(&self, window: WindowState) -> Result<(), AppError> {
        let _operation = self
            .product_settings_operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.product_state.save_window_state(window)
    }

    /// Saves non-sensitive workspace presentation without overwriting other settings.
    ///
    /// # Errors
    /// Returns a bounded validation or persistence failure.
    pub fn save_workspace_preferences(
        &self,
        preferences: WorkspacePreferences,
    ) -> Result<WorkspacePreferences, AppError> {
        self.product_state.save_workspace(preferences)
    }

    /// Atomically updates per-user guide history without changing automation or layout.
    ///
    /// # Errors
    /// Returns a persistence failure without changing the previous history.
    pub fn update_response_set_guide(
        &self,
        action: ResponseSetGuideAction,
    ) -> Result<ResponseSetGuideUpdate, AppError> {
        self.product_state.update_response_set_guide(action)
    }

    /// Validates and crash-safely persists product state when configured.
    ///
    /// # Errors
    /// Returns a bounded validation or persistence error. A persistence error
    /// never changes proxy lifecycle state or prevents shutdown.
    pub fn save_product_state(&self, state: ProductState) -> Result<ProductState, AppError> {
        self.save_product_state_inner(
            state,
            None,
            None,
            product_state::DecryptionWrite::Authored,
            None,
        )
    }

    /// Saves settings with a checked process-policy baseline from the editing window.
    ///
    /// # Errors
    /// Returns validation, persistence, or conflicting process-policy edits without applying them.
    pub fn save_product_state_with_process_inspection(
        &self,
        state: ProductState,
        expected: &transmog_core::process_inspection::ProcessInspectionPolicy,
    ) -> Result<ProductState, AppError> {
        self.save_product_state_inner(
            state,
            None,
            Some(expected),
            product_state::DecryptionWrite::Authored,
            None,
        )
    }

    /// Saves desktop preferences using the editor's independently loaded field baselines.
    /// Unauthored process and HTTPS choices merge with the latest durable settings.
    ///
    /// # Errors
    /// Returns settings validation, persistence, conflicting process edits, or a retryable startup error.
    pub fn save_product_settings(
        &self,
        state: ProductState,
        expected_process: Option<&ProcessInspectionPolicy>,
        expected_decrypt_https: Option<bool>,
    ) -> Result<ProductState, AppError> {
        self.save_product_state_inner(
            state,
            None,
            expected_process,
            expected_decrypt_https.map_or(
                product_state::DecryptionWrite::Preserve,
                product_state::DecryptionWrite::Checked,
            ),
            None,
        )
    }

    /// Saves desktop settings, validating certificate setup before enabling HTTPS inspection.
    /// Active runs retain their certificate paths and host integration choice.
    /// The fallback request applies when no proxy is owned; disabling never reads CA material.
    /// The validator runs inside the settings transaction and must not call Application
    /// state or settings APIs. It receives the exact CA identity, active host-integration
    /// choice and certificate paths; it may validate trust and protect legacy key storage.
    ///
    /// # Errors
    /// Returns validation, certificate trust, or persistence errors before publishing the change.
    pub fn save_product_settings_with_https_validation(
        &self,
        state: ProductState,
        expected_process: Option<&ProcessInspectionPolicy>,
        expected_decrypt_https: Option<bool>,
        fallback_request: &ProxyStartRequest,
        validate_trust: impl Fn(&str, bool, &ProxyStartRequest) -> Result<(), String>,
    ) -> Result<ProductState, AppError> {
        self.save_product_settings_in_section(
            None,
            state,
            expected_process,
            expected_decrypt_https,
            fallback_request,
            validate_trust,
        )
    }

    /// Saves settings owned by the selected form, merging with current durable state.
    /// With no section, this has the behavior of [`Self::save_product_settings_with_https_validation`].
    /// Certificate validation follows the same transaction and callback rules as that method.
    ///
    /// # Errors
    /// Returns validation, certificate trust, or persistence errors before publishing the change.
    pub fn save_product_settings_in_section(
        &self,
        section: Option<ProductSettingsSection>,
        state: ProductState,
        expected_process: Option<&ProcessInspectionPolicy>,
        expected_decrypt_https: Option<bool>,
        fallback_request: &ProxyStartRequest,
        validate_trust: impl Fn(&str, bool, &ProxyStartRequest) -> Result<(), String>,
    ) -> Result<ProductState, AppError> {
        self.save_product_state_inner(
            state,
            section,
            expected_process,
            expected_decrypt_https.map_or(
                product_state::DecryptionWrite::Authored,
                product_state::DecryptionWrite::Checked,
            ),
            Some(HttpsSettingsValidation {
                fallback_request,
                validate_trust: &validate_trust,
            }),
        )
    }

    #[allow(clippy::too_many_lines)] // Preserve prepare, durable commit and live publication ordering together.
    fn save_product_state_inner(
        &self,
        state: ProductState,
        section: Option<ProductSettingsSection>,
        expected: Option<&transmog_core::process_inspection::ProcessInspectionPolicy>,
        decryption: product_state::DecryptionWrite,
        https_validation: Option<HttpsSettingsValidation<'_>>,
    ) -> Result<ProductState, AppError> {
        // Keep durable settings and their runtime publication ordered across clones.
        let _operation = self
            .product_settings_operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self
            .product_settings_starting
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(AppError::new(
                ErrorCategory::Unavailable,
                "Proxy is starting. Try saving again in a moment.",
                true,
            ));
        }
        let state = if section.is_none() {
            product_state::validate(state)?
        } else {
            state
        };
        let updates_privacy = section != Some(ProductSettingsSection::Connection);
        let updates_connection = section != Some(ProductSettingsSection::Preferences);
        let control = self.service.proxy_control();
        let run_settings = self
            .proxy_certificate_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let prepared_result = self.product_state.save_settings_prepared(
            state,
            section,
            expected,
            decryption,
            |next, previous| {
                if updates_privacy
                    && self.buffer_preferences
                    && let Some(store) = &self.body_store
                {
                    store
                        .prepare_buffer_limit(next.privacy.buffer_limit)
                        .map_err(|error| {
                            AppError::new(ErrorCategory::Unavailable, error.to_string(), true)
                        })?;
                }
                let enabling = updates_connection
                    && next.preferences.decrypt_https
                    && (control.as_ref().is_some_and(|control| !control.https_decryption())
                        || https_validation.is_some() && !previous.preferences.decrypt_https);
                if !enabling {
                    return Ok(None);
                }
                let settings = run_settings.as_ref().filter(|_| control.is_some());
                let request = settings.map(|settings| &settings.request)
                    .or_else(|| https_validation.as_ref().map(|validation| validation.fallback_request))
                    .ok_or_else(|| AppError::new(ErrorCategory::InvalidInput,
                        "Set up the interception certificate in Settings → Connection before enabling HTTPS decryption.", false))?;
                let prepared = lifecycle::prepare_https_interception(request)?;
                if let Some(validation) = &https_validation {
                    let host_integration = settings.map_or(
                        next.preferences.configure_system_proxy,
                        |settings| settings.host_integration,
                    );
                    (validation.validate_trust)(&prepared.thumbprint, host_integration, request)
                        .map_err(|message| AppError::new(ErrorCategory::InvalidInput,
                            format!("{message} Open Settings → Connection to set up HTTPS interception, then save again."), false))?;
                }
                Ok(Some(prepared))
            },
        );
        let (result, prepared) = match prepared_result {
            Ok((state, prepared)) => (Ok(state), prepared),
            Err(error) => (Err(error), None),
        };
        if let Ok(state) = &result
            && updates_privacy
        {
            self.service
                .set_redact_sensitive_headers(state.privacy.redact_sensitive_headers);
            self.service.catalog().set_stream_content_retention(
                state.privacy.retain_request_bodies,
                state.privacy.retain_response_bodies,
            );
        }
        if let (Ok(state), Some(control)) = (&result, &control)
            && updates_connection
        {
            if let Some(prepared) = prepared {
                *self
                    .proxy_certificate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(prepared.certificate);
                control.set_https_decryption_with_certificates(true, prepared.certificates);
            } else if !state.preferences.decrypt_https {
                control.set_https_decryption(false);
                *self
                    .proxy_certificate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
            control.set_outbound_isolation(state.preferences.isolate_outbound_connections);
            control
                .set_process_inspection(state.preferences.process_inspection.clone())
                .map_err(|error| {
                    AppError::new(ErrorCategory::InvalidInput, error.to_string(), false)
                })?;
        }
        if let Ok(state) = &result
            && updates_privacy
            && self.entry_preferences
        {
            self.service.catalog().set_live_entry_limit(
                state
                    .privacy
                    .max_live_entries
                    .and_then(std::num::NonZeroUsize::new),
            );
        }
        if let Ok(state) = &result
            && updates_privacy
            && self.live_parent.is_none()
        {
            self.composer.set_buffer_limit(state.privacy.buffer_limit);
        }
        if let (Ok(state), Some(store)) = (&result, &self.body_store)
            && updates_privacy
        {
            if self.buffer_preferences {
                store
                    .set_buffer_limit(state.privacy.buffer_limit)
                    .map_err(|error| {
                        AppError::new(ErrorCategory::Unavailable, error.to_string(), true)
                    })?;
            }
            store.set_request_body_limit(state.privacy.request_body_limit);
            store.set_privacy(
                state.privacy.retain_request_bodies,
                state.privacy.retain_response_bodies,
                state.privacy.redact_sensitive_headers,
            );
            store.set_mode(
                if state.privacy.retain_response_bodies || state.privacy.retain_request_bodies {
                    RetentionMode::Circular
                } else {
                    RetentionMode::Off
                },
            );
        }
        match &result {
            Ok(_) => self.diagnostics.record(
                DiagnosticLevel::Info,
                "product-state",
                "state-saved",
                "product state saved",
            ),
            Err(error) => self.diagnostics.record(
                DiagnosticLevel::Warning,
                "product-state",
                "state-save-failed",
                &error.message,
            ),
        }
        result
    }

    /// Adds one bounded recent artifact reference if privacy settings allow it.
    pub fn remember_artifact(&self, path: PathBuf, kind: ArtifactKind) {
        self.product_state.remember(path, kind);
    }

    /// Returns a bounded, redacted operational report.
    pub fn diagnostics(&self, runtime: RuntimeDiagnostics) -> DiagnosticsReport {
        let mut report = self
            .diagnostics
            .report(runtime, &self.product_state.snapshot());
        report.unresolved_process_connections = self.status().unresolved_process_connections;
        report
    }

    /// Records one bounded, redacted operational event from a presentation
    /// adapter.
    ///
    /// Presentation layers use this for events that occur outside the
    /// UI-neutral application operations, such as `WebView` failures or native
    /// command dispatch. Messages pass through the same bounds and redaction
    /// policy as application-owned diagnostics.
    pub fn record_diagnostic(
        &self,
        level: DiagnosticLevel,
        component: &str,
        code: &str,
        message: &str,
    ) {
        self.diagnostics.record(level, component, code, message);
    }

    /// Creates an adapter diagnostic callback without retaining application state.
    ///
    /// Host integrations owned by a proxy run can retain this callback without
    /// keeping the application or its session service alive.
    pub fn diagnostic_recorder(
        &self,
        level: DiagnosticLevel,
        component: &str,
        code: &str,
    ) -> impl Fn(&str) + Send + Sync + 'static {
        let diagnostics = self.diagnostics.clone();
        let component = component.to_owned();
        let code = code.to_owned();
        move |message| diagnostics.record(level, &component, &code, message)
    }

    /// Creates a privacy-safe, create-new support bundle.
    ///
    /// # Errors
    /// Returns validation, destination, serialization, or finalization errors.
    pub async fn create_support_bundle(
        &self,
        request: SupportBundleRequest,
    ) -> Result<SupportBundleResult, AppError> {
        let report = self.diagnostics(request.runtime.clone());
        let state = self.product_state.snapshot();
        diagnostics::create_support_bundle(request, report, state).await
    }

    /// Returns the authoritative session service for product use-case modules.
    pub fn session_service(&self) -> &ApplicationSessionService {
        &self.service
    }

    /// Returns the optional product-layer response-body cache.
    pub fn body_store(&self) -> Option<&BodyStore> {
        self.body_store.as_ref()
    }

    /// Returns active native automation and candidate/history counts.
    pub fn automation_status(&self) -> AutomationStatus {
        let mut status = self.automation.status();
        let (generation, count) = self.scripts.activity_hint();
        status.script_generation = Some(generation);
        status.active_scripts = Some(count);
        let assets = self
            .response_assets
            .list()
            .into_iter()
            .map(|asset| (asset.asset_ref(), asset))
            .collect::<std::collections::HashMap<_, _>>();
        for diagnostic in &mut status.diagnostics {
            let response = |id: &str| {
                status
                    .rules
                    .iter()
                    .find(|rule| rule.id == id)
                    .and_then(|rule| rule.request.response_asset.as_ref())
                    .and_then(|reference| assets.get(reference))
            };
            if let (Some(left), Some(right)) = (
                response(&diagnostic.rule_id),
                response(&diagnostic.superseded_by),
            ) {
                diagnostic.duplicate_response = left.status == right.status
                    && left.headers == right.headers
                    && left.sha256 == right.sha256;
            }
        }
        let mut usage = std::collections::BTreeMap::<String, RuleUsage>::new();
        for (id, time) in self
            .service
            .catalog()
            .project_retained(|snapshot| {
                inspector::auto_response_match(snapshot)
                    .map(|matched| (matched.rule_id, snapshot.metadata.started_at))
            })
            .into_iter()
            .flatten()
        {
            let last = u64::try_from(
                time.duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            )
            .unwrap_or(u64::MAX);
            let item = usage.entry(id.clone()).or_insert(RuleUsage {
                rule_id: id,
                matches: 0,
                last_matched_at: 0,
            });
            item.matches += 1;
            item.last_matched_at = item.last_matched_at.max(last);
        }
        status.usage = usage.into_values().collect();
        status
    }

    /// Saves a scoped header-rule edit without changing unrelated automation or pause.
    ///
    /// # Errors
    /// Rejects stale edits, invalid header operations, conflicts and persistence failures.
    pub fn change_header_rule(
        &self,
        generation: u64,
        change: HeaderRuleChange,
    ) -> Result<AutomationStatus, AppError> {
        self.automation.change_header_rule(generation, change)?;
        Ok(self.automation_status())
    }

    /// Saves a scoped standalone literal response edit.
    /// # Errors
    /// Rejects invalid/stale edits and persistence failures atomically.
    pub fn change_response_transform(
        &self,
        generation: u64,
        change: HeaderRuleChange,
    ) -> Result<AutomationStatus, AppError> {
        self.automation
            .change_response_transform(generation, change)?;
        Ok(self.automation_status())
    }
    /// Tests a literal draft without sending traffic or enabling it.
    /// # Errors
    /// Rejects invalid definitions or oversized samples.
    pub fn test_response_transform(
        &self,
        input: &TextTransformTestInput,
    ) -> Result<TextTransformTest, AppError> {
        automation::test_transform(input)
    }

    /// Tests a single draft against supplied headers without network activity.
    ///
    /// # Errors
    /// Rejects invalid rules or samples outside the finite test limits.
    pub fn test_header_rule(
        &self,
        input: &HeaderRuleTestInput,
    ) -> Result<HeaderRuleTest, AppError> {
        automation::test_header_rule(input)
    }

    /// Saves current content, manages named versions or changes live participation atomically.
    ///
    /// # Errors
    /// Rejects stale generations/revisions, invalid definitions, overlaps or persistence failures.
    pub fn change_response_set(
        &self,
        generation: u64,
        change: ResponseSetChange,
    ) -> Result<AutomationStatus, AppError> {
        let _operation = self
            .response_set_operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deleted_owner = if let ResponseSetChange::Delete { id } = &change {
            Some(id.clone())
        } else {
            None
        };
        self.automation.change_response_set(generation, change)?;
        if let Some(id) = deleted_owner {
            self.saved_demos.invalidate_owner(&id);
        }
        Ok(self.automation_status())
    }

    /// Reviews overlaps for an exact current collection before applying it.
    ///
    /// # Errors
    /// Rejects an unavailable set or stale current revision.
    pub fn response_set_overlaps(&self, id: &str, revision: u64) -> Result<Vec<String>, AppError> {
        self.automation.response_set_overlaps(id, revision)
    }

    /// Changes the global autoresponse hook gate, preserving all rule properties.
    ///
    /// # Errors
    /// Rejects stale generations or failed persistence without changing active traffic.
    pub fn set_autoresponses_enabled(
        &self,
        enabled: bool,
        generation: u64,
    ) -> Result<AutomationStatus, AppError> {
        self.automation
            .set_autoresponses_enabled(enabled, generation)?;
        Ok(self.automation_status())
    }

    /// Tests a draft rule against a synthetic request without network traffic.
    ///
    /// # Errors
    /// Rejects invalid URLs, expressions, headers or finite resource bounds.
    pub fn test_autoresponse_match(
        &self,
        input: &AutoResponseTestInput,
    ) -> Result<AutoResponseTestResult, AppError> {
        self.automation.test_match(input)
    }

    /// Validates and compiles native automation without changing traffic.
    ///
    /// # Errors
    /// Returns a bounded schema, syntax, conflict, or limit failure.
    pub fn validate_automation(
        &self,
        document: AutomationRuleSet,
    ) -> Result<AutomationCandidate, AppError> {
        self.automation.validate(document)
    }

    /// Atomically activates a previously validated candidate for new exchanges.
    ///
    /// # Errors
    /// Returns a stale-token or durable persistence failure.
    pub fn activate_automation(&self, candidate_id: &str) -> Result<AutomationStatus, AppError> {
        self.automation.activate(candidate_id)
    }

    /// Returns saved drafts, built/applied revisions, runtime health and candidate/history counts.
    pub fn script_status(&self) -> ScriptStatus {
        self.scripts.status()
    }

    /// Returns source-free script configuration, health and initializer diagnostics.
    /// Consumers must authorize global scope and diagnostic disclosure independently.
    pub fn script_inspection_status(&self) -> ScriptInspectionStatus {
        self.scripts.inspection_status()
    }

    /// Builds a draft and retains its latest successful artifact without changing traffic.
    ///
    /// TypeScript is transpiled without full type checking; JavaScript is validated
    /// without rewriting it. The editing draft is not saved by this operation.
    ///
    /// # Errors
    /// Returns bounded manifest, source, capability, persistence or resource errors.
    pub fn validate_script(&self, draft: ScriptDraft) -> Result<ScriptCandidate, AppError> {
        self.scripts.validate(draft)
    }

    /// Builds only if the script workspace still matches the caller's snapshot.
    ///
    /// Uses the same authoring and persistence contract as [`Self::validate_script`].
    ///
    /// # Errors
    /// Returns stale workspace, manifest, source, capability, persistence or resource errors.
    pub fn validate_script_checked(
        &self,
        draft: ScriptDraft,
        expected_generation: Option<u64>,
    ) -> Result<ScriptCandidate, AppError> {
        self.scripts.validate_checked(draft, expected_generation)
    }

    /// Saves a bounded script draft without compiling or activating it.
    ///
    /// # Errors
    /// Returns a shape, resource, or crash-safe persistence error.
    pub fn save_script(&self, draft: ScriptDraft) -> Result<ScriptStatus, AppError> {
        self.scripts.save(draft)
    }

    /// Saves a draft only if no other script workspace change has intervened.
    ///
    /// # Errors
    /// Returns a stale workspace, shape, resource, or persistence error.
    pub fn save_script_checked(
        &self,
        draft: ScriptDraft,
        expected_generation: Option<u64>,
    ) -> Result<ScriptStatus, AppError> {
        self.scripts.save_checked(draft, expected_generation)
    }

    /// Executes one synthetic invocation in a fresh production sandbox.
    ///
    /// # Errors
    /// Returns candidate, sandbox, runtime, or action errors without activation.
    pub async fn test_script(
        &self,
        candidate_id: &str,
        invocation: ScriptInvocation,
    ) -> Result<ScriptResult, AppError> {
        self.scripts.test(candidate_id, invocation).await
    }

    /// Returns bundled script guidance, including the installed API revision.
    pub fn script_help(&self) -> serde_json::Value {
        transmog_script::help()
    }

    /// Runs a finite decoded exchange through the production script adapter in a fresh host.
    /// # Errors
    /// Rejects invalid candidates, unavailable hosts and malformed fixtures.
    pub async fn test_script_scenario(
        &self,
        candidate_id: &str,
        scenario: transmog_script::ScriptScenario,
    ) -> Result<transmog_script::ScriptScenarioResult, AppError> {
        self.scripts.test_scenario(candidate_id, scenario).await
    }

    /// Returns the exact versioned TypeScript API declarations bundled in Rust.
    pub fn script_declarations(&self) -> &'static str {
        transmog_script::typescript_declarations()
    }

    /// Starts a sandboxed host, saves the editing baseline and atomically applies a built artifact.
    ///
    /// # Errors
    /// Returns a stale candidate, sandbox startup, or persistence failure.
    pub fn activate_script(&self, candidate_id: &str) -> Result<ScriptStatus, AppError> {
        self.scripts.activate(candidate_id)
    }

    /// Pauses one active script for new exchanges, retaining its exact artifact for resumption.
    ///
    /// # Errors
    /// Returns a persistence error without changing the active snapshot.
    pub fn disable_script(&self, script_id: &str) -> Result<ScriptStatus, AppError> {
        self.scripts.disable(script_id)
    }

    /// Resumes the last applied JavaScript without rebuilding the editable draft.
    ///
    /// # Errors
    /// Returns a stale generation, missing artifact, sandbox or persistence error.
    pub fn resume_script(
        &self,
        script_id: &str,
        expected_generation: u64,
    ) -> Result<ScriptStatus, AppError> {
        self.scripts.resume(script_id, expected_generation)
    }

    /// Returns lightweight availability for applied script sandboxes.
    pub fn script_runtime_status(&self) -> Vec<ScriptRuntimeStatus> {
        self.scripts.runtime_status()
    }

    /// Reads a bounded source preview from the immutable ephemeral execution cache.
    /// This never resolves a path, fetches a URL, or substitutes a current draft.
    /// # Errors
    /// Returns unavailable when the exact artifact/source/position is no longer retained.
    pub fn script_source(
        &self,
        artifact: &str,
        source: &str,
        line: u32,
        column: u32,
    ) -> Result<ScriptSourcePage, AppError> {
        transmog_script::diagnostic_sources::read(artifact, source, line, column).ok_or_else(||
            AppError::new(ErrorCategory::Unavailable, "The exact source snapshot or position is unavailable. Generated locations remain in the call stack.", false))
    }

    /// Retries an applied artifact while preserving all authored drafts.
    ///
    /// # Errors
    /// Returns stale generation, sandbox startup, or artifact validation errors.
    pub fn retry_script(
        &self,
        script_id: &str,
        expected_generation: u64,
    ) -> Result<ScriptStatus, AppError> {
        self.scripts.retry(script_id, expected_generation)
    }

    /// Lists durable immutable response assets.
    pub fn response_assets(&self) -> Vec<ResponseAsset> {
        self.response_assets.list()
    }

    /// Returns complete retained response headers for local rule authoring.
    ///
    /// # Errors
    /// Rejects missing response heads or unavailable retention.
    pub fn autoresponse_source_headers(
        &self,
        id: &str,
    ) -> Result<transmog_core::HeaderBlock, AppError> {
        let exchange = response_assets::parse_exchange_id(id)?;
        self.body_store.as_ref()
            .and_then(|store| store.response_head(exchange, transmog_core::observe::ExchangeBoundary::ClientResponse))
            .map(|head| head.headers)
            .ok_or_else(|| AppError::new(ErrorCategory::Unavailable, "Original response headers are unavailable. Choose another response in Traffic.", false))
    }

    /// Inspects saved response text independently of its original traffic source.
    ///
    /// # Errors
    /// Rejects unavailable revisions, bytes or content decoding failures.
    pub async fn inspect_response_asset(
        &self,
        reference: &str,
    ) -> Result<ResponseAssetInspection, AppError> {
        self.response_assets.inspect(reference).await
    }

    /// Creates a new immutable saved response revision.
    ///
    /// # Errors
    /// Rejects invalid headers, bodies, revisions or persistence failures.
    pub async fn edit_response_asset(
        &self,
        input: ResponseAssetEdit,
    ) -> Result<ResponseAsset, AppError> {
        self.response_assets.edit(input).await
    }

    /// Creates a bounded authored response asset.
    ///
    /// # Errors
    /// Returns validation, collision, quota, or persistence errors.
    pub fn create_response_asset(
        &self,
        input: AuthoredResponseAsset,
    ) -> Result<ResponseAsset, AppError> {
        self.response_assets.create_authored(input)
    }

    /// Imports a potentially large response asset without buffering it fully.
    ///
    /// # Errors
    /// Returns validation, source, quota, collision, or persistence errors.
    pub fn import_response_asset(
        &self,
        input: ImportResponseAsset,
    ) -> Result<ResponseAsset, AppError> {
        self.response_assets.import_file(input)
    }

    /// Checks a selected response file without reading its entire body.
    ///
    /// # Errors
    /// Rejects missing, unreadable or oversized files.
    pub fn response_body_file_info(
        &self,
        path: &std::path::Path,
        reference: Option<&str>,
    ) -> Result<ResponseBodyFileInfo, AppError> {
        self.response_assets.body_file_info(path, reference)
    }

    /// Copies a complete retained response boundary into durable asset storage.
    ///
    /// # Errors
    /// Incomplete, truncated, lossy, evicted, disabled, invalid, or unavailable
    /// bodies are rejected.
    pub async fn create_response_asset_from_session(
        &self,
        input: SessionResponseAsset,
    ) -> Result<ResponseAsset, AppError> {
        let body_store = self.body_store.as_ref().ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "response body retention is not configured",
                false,
            )
        })?;
        let exchange_id = response_assets::parse_exchange_id(&input.exchange_id)?;
        let boundary = response_assets::parse_response_boundary(&input.boundary)?;
        let metadata = body_store
            .metadata(exchange_id)
            .into_iter()
            .find(|candidate| candidate.boundary == input.boundary)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "client-visible response body metadata is unavailable",
                    false,
                )
            })?;
        let mut head = body_store
            .response_head(exchange_id, boundary)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "client-visible response headers are unavailable",
                    false,
                )
            })?;
        let encoded_body_override = if let Some(decoded) = input.decoded_body.clone() {
            if decoded.len() > body_store::MAX_BODY_READ_BYTES {
                return Err(AppError::new(
                    ErrorCategory::Limit,
                    "edited decoded response exceeds the sixteen MiB limit",
                    false,
                ));
            }
            if input.preserve_content_encoding {
                let encoded = inspector::encode_content(&metadata.content_codings, decoded).await?;
                response_assets::set_content_encoding(
                    &mut head.headers,
                    &metadata.content_codings,
                )?;
                Some(encoded)
            } else {
                head.headers.remove_all("content-encoding");
                Some(decoded)
            }
        } else {
            None
        };
        self.response_assets
            .create_from_session(
                body_store,
                input,
                head.status,
                &head.headers,
                metadata.media_type,
                encoded_body_override,
            )
            .await
    }

    /// Returns a bounded point-in-time lifecycle read model.
    pub fn status(&self) -> AppStatus {
        let pending = self.service.has_pending_host_restore();
        let (service_status, uses_host) = self.service.status_with_host_integration();
        let (lifecycle, listener, summary) = match service_status {
            ServiceStatus::Stopped => (AppLifecycle::Stopped, None, "Proxy stopped".to_owned()),
            ServiceStatus::Running { local_addr } => (
                AppLifecycle::Running,
                Some(local_addr.to_string()),
                "Proxy listening".to_owned(),
            ),
            ServiceStatus::Draining { local_addr } => {
                let progress = if uses_host == Some(true) {
                    "Proxy routing off"
                } else {
                    "Finishing requests"
                };
                let summary = self.service.proxy_control().map_or_else(
                    || progress.to_owned(),
                    |control| {
                        let activity = control.activity();
                        format!(
                            "{progress} · {} requests · {} WebSockets open · {} other connections",
                            activity.requests,
                            activity.websockets,
                            activity.transports.saturating_sub(activity.websockets)
                        )
                    },
                );
                (
                    AppLifecycle::Draining,
                    Some(local_addr.to_string()),
                    summary,
                )
            }
            ServiceStatus::Stopping { local_addr } => (
                AppLifecycle::Stopping,
                Some(local_addr.to_string()),
                "Proxy stopping".to_owned(),
            ),
            ServiceStatus::Failed {
                local_addr,
                message,
            } => (
                AppLifecycle::Failed,
                local_addr.map(|address| address.to_string()),
                message.chars().take(256).collect(),
            ),
        };
        let control = self.service.proxy_control();
        AppStatus {
            lifecycle,
            listener,
            routing_mode: uses_host.map(|uses_host| {
                if uses_host {
                    ProxyRoutingMode::System
                } else {
                    ProxyRoutingMode::Manual
                }
            }),
            summary,
            host_restore_pending: pending,
            process_inspection: control.as_ref().map_or_else(
                || self.product_state.snapshot().preferences.process_inspection,
                transmog_runtime::ProxyControl::process_inspection,
            ),
            https_decryption: control
                .as_ref()
                .map(transmog_runtime::ProxyControl::https_decryption),
            unresolved_process_connections: control.as_ref().map_or(
                0,
                transmog_runtime::ProxyControl::unresolved_process_connections,
            ),
        }
    }

    /// Stops unfinished work immediately when closing, seals explicit recordings,
    /// and restores any active host transaction.
    ///
    /// # Errors
    ///
    /// Returns a retryable safe error when drain or restoration fails.
    pub async fn shutdown(&self) -> Result<(), AppError> {
        self.cancel_composer_requests();
        self.breakpoints.disable().await;
        self.stop_proxy_immediately().await
    }

    /// Stops the listener and recording immediately, keeping the saved breakpoint controller.
    ///
    /// # Errors
    /// Returns a retryable safe error when sealing or host restoration fails.
    pub async fn stop_proxy_now(&self) -> Result<(), AppError> {
        self.cancel_composer_requests();
        self.breakpoints.disable_unless_live_rules().await;
        self.stop_proxy_immediately().await
    }

    async fn stop_proxy_immediately(&self) -> Result<(), AppError> {
        let result = self.service.stop_now().await.map_err(AppError::from);
        self.diagnostics.record(
            if result.is_ok() {
                DiagnosticLevel::Info
            } else {
                DiagnosticLevel::Error
            },
            "lifecycle",
            if result.is_ok() {
                "shutdown-complete"
            } else {
                "shutdown-failed"
            },
            result
                .as_ref()
                .err()
                .map_or("proxy shutdown complete", |error| error.message.as_str()),
        );
        result
    }

    /// Turns proxy routing off before draining existing work without a deadline.
    ///
    /// # Errors
    /// Returns host restoration failures while keeping admitted work usable.
    pub async fn stop_proxy(&self) -> Result<AppStatus, AppError> {
        self.service.begin_drain().await.map_err(AppError::from)?;
        Ok(self.status())
    }

    /// Resumes an existing pending drain without creating a second listener.
    ///
    /// # Errors
    /// Returns exact host configuration recovery/application failures.
    pub async fn resume_proxy(&self) -> Result<AppStatus, AppError> {
        self.service.resume_drain().await.map_err(AppError::from)?;
        Ok(self.status())
    }

    /// Binds and starts the product proxy using validated local CA material.
    ///
    /// The optional host adapter is caller-owned so this crate remains
    /// operating-system independent.
    ///
    /// # Errors
    /// Returns a bounded validation, bind, lifecycle, or host failure.
    pub async fn start_proxy(
        &self,
        request: ProxyStartRequest,
        host: Option<Arc<dyn HostIntegration>>,
    ) -> Result<AppStatus, AppError> {
        self.start_proxy_with_https_mode(request, host, None, None)
            .await
    }

    /// Checks the expected SHA-256 fingerprint against the CA loaded by a new decrypting listener.
    /// A draining listener resumes with its existing certificate.
    ///
    /// # Errors
    /// Returns a certificate identity mismatch or any [`Self::start_proxy`] error.
    pub async fn start_proxy_with_expected_ca(
        &self,
        request: ProxyStartRequest,
        host: Option<Arc<dyn HostIntegration>>,
        expected_ca: &str,
    ) -> Result<AppStatus, AppError> {
        self.start_proxy_with_https_mode(request, host, None, Some(expected_ca))
            .await
    }

    /// Persists the explicit certificate-free choice and starts a new opaque HTTPS run.
    ///
    /// # Errors
    /// Returns persistence or startup errors, and rejects an already owned run.
    pub async fn start_https_tunnels(
        &self,
        request: ProxyStartRequest,
        host: Option<Arc<dyn HostIntegration>>,
    ) -> Result<AppStatus, AppError> {
        self.start_proxy_with_https_mode(request, host, Some(false), None)
            .await
    }

    async fn start_proxy_with_https_mode(
        &self,
        request: ProxyStartRequest,
        host: Option<Arc<dyn HostIntegration>>,
        https_mode: Option<bool>,
        expected_ca: Option<&str>,
    ) -> Result<AppStatus, AppError> {
        let _profile_operation = self.network_profile_operation.lock().await;
        if https_mode.is_some()
            && !matches!(
                self.service.status(),
                ServiceStatus::Stopped | ServiceStatus::Failed { .. }
            )
        {
            return Err(AppError::new(
                ErrorCategory::Conflict,
                "Wait for the current proxy run to finish before starting with HTTPS tunnels.",
                true,
            ));
        }
        if https_mode.is_none() && self.service.resume_drain().await.map_err(AppError::from)? {
            return Ok(self.status());
        }
        let (_settings_start, preferences) = {
            let _operation = self
                .product_settings_operation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut state = self.product_state();
            if let Some(decrypt) = https_mode {
                state.preferences.decrypt_https = decrypt;
                state = self.product_state.save(state)?;
            }
            self.product_settings_starting
                .store(true, std::sync::atomic::Ordering::Release);
            (
                ProductSettingsStartGuard(Arc::clone(&self.product_settings_starting)),
                state.preferences,
            )
        };
        let certificate_settings = ProxyCertificateSettings {
            request: request.clone(),
            host_integration: host.is_some(),
        };
        let result = lifecycle::start_proxy(
            lifecycle::ProxyStartResources {
                upstream_trust: self.upstream_trust.clone(),
                client_certificate_resolver: self.client_certificates.as_ref().map(|manager| {
                    manager.resolver()
                        as Arc<
                            dyn transmog_tls::client_authentication::ClientAuthenticationResolver,
                        >
                }),
                service: &self.service,
                runtime_ids: Arc::clone(&self.runtime_ids),
                runtime_limits: self.runtime_limits.clone(),
                automation: self.automation.clone(),
                scripts: self.scripts.clone(),
                preferences,
            },
            request,
            host,
            expected_ca,
        )
        .await;
        self.diagnostics.record(
            if result.is_ok() {
                DiagnosticLevel::Info
            } else {
                DiagnosticLevel::Error
            },
            "lifecycle",
            if result.is_ok() {
                "proxy-started"
            } else {
                "proxy-start-failed"
            },
            result
                .as_ref()
                .err()
                .map_or("proxy listener started", |error| error.message.as_str()),
        );
        *self
            .proxy_certificate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = result?;
        *self
            .proxy_certificate_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(certificate_settings);
        Ok(self.status())
    }

    /// Retries an exact host restore retained after a failed stop.
    ///
    /// # Errors
    /// Returns a retryable bounded restoration failure.
    pub async fn retry_host_restore(&self) -> Result<AppStatus, AppError> {
        self.service
            .retry_host_restore()
            .await
            .map_err(AppError::from)?;
        Ok(self.status())
    }

    /// Creates a new application-owned interception CA without overwriting files.
    ///
    /// # Errors
    /// Returns a validation, destination, generation, or durable-write failure.
    pub async fn create_ca(&self, request: CaCreateRequest) -> Result<CaIdentity, AppError> {
        lifecycle::create_ca(request).await
    }

    /// Queries one bounded authoritative page of live sessions.
    ///
    /// # Errors
    /// Returns invalid filters, page sizes, cursors, or token-generation failures.
    pub fn query_sessions(&self, query: SessionQueryInput) -> Result<SessionPage, AppError> {
        let matching = incidents::restrict(
            self,
            query.incident_window.as_ref(),
            self.searches.resolve(query.search_result_id.as_deref())?,
        )?;
        let matching = self.restrict_classifications(&query, matching)?;
        sessions::query_sessions_with_traces(
            &self.service,
            &self.cursors,
            query,
            &self.traces,
            matching.as_deref(),
        )
    }

    /// Returns every entry matching the current filters and search snapshot.
    ///
    /// # Errors
    /// Returns invalid filters or an expired search handle.
    pub fn matching_traffic_ids(&self, query: &SessionQueryInput) -> Result<Vec<String>, AppError> {
        let matching = incidents::restrict(
            self,
            query.incident_window.as_ref(),
            self.searches.resolve(query.search_result_id.as_deref())?,
        )?;
        let matching = self.restrict_classifications(query, matching)?;
        sessions::matching_ids(&self.service, query, &self.traces, matching.as_deref())
    }

    /// Counts contextual metadata options across all retained traffic, excluding the edited dimension.
    ///
    /// # Errors
    /// Returns invalid filters, facet bounds or expired content-search evidence.
    pub fn traffic_facets(
        &self,
        request: &TrafficFacetInput,
    ) -> Result<TrafficFacetPage, AppError> {
        let query = sessions::unrestricted_query(request);
        let matching = incidents::restrict(
            self,
            query.incident_window.as_ref(),
            self.searches.resolve(query.search_result_id.as_deref())?,
        )?;
        let matching = self.restrict_classifications(&query, matching)?;
        sessions::facet_counts(&self.service, request, &self.traces, matching.as_deref())
    }

    /// Creates an ordered traffic view without transferring offscreen row metadata.
    ///
    /// # Errors
    /// Returns invalid filters, an expired search or too many unreleased views.
    pub fn query_traffic_view(&self, query: &SessionQueryInput) -> Result<TrafficView, AppError> {
        let matching = incidents::restrict(
            self,
            query.incident_window.as_ref(),
            self.searches.resolve(query.search_result_id.as_deref())?,
        )?;
        let matching = self.restrict_classifications(query, matching)?;
        sessions::traffic_view(
            &self.service,
            &self.traffic_views,
            query,
            &self.traces,
            matching.as_deref(),
        )
    }

    /// Reads the next desktop page of IDs from the same ordering snapshot.
    ///
    /// # Errors
    /// Returns an error if the view has expired.
    pub fn traffic_view_ids(&self, view_id: &str, offset: usize) -> Result<Vec<String>, AppError> {
        sessions::traffic_ids(&self.traffic_views, view_id, offset)
    }

    /// Reads current metadata for a bounded window in a previously ordered view.
    ///
    /// # Errors
    /// Returns an expired view or an invalid window size.
    pub fn traffic_view_rows(
        &self,
        view_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<SessionSummary>, AppError> {
        sessions::traffic_rows(
            &self.service,
            &self.traffic_views,
            view_id,
            offset,
            limit,
            &self.traces,
        )
    }

    /// Releases an unused window-local traffic ordering snapshot.
    pub fn release_traffic_view(&self, view_id: &str) {
        self.traffic_views
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release(view_id);
    }

    /// Reads at most 200 explicit retained metadata rows, preserving supplied order.
    /// # Errors
    /// Returns invalid identities or a bounded-input failure. Evicted rows are omitted.
    pub fn session_summaries(&self, ids: &[String]) -> Result<Vec<SessionSummary>, AppError> {
        if ids.len() > 200 {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "Read at most 200 metadata rows",
                false,
            ));
        }
        let capturing = matches!(self.capture_status(), CaptureReadModel::Active { .. });
        let now = std::time::SystemTime::now();
        let mut rows = Vec::new();
        for id in ids {
            let exchange = transmog_core::intercept::ExchangeId(inspector::parse_session_id(id)?);
            if let Some(snapshot) = self.service.catalog().get(exchange) {
                rows.push(sessions::summarize_with_trace(
                    &snapshot,
                    now,
                    capturing,
                    &self.traces,
                ));
            }
        }
        Ok(rows)
    }

    /// Searches an explicit snapshot without changing the human's search or selections.
    /// Header values excluded by the predicate never participate in matching.
    /// # Errors
    /// Returns invalid search inputs, cancellation or bounded decoding failures.
    pub async fn search_traffic_scoped(
        &self,
        request: TrafficSearchRequest,
        ids: Vec<String>,
        omit_header: fn(&str) -> bool,
    ) -> Result<TrafficSearchResult, AppError> {
        search::search_scoped(
            request,
            ids,
            self.service.clone(),
            self.body_store.clone(),
            omit_header,
        )
        .await
    }

    /// Reads complete text request-head fields without reading body content.
    /// # Errors
    /// Returns an unavailable boundary, an evicted entry, an unsupported replay
    /// target, or non-text header bytes.
    pub fn captured_request_head(
        &self,
        id: &str,
        boundary: &str,
    ) -> Result<(ComposerRequest, Vec<String>), AppError> {
        self.captured_request_head_impl(id, boundary, false)
    }

    /// Reads text headers for replaying the complete retained request body.
    /// Uses the saved representation for archived transfer compression.
    /// # Errors
    /// Returns the same selection and text errors as [`Self::captured_request_head`].
    pub fn captured_request_replay_head(
        &self,
        id: &str,
        boundary: &str,
    ) -> Result<(ComposerRequest, Vec<String>), AppError> {
        self.captured_request_head_impl(id, boundary, true)
    }

    fn captured_request_head_impl(
        &self,
        id: &str,
        boundary: &str,
        include_captured_body: bool,
    ) -> Result<(ComposerRequest, Vec<String>), AppError> {
        let snapshot = if let Some(response) = self.composer.response(id) {
            response.snapshot.clone()
        } else {
            self.service
                .catalog()
                .get(transmog_core::intercept::ExchangeId(
                    inspector::parse_session_id(id)?,
                ))
                .ok_or_else(|| {
                    AppError::new(
                        ErrorCategory::Unavailable,
                        "Request is no longer retained",
                        false,
                    )
                })?
        };
        let head = snapshot
            .request_heads
            .iter()
            .find(|head| inspector::boundary(head.boundary) == boundary)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "Request boundary is unavailable",
                    false,
                )
            })?;
        request_actions::validate_http_replay(&snapshot, &head.head)?;
        request_actions::validate_replay_target(&head.head)?;
        let mut projected = None;
        if include_captured_body
            && let Some(store) = &self.body_store
            && let Some(body) = store
                .metadata(snapshot.exchange_id)
                .into_iter()
                .find(|body| {
                    body.boundary == boundary && body.availability == BodyAvailability::Complete
                })
        {
            request_actions::validate_replay_codings(&head.head.headers, &body.content_codings)?;
            if snapshot.imported
                && transmog_saz::retained_transfer_codings(&head.head.headers, true).is_some()
            {
                projected = request_actions::label_retained_codings(
                    &head.head.headers,
                    &body.content_codings,
                )?;
            }
        }
        let mut omitted_headers = Vec::new();
        let headers = projected
            .as_ref()
            .unwrap_or(&head.head.headers)
            .iter()
            .filter(|field| {
                if field.is_redacted() {
                    omitted_headers.push(String::from_utf8_lossy(field.name()).into_owned());
                    false
                } else {
                    true
                }
            })
            .map(|field| {
                let text = |bytes: &[u8]| {
                    std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| {
                        AppError::new(
                            ErrorCategory::InvalidInput,
                            "A captured header cannot be represented as text",
                            false,
                        )
                    })
                };
                Ok(ComposerHeader {
                    name: text(field.name())?,
                    value: text(field.value())?,
                })
            })
            .collect::<Result<Vec<_>, AppError>>()?;
        Ok((
            ComposerRequest {
                method: head.head.method.clone(),
                url: self.copy_message_url(id, boundary)?,
                headers,
                body: String::new(),
                body_source: None,
                source_entry_id: Some(id.into()),
                body_is_hex: false,
                acknowledge_non_idempotent: false,
                acknowledge_credentials: false,
            },
            omitted_headers,
        ))
    }

    /// Reads compact timing metadata for a bounded window of a filtered traffic view.
    ///
    /// # Errors
    /// Returns an expired view or a limit outside 1 through 2048.
    pub fn traffic_timeline_rows(
        &self,
        view_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<TrafficTimelineRow>, AppError> {
        sessions::traffic_timeline_rows(
            &self.service,
            &self.traffic_views,
            view_id,
            offset,
            limit,
            &self.traces,
        )
    }

    /// Searches captured evidence without changing traffic or selections.
    ///
    /// # Errors
    /// Returns invalid expressions, bounded search failures or cancellation.
    pub async fn search_traffic(
        &self,
        request: TrafficSearchRequest,
        progress: Arc<dyn Fn(TrafficSearchProgress) + Send + Sync>,
    ) -> Result<TrafficSearchResult, AppError> {
        self.searches
            .search(
                request,
                self.service.clone(),
                self.body_store.clone(),
                self.traces.clone(),
                progress,
            )
            .await
    }

    /// Returns bounded highlighted original-text locations for one saved result.
    ///
    /// # Errors
    /// Returns expired search, missing entry, invalid identity or decoder failures.
    pub async fn traffic_search_entry(
        &self,
        search_id: &str,
        id: &str,
    ) -> Result<TrafficSearchEntry, AppError> {
        self.traffic_search_entry_page(search_id, id, 0).await
    }

    /// Read the next page of highlighted occurrences in a saved search.
    ///
    /// # Errors
    /// Returns an error if the search or source is no longer available.
    pub async fn traffic_search_entry_page(
        &self,
        search_id: &str,
        id: &str,
        offset: usize,
    ) -> Result<TrafficSearchEntry, AppError> {
        self.searches
            .entry(
                search_id,
                id,
                offset,
                self.service.clone(),
                self.body_store.clone(),
                self.traces.clone(),
            )
            .await
    }

    /// Cancels one window's current search without publishing partial results.
    pub fn cancel_traffic_search(&self, operation_id: &str) {
        self.searches.cancel(operation_id);
    }

    /// Removes selected rows from Traffic, retaining bounded Undo evidence.
    ///
    /// # Errors
    /// Rejects malformed identifiers before changing the view.
    pub async fn remove_traffic_entries(
        &self,
        ids: &[String],
        restore: bool,
    ) -> Result<Vec<String>, AppError> {
        Ok(self.change_traffic_removal(ids, restore, None).await?.ids)
    }

    /// Undoes a Traffic removal and reports which browser logs regained original-event access.
    ///
    /// # Errors
    /// Rejects malformed entry IDs before changing the view.
    pub async fn undo_traffic_removal(
        &self,
        ids: &[String],
    ) -> Result<TrafficRemovalResult, AppError> {
        self.change_traffic_removal(ids, true, None).await
    }

    /// Reapplies Clear to the entries restored by its Undo.
    ///
    /// # Errors
    /// Rejects malformed entry IDs before changing the view.
    pub async fn redo_traffic_clear(
        &self,
        ids: &[String],
        timed: bool,
    ) -> Result<Vec<String>, AppError> {
        Ok(self.redo_traffic_clear_with_sources(ids, timed).await?.ids)
    }

    /// Reapplies Clear and reports the browser logs whose original events became unavailable.
    ///
    /// # Errors
    /// Rejects malformed entry IDs before changing the view.
    pub async fn redo_traffic_clear_with_sources(
        &self,
        ids: &[String],
        timed: bool,
    ) -> Result<TrafficRemovalResult, AppError> {
        self.change_traffic_removal(ids, false, Some(timed)).await
    }

    async fn change_traffic_removal(
        &self,
        ids: &[String],
        restore: bool,
        redo_clear: Option<bool>,
    ) -> Result<TrafficRemovalResult, AppError> {
        let ids = ids
            .iter()
            .map(|id| response_assets::parse_exchange_id(id))
            .collect::<Result<Vec<_>, _>>()?;
        let mut suspended_netlogs = Vec::new();
        let mut restored_netlogs = Vec::new();
        let mut undo_expires_at = None;
        let changed = if restore {
            let _publication = self.traces.lock_publication();
            let restored = self.service.catalog().restore_dismissed(&ids);
            restored_netlogs = self.traces.restore_netlog_access(&restored);
            let _ = traffic_clear::update_undo_expirations(self, None);
            restored
        } else {
            let terminated = self.terminate_websockets_for_removal(&ids).await;
            let _publication = redo_clear.map(|_| self.traces.lock_publication());
            let catalog = self.service.catalog();
            let (removed, version) = catalog.dismiss_with_version(&ids, &terminated);
            if let Some(timed) = redo_clear.filter(|_| !removed.is_empty()) {
                suspended_netlogs = self.traces.suspend_redone_netlog_access(&removed, |id| {
                    response_assets::parse_exchange_id(id)
                        .is_ok_and(|id| catalog.with_heads(id, |_| ()).is_some())
                });
                if timed {
                    undo_expires_at = traffic_clear::update_undo_expirations(
                        self,
                        version.map(|version| (version, traffic_clear::UNDO_DURATION)),
                    );
                }
            }
            removed
        };
        Ok(TrafficRemovalResult {
            ids: changed.iter().map(|id| format!("{:032x}", id.0)).collect(),
            suspended_netlogs,
            restored_netlogs,
            undo_expires_at,
        })
    }

    /// Clears all traffic, expiring Undo for large retained data sets.
    ///
    /// # Errors
    /// Returns a body-store failure while releasing discarded data.
    pub async fn clear_traffic(&self) -> Result<TrafficClearResult, AppError> {
        self.clear_traffic_replacing_undo(&[]).await
    }

    /// Clears Traffic and releases entries from superseded Undo actions.
    ///
    /// # Errors
    /// Returns an invalid entry ID or a body-store failure while releasing data.
    pub async fn clear_traffic_replacing_undo(
        &self,
        superseded: &[String],
    ) -> Result<TrafficClearResult, AppError> {
        let superseded = superseded
            .iter()
            .map(|id| response_assets::parse_exchange_id(id))
            .collect::<Result<Vec<_>, _>>()?;
        let terminated = self
            .terminate_websockets_for_removal(&self.service.catalog().retained_ids())
            .await;
        let application = self.clone();
        tokio::task::spawn_blocking(move || {
            traffic_clear::clear(&application, &terminated, &superseded)
        })
        .await
        .map_err(|_| AppError::new(ErrorCategory::Internal, "Traffic clear worker failed", true))?
    }

    /// Releases this window's transient evidence after its proxy is stopped.
    ///
    /// # Errors
    /// Returns a cache-worker failure while deleting owned body data.
    pub fn discard_traffic(&self) -> Result<(), AppError> {
        self.traffic_views
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let _publication = self.traces.lock_publication();
        self.traces.cancel_pending_imports();
        let ids = self.service.catalog().discard_all();
        self.searches.discard();
        let _ = traffic_clear::update_undo_expirations(self, None);
        self.traces.suspend_netlog_access();
        self.traces.clear_requestless_netlogs();
        self.traces.forget_entries(&ids);
        if let Some(store) = &self.body_store {
            store.forget_entries(&ids).map_err(|_| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "Traffic cache could not be released",
                    true,
                )
            })?;
        }
        Ok(())
    }

    /// Removes all unselected entries across the whole workspace, with Undo.
    ///
    /// # Errors
    /// Rejects malformed selections before changing the catalog.
    pub async fn remove_unselected_traffic_entries(
        &self,
        ids: &[String],
    ) -> Result<Vec<String>, AppError> {
        let selected = ids
            .iter()
            .map(|id| response_assets::parse_exchange_id(id))
            .collect::<Result<std::collections::HashSet<_>, _>>()?;
        let ids = self
            .service
            .catalog()
            .retained_ids()
            .into_iter()
            .filter(|id| !selected.contains(id))
            .collect::<Vec<_>>();
        let terminated = self.terminate_websockets_for_removal(&ids).await;
        Ok(self
            .service
            .catalog()
            .dismiss(&ids, &terminated)
            .iter()
            .map(|id| format!("{:032x}", id.0))
            .collect())
    }

    async fn terminate_websockets_for_removal(
        &self,
        ids: &[transmog_core::intercept::ExchangeId],
    ) -> Vec<transmog_core::intercept::ExchangeId> {
        if !self.product_state().privacy.terminate_websockets_on_clear {
            return Vec::new();
        }
        let Some(control) = self.service.proxy_control() else {
            return Vec::new();
        };
        control.terminate_websockets(ids).await
    }

    /// Cancels live requests or streams without removing their inspection evidence.
    /// # Errors
    /// Rejects invalid identities or an empty selection.
    pub async fn cancel_requests(&self, ids: &[String]) -> Result<Vec<String>, AppError> {
        if ids.is_empty() {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "Select at least one active request to cancel.",
                false,
            ));
        }
        let ids = ids
            .iter()
            .map(|id| response_assets::parse_exchange_id(id))
            .collect::<Result<Vec<_>, _>>()?;
        let Some(control) = self.service.proxy_control() else {
            return Ok(Vec::new());
        };
        // Imported and terminal evidence never controls a current connection.
        let active = ids
            .into_iter()
            .filter(|id| {
                self.service
                    .catalog()
                    .get(*id)
                    .is_some_and(|entry| !entry.imported && entry.state() == "active")
            })
            .collect::<Vec<_>>();
        Ok(control
            .cancel_requests(&active)
            .await
            .into_iter()
            .map(|id| format!("{:032x}", id.0))
            .collect())
    }

    /// Opens a bounded hint-only subscription for presentation refreshes.
    ///
    /// # Errors
    /// Returns a finite subscriber-limit failure.
    pub fn subscribe_session_updates(&self) -> Result<SessionUpdateSubscription, AppError> {
        sessions::subscribe(&self.service)
    }

    /// Returns one bounded, display-safe session inspector read model.
    ///
    /// # Errors
    /// Returns an invalid identifier, unavailable/evicted session, or body
    /// metadata synchronization error.
    pub fn session_detail(&self, id: &str) -> Result<SessionDetail, AppError> {
        if let Some(response) = self.composer.response(id) {
            return response.detail();
        }
        let mut detail = inspector::session_detail(&self.service, self.body_store.as_ref(), id)?;
        if let Some(entry) = self.traces.entry(id) {
            let native = entry.raw_headers.is_none();
            detail.trace_id = Some(entry.trace_id);
            detail.original_id = Some(entry.original_id);
            if let Some(number) = entry.original_number {
                detail.original_request_number = Some(number.value);
                detail.original_request_number_provenance = Some(number.provenance);
            }
            detail.saved_evidence = entry.timings;
            if let Some(source) = entry.saz_source {
                detail.saz_blind_connect = source.blind_connect;
                if !source.metrics_only {
                    detail.saz_pipe_reuse = Some(
                        [
                            ("client", source.client_pipe_reused),
                            ("upstream", source.server_pipe_reused),
                        ]
                        .into_iter()
                        .filter_map(|(leg, value)| Some((leg.to_owned(), value?)))
                        .collect(),
                    );
                }
                for (name, value) in source.metrics {
                    detail.saved_evidence.entry(name).or_insert(value);
                }
            }
            detail.append_recorded_diagnostics(entry.diagnostics);
            if !entry.protocol_known || native {
                for head in detail
                    .requests
                    .iter_mut()
                    .chain(detail.responses.iter_mut())
                {
                    if !detail
                        .performance
                        .protocols
                        .iter()
                        .any(|item| item.boundary == head.boundary)
                    {
                        head.protocol = "Unavailable".into();
                    }
                }
            }
        }
        Ok(detail)
    }

    /// Produces clipboard text without starting a process or sending traffic.
    ///
    /// # Errors
    /// Returns invalid selection, non-text header or unavailable body errors.
    pub fn request_command(
        &self,
        id: &str,
        format: RequestCommandFormat,
    ) -> Result<RequestCommand, AppError> {
        let mut command =
            request_actions::command(&self.service, self.body_store.as_ref(), id, format)?;
        if self
            .traces
            .entry(id)
            .is_some_and(|entry| !entry.protocol_known)
            && !command
                .notices
                .iter()
                .any(|notice| notice == request_actions::UNKNOWN_PROTOCOL_NOTICE)
        {
            command.notices.push(
                "The HTTP version was not recorded in this trace; the command uses HTTP/1.1."
                    .into(),
            );
        }
        Ok(command)
    }

    /// Reads a bounded page with measurements from the complete header block.
    ///
    /// # Errors
    /// Returns an invalid selection or unavailable message stage.
    pub fn inspect_headers(
        &self,
        id: &str,
        boundary: &str,
        offset: usize,
        largest_first: bool,
    ) -> Result<inspector::HeaderPage, AppError> {
        if let Some(response) = self.composer.response(id) {
            return inspector::header_page_from_snapshot(
                &response.snapshot,
                boundary,
                offset,
                largest_first,
            );
        }
        inspector::header_page(&self.service, id, boundary, offset, largest_first)
    }

    /// Reads one complete original header value for a converter context action.
    ///
    /// # Errors
    /// Returns unavailable, redacted, non-text, or oversized header evidence.
    pub fn converter_header_value(
        &self,
        id: &str,
        boundary: &str,
        index: usize,
    ) -> Result<String, AppError> {
        if let Some(response) = self.composer.response(id) {
            return inspector::converter_header_from_snapshot(&response.snapshot, boundary, index);
        }
        let snapshot = self
            .service
            .catalog()
            .get(transmog_core::intercept::ExchangeId(
                inspector::parse_session_id(id)?,
            ))
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "Request is no longer retained",
                    false,
                )
            })?;
        inspector::converter_header_from_snapshot(&snapshot, boundary, index)
    }

    /// Read one original header occurrence with native authentication operation hints.
    /// # Errors
    /// Rejects unavailable, redacted, binary or oversized evidence.
    pub fn converter_header_input(
        &self,
        id: &str,
        boundary: &str,
        index: usize,
    ) -> Result<format_converter::ConverterText, AppError> {
        if let Some(response) = self.composer.response(id) {
            return inspector::converter_header_input_from_snapshot(
                &response.snapshot,
                boundary,
                index,
            );
        }
        let snapshot = self
            .service
            .catalog()
            .get(transmog_core::intercept::ExchangeId(
                inspector::parse_session_id(id)?,
            ))
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "Request is no longer retained",
                    false,
                )
            })?;
        inspector::converter_header_input_from_snapshot(&snapshot, boundary, index)
    }

    /// Read a complete original header occurrence for explicit clipboard actions.
    /// # Errors
    /// Rejects unavailable stages, missing fields and excessive value sizes.
    pub fn copy_header_field(
        &self,
        id: &str,
        boundary: &str,
        index: usize,
    ) -> Result<HeaderCopy, AppError> {
        if let Some(response) = self.composer.response(id) {
            return inspector::copy_header_from_snapshot(&response.snapshot, boundary, index);
        }
        let snapshot = self
            .service
            .catalog()
            .get(transmog_core::intercept::ExchangeId(
                inspector::parse_session_id(id)?,
            ))
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "Request is no longer retained",
                    false,
                )
            })?;
        inspector::copy_header_from_snapshot(&snapshot, boundary, index)
    }

    /// Copies the complete corresponding request URL without display truncation.
    ///
    /// # Errors
    /// Returns invalid selection or unavailable original target evidence.
    pub fn copy_message_url(&self, id: &str, boundary: &str) -> Result<String, AppError> {
        if let Some(response) = self.composer.response(id) {
            return inspector::copy_message_url_from_snapshot(&response.snapshot, boundary);
        }
        if self
            .traces
            .entry(id)
            .is_some_and(|entry| !entry.target_known)
        {
            return Err(AppError::new(
                ErrorCategory::Unavailable,
                "The original URL was not captured",
                false,
            ));
        }
        inspector::copy_message_url(&self.service, id, boundary)
    }

    /// Copies complete original headers for the selected message stage.
    /// Non-UTF-8 bytes in imported headers appear as hexadecimal escapes.
    ///
    /// # Errors
    /// Returns unavailable evidence or non-text header values.
    pub fn copy_message_headers(&self, id: &str, boundary: &str) -> Result<String, AppError> {
        if let Some(response) = self.composer.response(id) {
            return inspector::copy_message_headers_from_snapshot(&response.snapshot, boundary);
        }
        inspector::copy_message_headers(&self.service, id, boundary)
    }

    /// Copies full request and response heads separated by two blank lines.
    /// Non-UTF-8 bytes in saved headers appear as hexadecimal escapes.
    ///
    /// # Errors
    /// Returns invalid selection or non-text header errors.
    pub fn copy_all_headers(&self, id: &str) -> Result<String, AppError> {
        if let Some(entry) = self.traces.entry(id)
            && let Some(headers) = entry.raw_headers
        {
            return headers.into_display();
        }
        request_actions::copy_all_headers(&self.service, id)
    }

    /// Imports saved evidence into this window's Traffic catalog atomically.
    ///
    /// # Errors
    /// Returns invalid files, bounded import failures, collisions or cancellation.
    pub async fn import_trace(
        &self,
        request: TraceImportRequest,
        progress: Arc<dyn Fn(TraceImportProgress) + Send + Sync>,
    ) -> Result<TraceImportResult, AppError> {
        let store = self.body_store.clone().ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Saved trace body storage is not configured",
                false,
            )
        })?;
        self.traces
            .import(request, self.service.clone(), store, progress)
            .await
    }

    /// Imports local Traffic evidence, retaining a validated browser ZIP when a choice is required.
    ///
    /// # Errors
    /// Returns unreadable, malformed, canceled, expired, or bounded import failures.
    pub async fn import_trace_with_archive_picker(
        &self,
        request: TraceImportRequest,
        archive_member: Option<String>,
        progress: Arc<dyn Fn(TraceImportProgress) + Send + Sync>,
    ) -> Result<TraceImportResult, AppError> {
        self.import_trace_with_netlog_storage(request, archive_member, false, progress)
            .await
    }

    /// Imports a browser log with optional temporary storage for performance checks.
    ///
    /// # Errors
    /// Returns unreadable, malformed, canceled, expired, or bounded import failures.
    pub async fn import_trace_with_netlog_storage(
        &self,
        request: TraceImportRequest,
        archive_member: Option<String>,
        temporary_files: bool,
        progress: Arc<dyn Fn(TraceImportProgress) + Send + Sync>,
    ) -> Result<TraceImportResult, AppError> {
        let store = self.body_store.clone().ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Saved trace body storage is not configured",
                false,
            )
        })?;
        self.traces
            .import_with_archive_picker(
                request,
                archive_member,
                temporary_files,
                self.service.clone(),
                store,
                progress,
            )
            .await
    }

    /// Returns the validated browser log member names for one outstanding local chooser.
    ///
    /// # Errors
    /// The operation must still have a pinned archive choice in this workspace.
    pub fn netlog_archive_choices(&self, operation_id: &str) -> Result<Vec<String>, AppError> {
        self.traces
            .archive_members(operation_id, 0, usize::MAX)
            .map(|(names, _)| names)
    }

    /// Returns a desktop page of ZIP paths and whether another page follows.
    ///
    /// # Errors
    /// The operation must still have a pinned archive choice in this workspace.
    pub fn netlog_archive_choice_page(
        &self,
        operation_id: &str,
        offset: usize,
    ) -> Result<(Vec<String>, bool), AppError> {
        // ZIP member paths can each be tens of kilobytes long.
        self.traces.archive_members(operation_id, offset, 64)
    }

    /// Checks whether a local operation is waiting for a browser ZIP member selection.
    #[must_use]
    pub fn netlog_archive_choice_pending(&self, operation_id: &str) -> bool {
        self.traces.archive_choice_pending(operation_id)
    }

    /// Cancels an in-progress saved-file operation or releases its pending archive choice.
    pub fn cancel_trace_import(&self, operation_id: &str) {
        self.traces.cancel(operation_id);
    }

    /// Pins a regular capture source for a later import or password retry.
    /// # Errors
    /// Rejects unreadable, unsupported or oversized files.
    pub fn prepare_trace_import(
        &self,
        request: TraceImportRequest,
    ) -> Result<PreparedTraceImport, AppError> {
        PreparedTraceImport::open(request)
    }

    /// Imports an already pinned source. The password is transient and never persisted.
    /// # Errors
    /// Returns password, format, cancellation or bounded import errors.
    pub async fn import_prepared_trace(
        &self,
        source: PreparedTraceImport,
        password: Option<transmog_capture::CapturePassword>,
        progress: Arc<dyn Fn(TraceImportProgress) + Send + Sync>,
    ) -> Result<TraceImportResult, AppError> {
        let store = self.body_store.clone().ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Saved trace body storage is not configured",
                false,
            )
        })?;
        self.traces
            .import_prepared(source, password, self.service.clone(), store, progress)
            .await
    }

    /// Freezes retained responses for an isolated captured HTML preview.
    ///
    /// # Errors
    /// Returns unavailable HTML, bounded decoding or storage failures.
    pub async fn prepare_captured_page(
        &self,
        id: String,
        canceled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<CapturedPage, AppError> {
        captured_page::prepare(self.clone(), id, CapturedPageOptions::default(), canceled).await
    }

    /// Freezes response variants within an explicit captured resource scope.
    ///
    /// # Errors
    /// Returns unavailable HTML, request signatures, decoding or storage failures.
    pub async fn prepare_captured_page_with_options(
        &self,
        id: String,
        options: CapturedPageOptions,
        canceled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<CapturedPage, AppError> {
        captured_page::prepare(self.clone(), id, options, canceled).await
    }

    /// Saves every retained Traffic entry with its original trace association.
    ///
    /// # Errors
    /// Returns bounded storage, metadata collection, or output failures.
    pub async fn save_traffic_trace(
        &self,
        destination: PathBuf,
        options: TraceSaveOptions,
    ) -> Result<TraceSaveResult, AppError> {
        self.save_traffic_trace_with_progress(destination, options, Arc::new(|_| {}))
            .await
    }

    /// Saves retained Traffic with progress from the background writer.
    ///
    /// # Errors
    /// Returns storage, metadata collection, or output failures.
    pub async fn save_traffic_trace_with_progress(
        &self,
        destination: PathBuf,
        options: TraceSaveOptions,
        progress: Arc<dyn Fn(TraceSaveProgress) + Send + Sync>,
    ) -> Result<TraceSaveResult, AppError> {
        trace_save::save(
            self.clone(),
            destination,
            options,
            trace_save::DestinationPolicy::Replace,
            trace_save::SaveScope::Traffic,
            progress,
        )
        .await
    }

    /// Keeps reviewed traffic in a new native workspace capture.
    ///
    /// # Errors
    /// Returns an error if the selected evidence is unavailable or empty, the
    /// export fails, or the destination exists at publication.
    pub async fn save_workspace_capture(
        &self,
        destination: PathBuf,
        review_id: String,
    ) -> Result<TraceSaveResult, AppError> {
        trace_save::save(
            self.clone(),
            destination,
            TraceSaveOptions {
                review_id: Some(review_id),
                ..TraceSaveOptions::default()
            },
            trace_save::DestinationPolicy::CreateNew,
            trace_save::SaveScope::Workspace,
            Arc::new(|_| {}),
        )
        .await
    }

    /// Holds current Composer exchanges while the desktop stops the workspace listeners.
    pub fn prepare_workspace_live_capture(&self) -> WorkspaceLiveCapture {
        let mut capture = WorkspaceLiveCapture {
            application: self.clone(),
            composer_responses: WorkspaceComposerResponses::new(),
        };
        capture.retain_current_composer_responses();
        capture
    }

    /// Keeps the current proxy and Composer traffic in a new native capture when closing a workspace.
    ///
    /// # Errors
    /// Returns an error if there is no live evidence, the export fails, or the
    /// destination exists at publication.
    pub async fn save_workspace_live_capture(
        &self,
        destination: PathBuf,
    ) -> Result<TraceSaveResult, AppError> {
        self.prepare_workspace_live_capture()
            .save(destination)
            .await
    }

    /// Atomically checkpoints the current Traffic view in the workspace's private recovery file.
    /// The desktop restores from independent backing so this file can be replaced on Windows.
    ///
    /// # Errors
    /// Returns a retained evidence or storage failure, preserving the previous checkpoint.
    pub async fn checkpoint_workspace_traffic(
        &self,
        root: &std::path::Path,
    ) -> Result<(), AppError> {
        trace_save::save(
            self.clone(),
            root.join(Self::WORKSPACE_TRAFFIC_CHECKPOINT),
            TraceSaveOptions::default(),
            trace_save::DestinationPolicy::Replace,
            trace_save::SaveScope::Checkpoint,
            Arc::new(|_| {}),
        )
        .await
        .map(|_| ())
    }

    /// The presence of this workspace-owned file records the user's retention choice.
    pub const WORKSPACE_TRAFFIC_CHECKPOINT: &'static str = "retained-traffic.tmstate";

    /// Signals imported source and marker changes, including edits made while traffic is idle.
    pub fn subscribe_trace_source_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.traces.source_changes.subscribe()
    }

    /// Signals completed timed Clear cleanup after the capture inventory is updated.
    pub fn subscribe_traffic_undo_expirations(&self) -> tokio::sync::watch::Receiver<()> {
        self.traffic_clear_expirations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completed
            .subscribe()
    }

    /// Lists source metadata for every trace in this window's saved workspace.
    pub fn trace_metadata_list(&self) -> Vec<TraceMetadataView> {
        self.traces.list()
    }

    /// Lists saved sources with their desktop metadata previews.
    pub fn trace_metadata_previews(&self) -> Vec<TraceMetadataView> {
        self.traces.list_previews()
    }

    /// Resolves one saved source's context, including its original network data.
    ///
    /// # Errors
    /// Returns an unavailable error for a stale or unknown trace identity.
    pub fn trace_metadata(&self, id: &str) -> Result<TraceMetadataView, AppError> {
        self.traces.metadata(id).ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Trace metadata is unavailable",
                false,
            )
        })
    }

    /// Resolves a saved source with a bounded desktop `NetLog` metadata preview.
    ///
    /// # Errors
    /// Returns an unavailable error for a stale or unknown trace identity.
    pub fn trace_metadata_preview(&self, id: &str) -> Result<TraceMetadataView, AppError> {
        self.traces.metadata_preview(id).ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Trace metadata is unavailable",
                false,
            )
        })
    }

    /// Protects complete encoded request bytes while a native save dialog opens.
    ///
    /// # Errors
    /// Returns invalid selection or missing/incomplete body errors.
    pub fn prepare_request_file(&self, id: &str) -> Result<RequestFile, AppError> {
        if let Some(response) = self.composer.response(id) {
            return request_actions::prepare_snapshot_file(
                &response.snapshot,
                Some(&response.store),
            );
        }
        request_actions::prepare_file(&self.service, self.body_store.as_ref(), id)
    }

    /// Loads original headers and complete encoded bytes into an editable draft.
    ///
    /// # Errors
    /// Returns invalid selection or non-text header errors.
    pub fn composer_source(&self, id: &str) -> Result<ComposerSource, AppError> {
        request_actions::composer_source(&self.service, self.body_store.as_ref(), id)
    }

    /// Prepares a complete original response for an explicitly requested save.
    /// Holds an eviction lease until the caller saves or cancels the operation.
    ///
    /// # Errors
    /// Returns invalid selection, unavailable body, or incomplete capture errors.
    pub fn prepare_response_file(
        &self,
        session_id: &str,
        boundary: &str,
    ) -> Result<ResponseFile, AppError> {
        if let Some(response) = self.composer.response(session_id) {
            return response_file::prepare_with_path(
                Some(&response.store),
                session_id,
                boundary,
                response
                    .snapshot
                    .metadata
                    .original_target
                    .as_target()
                    .path
                    .as_str(),
            );
        }
        response_file::prepare(
            &self.service,
            self.body_store.as_ref(),
            session_id,
            boundary,
        )
    }

    /// Reads a raw retained-body page without a total display-size ceiling.
    ///
    /// # Errors
    /// Returns invalid offsets, unavailable bytes, or a per-call budget error.
    pub async fn read_body_range(
        &self,
        request: BodyRangeRequest,
    ) -> Result<BodyBytePage, AppError> {
        self.read_body_page(request, false).await
    }

    /// Reads a page of the original or content-decoded representation.
    ///
    /// # Errors
    /// Returns invalid offsets, unavailable bytes, or a decoding error.
    pub async fn read_body_page(
        &self,
        request: BodyRangeRequest,
        decoded: bool,
    ) -> Result<BodyBytePage, AppError> {
        let store = self
            .inspection_body_store(&request.session_id)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "Body retention is not configured",
                    false,
                )
            })?;
        tokio::task::spawn_blocking(move || body_ranges::read(&store, &request, decoded))
            .await
            .map_err(|_| AppError::new(ErrorCategory::Internal, "Byte range worker failed", true))?
    }

    /// Returns one bounded safe representation of a retained body boundary.
    ///
    /// # Errors
    /// Returns typed identifier, boundary, availability, decoding, or limit
    /// failures without exposing filesystem paths.
    pub async fn inspect_body(
        &self,
        mut request: BodyInspectionRequest,
    ) -> Result<BodyInspection, AppError> {
        let store = self.inspection_body_store(&request.session_id);
        if request.representation == BodyRepresentation::Auto
            && let Some(store) = &store
            && let Ok(id) = inspector::parse_session_id(&request.session_id)
            && store
                .metadata(transmog_core::intercept::ExchangeId(id))
                .iter()
                .any(|body| {
                    body.boundary == request.boundary
                        && body.retained_bytes > 0
                        && body
                            .media_type
                            .as_deref()
                            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"))
                })
        {
            request.representation = BodyRepresentation::Image;
        }
        if request.representation == BodyRepresentation::Image {
            let (metadata, source, decoded) =
                inspector::image_source(store.as_ref(), &request).await?;
            let display_bytes = source.len();
            let media_type = metadata.media_type.clone();
            let (preview_handle, preview_mime_type) =
                self.previews.create(source, media_type.as_deref()).await?;
            return Ok(BodyInspection {
                metadata,
                representation: "image",
                decoded,
                text_encoding: None,
                display: String::new(),
                original_text: None,
                bytes_base64: None,
                byte_offset: 0,
                display_bytes,
                truncated: false,
                next_offset: None,
                warning: None,
                preview_handle: Some(preview_handle),
                preview_mime_type: Some(preview_mime_type),
            });
        }
        inspector::inspect_body(store.as_ref(), request).await
    }

    fn inspection_body_store(&self, id: &str) -> Option<BodyStore> {
        self.composer
            .response(id)
            .map(|response| response.store.clone())
            .or_else(|| self.body_store.clone())
    }

    /// Resolves one opaque, short-lived safe image preview handle.
    pub fn image_preview(&self, handle: &str) -> Option<(Arc<Vec<u8>>, &'static str)> {
        self.previews
            .get(handle)
            .map(|asset| (asset.bytes, asset.mime_type))
    }

    /// Attaches the exclusive same-build breakpoint controller.
    ///
    /// Must be called within a Tokio runtime. The proxy may be stopped.
    ///
    /// # Errors
    /// Returns a configuration, exclusivity, negotiation, or runtime failure.
    pub fn enable_breakpoints(
        &self,
        settings: &BreakpointSettings,
    ) -> Result<BreakpointStatus, AppError> {
        self.breakpoints.enable(settings)
    }

    /// Applies validated saved rules after writing the durable snapshot.
    /// # Errors
    /// Preserves the active snapshot if validation, attachment, or persistence fails.
    pub fn apply_breakpoint_rules_after(
        &self,
        rules: &[transmog_session::BreakpointRule],
        timeout_ms: u64,
        persist: impl FnOnce() -> Result<(), AppError>,
    ) -> Result<BreakpointQueueStatus, AppError> {
        self.set_breakpoint_rules_after(rules, timeout_ms, None, persist)
    }

    /// Applies saved rules with an optional explicit arming change.
    /// # Errors
    /// Preserves the active snapshot if validation, attachment, or persistence fails.
    pub fn set_breakpoint_rules_after(
        &self,
        rules: &[transmog_session::BreakpointRule],
        timeout_ms: u64,
        arm: Option<bool>,
        persist: impl FnOnce() -> Result<(), AppError>,
    ) -> Result<BreakpointQueueStatus, AppError> {
        self.breakpoints.set_rules_after(
            rules,
            timeout_ms,
            arm.map_or(
                breakpoints::RuleAdmission::Preserve,
                breakpoints::RuleAdmission::Set,
            ),
            persist,
        )
    }

    /// Rearms an enabled one-shot rule for its next matching exchange.
    /// # Errors
    /// Returns an error for an unavailable one-shot rule.
    pub fn rearm_live_breakpoint_rule(&self, id: &str) -> Result<BreakpointQueueStatus, AppError> {
        self.breakpoints.rearm_rule(id)
    }

    /// Stops automatic matching and leaves current decisions available.
    pub fn stop_pausing_breakpoints(&self) -> BreakpointQueueStatus {
        self.breakpoints.stop_pausing()
    }

    /// Reads the desktop queue without transferring editable bodies or headers.
    pub fn breakpoint_queue_status(&self) -> BreakpointQueueStatus {
        self.breakpoints.queue_status()
    }

    /// Reads the queue with terminal evidence for a specific followed exchange.
    pub fn breakpoint_queue_status_following(&self, exchange_id: &str) -> BreakpointQueueStatus {
        self.breakpoints.queue_status_following(exchange_id)
    }

    /// Reads full content for one correlated current pause.
    /// # Errors
    /// Returns an error if the requested pause or controller is no longer current.
    pub fn breakpoint_detail(
        &self,
        correlation: &BreakpointCorrelation,
    ) -> Result<BreakpointDetail, AppError> {
        self.breakpoints.detail(correlation)
    }

    /// Submits a phase-specific desktop action to the correlated current pause.
    /// # Errors
    /// Returns an error for an invalid edit or a stale controller, phase, or exchange.
    pub fn decide_desktop_breakpoint(
        &self,
        correlation: &BreakpointCorrelation,
        action: BreakpointAction,
    ) -> Result<BreakpointQueueStatus, AppError> {
        self.breakpoints.decide_desktop(correlation, action)
    }

    /// Continues the whole correlated selection with its original input.
    /// # Errors
    /// Verifies each selected exchange remains current before submitting replies.
    pub fn continue_breakpoints(
        &self,
        correlations: &[BreakpointCorrelation],
    ) -> Result<BreakpointQueueStatus, AppError> {
        self.breakpoints.continue_paused(correlations)
    }

    /// Detaches control and fails all unresolved decisions closed.
    pub async fn disable_breakpoints(&self) -> BreakpointStatus {
        self.breakpoints.disable().await
    }

    /// Returns bounded paused exchanges awaiting an operator decision.
    pub fn paused_exchanges(&self) -> BreakpointStatus {
        self.breakpoints.status()
    }

    /// Reads only the exact controller owned by a scoped caller.
    /// # Errors
    /// Rejects a replaced or detached controller without exposing another caller's envelopes.
    pub fn paused_exchanges_for(&self, controller_id: &str) -> Result<BreakpointStatus, AppError> {
        self.breakpoints.status_owned(controller_id)
    }

    /// Detaches only the caller's exact controller; a replacement stays active.
    pub async fn disable_breakpoints_for(&self, controller_id: &str) {
        self.breakpoints.disable_owned(Some(controller_id)).await;
    }

    /// Answers one decision only within the exact controller owned by the caller.
    /// # Errors
    /// Rejects replaced controllers and invalid, consumed or expired decisions.
    pub fn decide_breakpoint_for(
        &self,
        controller_id: &str,
        decision: BreakpointDecision,
    ) -> Result<BreakpointStatus, AppError> {
        self.breakpoints.decide_owned(Some(controller_id), decision)
    }

    /// Submits one correlated, phase-valid breakpoint action.
    ///
    /// # Errors
    /// Returns a stale, invalid, oversized, or failed reply.
    pub fn decide_breakpoint(
        &self,
        decision: BreakpointDecision,
    ) -> Result<BreakpointStatus, AppError> {
        self.breakpoints.decide(decision)
    }

    /// Validates and executes a composer request through the configured
    /// canonical route-aware replay executor.
    ///
    /// # Errors
    /// Returns a validation, acknowledgement, timeout, bounds, or execution failure.
    pub async fn execute_composer(
        &self,
        request: ComposerRequest,
    ) -> Result<ComposerResult, AppError> {
        self.execute_composer_operation(request, None).await
    }

    /// Links a completed desktop send to its Traffic entry while the workspace still owns it.
    pub fn publish_composer_result(&self, result: &mut ComposerResult) {
        if result.traffic_entry_id.is_some() {
            return;
        }
        if let (Some(store), Some(response)) =
            (&self.body_store, self.composer.response(&result.detail.id))
        {
            let redact = self.product_state().privacy.redact_sensitive_headers;
            match response.publish_to_traffic(&self.service, store, redact) {
                Ok(id) => result.traffic_entry_id = Some(id),
                Err(error) => result.traffic_error = Some(error.message),
            }
        }
    }

    #[cfg(test)]
    async fn execute_composer_in_traffic(
        &self,
        request: ComposerRequest,
        operation_id: Option<String>,
    ) -> Result<ComposerResult, AppError> {
        let mut result = self
            .execute_composer_operation(request, operation_id)
            .await?;
        self.publish_composer_result(&mut result);
        Ok(result)
    }

    /// Sends one request using an owning-window operation identifier.
    /// A cancellation received before admission still cancels this send.
    ///
    /// # Errors
    /// Returns invalid, duplicate, canceled, or failed sends.
    pub async fn execute_composer_operation(
        &self,
        request: ComposerRequest,
        operation_id: Option<String>,
    ) -> Result<ComposerResult, AppError> {
        self.execute_scoped_replay(request, operation_id, composer::ReplayScope::Desktop)
            .await
    }

    async fn execute_scoped_replay(
        &self,
        request: ComposerRequest,
        operation_id: Option<String>,
        scope: composer::ReplayScope,
    ) -> Result<ComposerResult, AppError> {
        // Admission precedes body/file preparation, so closing the owning
        // window also cancels a request which has not reached its executor yet.
        let admission = match operation_id {
            Some(id) => self.composer.admit_operation(id)?,
            None => self.composer.admit(),
        };
        composer::check_canceled(&admission.cancellation)?;
        if request.body_source.is_some() {
            composer::validate_stream_input(&request, scope)?;
        }
        if let Some(id) = &request.source_entry_id {
            inspector::parse_session_id(id)?;
        }
        let source = request
            .source_entry_id
            .as_ref()
            .map(|id| self.replay_origin(id));
        let body = match &request.body_source {
            Some(ComposerBodySource::Captured { entry_id }) => Some(
                composer::ReplayInput::Captured(Box::new(self.prepare_request_file(entry_id)?)),
            ),
            Some(ComposerBodySource::File { path }) => {
                let path = std::path::PathBuf::from(path);
                Some(
                    tokio::task::spawn_blocking(move || {
                        if !path.is_absolute() {
                            return Err(AppError::new(
                                ErrorCategory::InvalidInput,
                                "Choose an absolute body file path",
                                false,
                            ));
                        }
                        let file = std::fs::File::open(path).map_err(|_| {
                            AppError::new(
                                ErrorCategory::Unavailable,
                                "Replay body file could not be opened",
                                true,
                            )
                        })?;
                        let metadata = file.metadata().map_err(|_| {
                            AppError::new(
                                ErrorCategory::Unavailable,
                                "Replay body file metadata is unavailable",
                                true,
                            )
                        })?;
                        if !metadata.is_file() {
                            return Err(AppError::new(
                                ErrorCategory::InvalidInput,
                                "Replay body must be a regular file",
                                false,
                            ));
                        }
                        Ok(composer::ReplayInput::File(file, metadata.len()))
                    })
                    .await
                    .map_err(|_| {
                        AppError::new(
                            ErrorCategory::Unavailable,
                            "Replay body file worker failed",
                            true,
                        )
                    })??,
                )
            }
            None => None,
        };
        composer::check_canceled(&admission.cancellation)?;
        let result = self
            .composer
            .execute_admitted(
                &self.service,
                request,
                body,
                source,
                self.product_state().privacy.redact_sensitive_headers,
                &admission.cancellation,
                scope,
            )
            .await;
        if result.is_err() {
            composer::check_canceled(&admission.cancellation)?;
        }
        result
    }

    /// Cancels only the identified Composer send in this owning window.
    ///
    /// # Errors
    /// Returns an invalid operation identifier.
    pub fn cancel_composer(&self, operation_id: &str) -> Result<(), AppError> {
        self.composer.cancel(operation_id)
    }

    /// Returns this window's retained replays, newest first, without request header values.
    pub fn composer_history(&self) -> Vec<ComposerSnapshot> {
        self.composer.history()
    }

    /// Returns immutable retained evidence for one history row.
    ///
    /// # Errors
    /// Returns an expired or unavailable replay.
    pub fn composer_history_result(&self, id: u64) -> Result<ComposerResult, AppError> {
        self.composer.history_result(id)
    }

    /// Returns a copy of the submitted draft with acknowledgements reset.
    /// Streamed bodies reference frozen bytes rather than their original source.
    ///
    /// # Errors
    /// Returns an expired or unavailable replay.
    pub fn composer_history_request(&self, id: u64) -> Result<ComposerHistoryRequest, AppError> {
        self.composer.history_request(id)
    }

    /// Starts a create-new streaming native capture.
    ///
    /// # Errors
    /// Returns invalid quota, destination, state, queue, or writer failures.
    pub async fn start_capture(
        &self,
        request: CaptureStartRequest,
    ) -> Result<CaptureReadModel, AppError> {
        artifacts::start_capture(
            &self.service,
            request,
            self.product_state().privacy.request_body_limit,
        )
        .await
    }

    /// Seals and stops the active native capture.
    ///
    /// # Errors
    /// Returns capture state, queue, or durable finalization failures.
    pub async fn stop_capture(&self) -> Result<CaptureReadModel, AppError> {
        artifacts::stop_capture(&self.service).await
    }

    /// Returns current native capture state.
    pub fn capture_status(&self) -> CaptureReadModel {
        artifacts::capture_status(&self.service)
    }

    /// Recovers and summarizes a bounded native capture, including a valid
    /// prefix after an interrupted final frame.
    ///
    /// # Errors
    /// Returns path, format, checksum, or configured bound failures.
    pub async fn import_capture(
        &self,
        request: ImportRequest,
    ) -> Result<CaptureSummaryView, AppError> {
        artifacts::import_capture(request).await
    }

    /// Inspects original trace metadata without publishing entries into Traffic.
    ///
    /// # Errors
    /// Returns unsupported, unreadable, encrypted, or malformed source failures.
    pub async fn inspect_trace_metadata(
        &self,
        request: ImportRequest,
    ) -> Result<TraceInspection, AppError> {
        traces::inspect(request, None).await
    }

    /// Inspects local metadata with a browser ZIP chooser scoped to this operation.
    ///
    /// # Errors
    /// Returns source, format, canceled, or expired-choice errors.
    pub async fn inspect_trace_with_archive_picker(
        &self,
        request: ImportRequest,
        operation_id: String,
        archive_member: Option<String>,
    ) -> Result<TraceInspection, AppError> {
        self.traces
            .inspect_with_archive_picker(request, operation_id, archive_member)
            .await
    }

    /// Inspects a selected browser log inside a ZIP archive.
    ///
    /// # Errors
    /// Returns errors for unreadable archives or unsupported members.
    pub async fn inspect_trace_member(
        &self,
        request: ImportRequest,
        member: String,
    ) -> Result<TraceInspection, AppError> {
        traces::inspect(request, Some(member)).await
    }

    /// Exports a recovered native capture to streaming JSONL or finalized SAZ.
    ///
    /// # Errors
    /// Returns path, create-new, recovery, quota, or format failures.
    pub async fn export_capture(&self, request: ExportRequest) -> Result<ExportResult, AppError> {
        artifacts::export_capture(request).await
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn generic_application_errors_omit_authored_exception_evidence() {
        let exception = serde_json::from_value(serde_json::json!({
            "exception":{"name":"Error","message":"private-exception-canary","frames":[],"unavailable":false},
            "causes":[],"truncated":false
        })).unwrap();
        let error = super::AppError::new(super::ErrorCategory::InvalidInput, "safe status", false)
            .with_exception(Some(exception)).with_logs(serde_json::from_value(serde_json::json!([{
"context":{"revision":"executed-build","callback":"onRequestHead","invocation":1,"exchangeId":"1"},
"records":[{"sequence":1,"timeUnixMs":1,"level":"info","text":"private-console-canary","frames":[],"truncated":false}],"dropped":0,"incomplete":false
}])).unwrap());
        assert!(error.exception.is_some());
        assert!(
            !serde_json::to_string(&error)
                .unwrap()
                .contains("private-console-canary")
        );
        assert!(!format!("{error:?}").contains("private-console-canary"));
        assert!(
            !serde_json::to_string(&error)
                .unwrap()
                .contains("private-exception-canary")
        );
        assert!(!format!("{error:?}").contains("private-exception-canary"));
    }
    use super::*;

    #[test]
    fn saving_window_geometry_preserves_the_latest_proxy_routing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("preferences");
        let make_app = || {
            Application::new(AppConfig {
                product_state_path: Some(path.clone()),
                ..AppConfig::default()
            })
            .unwrap()
        };
        let app = make_app();
        let mut closing_snapshot = app.product_state();
        assert!(closing_snapshot.preferences.configure_system_proxy);
        closing_snapshot.window.width = 960;
        app.save_proxy_routing(false).unwrap();

        app.save_window_state(closing_snapshot.window).unwrap();

        let reopened = make_app().product_state();
        assert_eq!(reopened.window.width, 960);
        assert!(!reopened.preferences.configure_system_proxy);
    }

    #[test]
    fn live_entry_preference_persists_and_is_applied_after_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("preferences");
        let make_app = || {
            Application::new(AppConfig {
                product_state_path: Some(path.clone()),
                ..AppConfig::default()
            })
            .unwrap()
        };
        let app = make_app();
        assert!(app.service.catalog().live_entry_limit().is_none());
        let mut state = app.product_state();
        state.privacy.max_live_entries = Some(2);
        app.save_product_state(state).unwrap();
        assert_eq!(app.service.catalog().live_entry_limit().unwrap().get(), 2);
        let reloaded = make_app();
        assert_eq!(
            reloaded.service.catalog().live_entry_limit().unwrap().get(),
            2
        );
        let mut state = reloaded.product_state();
        state.privacy.max_live_entries = None;
        reloaded.save_product_state(state).unwrap();
        assert!(reloaded.service.catalog().live_entry_limit().is_none());
    }

    #[test]
    fn embedding_buffer_limit_is_not_replaced_by_product_defaults() {
        let root = tempfile::tempdir().unwrap();
        let mut config = BodyStoreConfig::product_default(root.path().join("cache"));
        config.use_product_preferences = false;
        config.max_bytes = 1024;
        config.max_body_bytes = 1024;
        let app = Application::new(AppConfig {
            body_store: Some(config),
            ..AppConfig::default()
        })
        .unwrap();
        assert_eq!(
            app.body_store().unwrap().buffer_status().max_bytes,
            Some(1024)
        );
        let mut preferences = app.product_state();
        preferences.preferences.theme = ThemePreference::Dark;
        app.save_product_state(preferences).unwrap();
        assert_eq!(
            app.body_store().unwrap().buffer_status().max_bytes,
            Some(1024)
        );
        assert!(!root.path().join("cache").exists());
    }

    #[test]
    fn default_application_is_stopped_and_ui_neutral() {
        let application = Application::new(AppConfig::default()).unwrap();
        assert_eq!(
            application.status(),
            AppStatus {
                lifecycle: AppLifecycle::Stopped,
                listener: None,
                summary: "Proxy stopped".to_owned(),
                host_restore_pending: false,
                process_inspection: ProcessInspectionPolicy::default(),
                https_decryption: None,
                routing_mode: None,
                unresolved_process_connections: 0,
            }
        );
        let json = serde_json::to_value(application.status()).unwrap();
        assert_eq!(json["lifecycle"], "stopped");
        assert!(json.get("tauri").is_none());
    }

    #[test]
    fn configured_diagnostic_sink_exists_at_startup_and_records_adapter_events() {
        let path = std::env::temp_dir().join(format!(
            "transmog-application-startup-diagnostics-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let application = Application::new(AppConfig {
            diagnostics_log_path: Some(path.clone()),
            ..AppConfig::default()
        })
        .unwrap();

        let startup = std::fs::read_to_string(&path).unwrap();
        assert!(startup.contains("\"code\":\"startup\""));
        application.record_diagnostic(
            DiagnosticLevel::Error,
            "desktop-webview",
            "form-handler-failed",
            "safe frontend failure",
        );
        let events = std::fs::read_to_string(&path).unwrap();
        assert!(events.contains("\"code\":\"form-handler-failed\""));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn adapter_diagnostic_recorder_does_not_retain_application_state() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("diagnostics.jsonl");
        let application = Application::new(AppConfig {
            diagnostics_log_path: Some(path.clone()),
            ..AppConfig::default()
        })
        .unwrap();
        let application_state = Arc::downgrade(&application.proxy_certificate);
        let record = application.diagnostic_recorder(
            DiagnosticLevel::Warning,
            "desktop",
            "proxy-login-recovery-task-failed",
        );
        drop(application);
        assert!(application_state.upgrade().is_none());
        record("Task Scheduler is unavailable");
        let events = std::fs::read_to_string(path).unwrap();
        assert!(events.contains("\"code\":\"proxy-login-recovery-task-failed\""));
    }

    #[tokio::test]
    async fn stopped_shutdown_is_idempotent() {
        let application = Application::new(AppConfig::default()).unwrap();
        application.shutdown().await.unwrap();
        application.shutdown().await.unwrap();
        assert_eq!(application.status().lifecycle, AppLifecycle::Stopped);
    }

    #[tokio::test]
    async fn persistence_failure_cannot_prevent_proxy_shutdown() {
        let root = std::env::temp_dir().join(format!(
            "transmog-unwritable-state-parent-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&root);
        std::fs::write(&root, b"not a directory").unwrap();
        let application = Application::new(AppConfig {
            product_state_path: Some(root.join("preferences")),
            ..AppConfig::default()
        })
        .unwrap();
        assert!(
            application
                .save_product_state(application.product_state())
                .is_err()
        );
        application.shutdown().await.unwrap();
        assert_eq!(application.status().lifecycle, AppLifecycle::Stopped);
        std::fs::remove_file(root).unwrap();
    }
}
