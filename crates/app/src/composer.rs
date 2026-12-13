use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use http::Uri;
use serde::{Deserialize, Serialize};
use transmog_core::{
    BodyFrame, BodyStream, BodyStreamError, CanonicalRequest, HeaderBlock, HeaderField,
    HttpLegVersion, RequestHead, StreamingRequest, Target, intercept::ExchangeCancellation,
};
use transmog_http::{HyperEgressMode, HyperOriginClient};
use transmog_network::HappyEyeballsConfig;
use transmog_session::{
    ApplicationSessionService, BoxReplayFuture, ReplayCredentialPolicy, ReplayExecutionError,
    ReplayExecutor, ReplayLimits, ReplayRequest, ReplayResponse, ReplayRisk,
    ValidatedReplayRequest,
};
use transmog_tls::{
    SystemTrustSource, TrustSnapshot, UpstreamTlsContextFactory, UpstreamTlsPolicy,
};

use crate::{AppError, ErrorCategory, ProxyRoute};

/// Source association preserved even when the replay draft is edited.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerOrigin {
    /// Workspace traffic entry from which the draft originated.
    pub entry_id: String,
    /// Original loaded trace, when known.
    pub trace_id: Option<String>,
    /// Friendly source trace filename, without its parent path.
    pub trace_name: Option<String>,
    /// Original trace-local entry identifier, when known.
    pub original_id: Option<String>,
}

/// A body that streams without entering the `WebView` text editor.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ComposerBodySource {
    /// Complete encoded bytes from the selected retained traffic entry.
    Captured {
        /// Workspace entry identifier.
        #[serde(rename = "entryId")]
        entry_id: String,
    },
    /// User-selected replacement file, read from one opened handle.
    File {
        /// Absolute local path explicitly supplied by the user.
        path: String,
    },
}

const RECENT_CANCELLATIONS: usize = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplayScope {
    Desktop,
    Agent,
}

impl ReplayScope {
    pub(crate) fn limits(self) -> ReplayLimits {
        match self {
            Self::Agent => ReplayLimits {
                // Preserve the system executor's previous direct-send deadline.
                timeout: Duration::from_secs(10),
                ..ReplayLimits::default()
            },
            Self::Desktop => ReplayLimits {
                max_header_fields: NonZeroUsize::MAX,
                max_header_bytes: NonZeroUsize::MAX,
                max_request_body_bytes: usize::MAX,
                max_response_body_bytes: usize::MAX,
                // The interactive operation has explicit cancellation. A moving
                // transfer can outlive the ordinary agent execution deadline.
                timeout: Duration::MAX,
            },
        }
    }
}

/// One duplicate-preserving composer header.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerHeader {
    /// HTTP field name.
    pub name: String,
    /// Text field value.
    pub value: String,
}

/// Structured request composer input.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerRequest {
    /// HTTP method token.
    pub method: String,
    /// Absolute HTTP or HTTPS URL.
    pub url: String,
    /// Ordered duplicate-preserving headers.
    #[serde(default)]
    pub headers: Vec<ComposerHeader>,
    /// UTF-8 request body or whitespace-tolerant hexadecimal bytes.
    #[serde(default)]
    pub body: String,
    /// Optional streamed body; mutually exclusive with inline body bytes.
    #[serde(default)]
    pub body_source: Option<ComposerBodySource>,
    /// Traffic entry that originally supplied the draft; retained after edits.
    #[serde(default)]
    pub source_entry_id: Option<String>,
    /// Whether `body` is hexadecimal rather than UTF-8.
    #[serde(default)]
    pub body_is_hex: bool,
    /// Explicit side-effect acknowledgement for non-idempotent methods.
    #[serde(default)]
    pub acknowledge_non_idempotent: bool,
    /// Explicit acknowledgement for supplied credentials.
    #[serde(default)]
    pub acknowledge_credentials: bool,
}

/// Redaction-safe history entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerSnapshot {
    /// Monotonic local execution identifier.
    pub id: u64,
    /// Request method.
    pub method: String,
    /// Normalized target without user information.
    pub target: String,
    /// Terminal HTTP status, if execution completed.
    pub status: Option<u16>,
    /// Stable attribution for audit/display.
    pub attribution: &'static str,
    /// Original captured request association, if this draft came from traffic.
    pub source: Option<ComposerOrigin>,
    /// Retained request/response inspection identity, if execution completed.
    pub entry_id: Option<String>,
    /// Linked Traffic row, when a desktop send was published there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traffic_entry_id: Option<String>,
    /// Locally measured send duration in milliseconds.
    pub elapsed_ms: Option<u64>,
    /// Complete encoded response entity bytes.
    pub response_body_bytes: Option<u64>,
    /// Whether response inspection and editing remain available.
    pub retained: bool,
}

/// The provenance of the immutable request shown with a replay response.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerSentRequest {
    /// `observed` for captured boundaries, `reconstructed` for prepared direct replay.
    pub evidence: &'static str,
    /// Request boundary in the shared inspector.
    pub request_boundary: &'static str,
    /// Concise explanation of the evidence's limits.
    pub note: &'static str,
}

/// An editable copy of a retained submitted request, with acknowledgements reset.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerHistoryRequest {
    /// Submitted request fields and immutable retained body source.
    pub request: ComposerRequest,
    /// Original source association, independent of later Traffic retention.
    pub source: Option<ComposerOrigin>,
    /// Encoded retained request-body bytes.
    pub body_bytes: Option<u64>,
    /// Any privacy omissions that must be reviewed before another send.
    pub notices: Vec<String>,
}

/// Composer response with a bounded inline preview and retained inspection evidence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerResult {
    /// Full response evidence consumed by the shared Traffic message inspector.
    pub detail: crate::SessionDetail,
    /// Linked Traffic row, when a desktop send was published there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traffic_entry_id: Option<String>,
    /// Failure to publish a completed send in the desktop Traffic list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traffic_error: Option<String>,
    /// History identifier.
    pub id: u64,
    /// Response status.
    pub status: u16,
    /// Ordered response headers rendered safely.
    pub headers: Vec<ComposerHeader>,
    /// Legacy bounded inline preview as text or hexadecimal; use `detail` for inspection.
    pub body: String,
    /// Whether `body` is hexadecimal.
    pub body_is_hex: bool,
    /// Whether the legacy inline preview was shortened; retained bytes remain complete.
    pub truncated: bool,
    /// Stable replay attribution.
    pub attribution: &'static str,
    /// Original captured request association, retained after edits.
    pub source: Option<ComposerOrigin>,
    /// Locally measured send duration in milliseconds.
    pub elapsed_ms: u64,
    /// Complete encoded response entity bytes, before content decoding.
    pub response_body_bytes: u64,
    /// Provenance of the request evidence in `detail`.
    pub sent_request: ComposerSentRequest,
}

#[derive(Default)]
struct ActiveReplays {
    requests: HashMap<ActiveReplayId, ExchangeCancellation>,
    canceled: VecDeque<String>,
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum ActiveReplayId {
    Native(u64),
    Operation(String),
}

mod history;

#[derive(Clone)]
pub(crate) struct ComposerManager {
    active: Arc<Mutex<ActiveReplays>>,
    executor: Option<Arc<dyn ReplayExecutor>>,
    history: Arc<Mutex<history::History>>,
    agent_pool: history::AgentPool,
    threshold: Arc<std::sync::atomic::AtomicU64>,
}

impl ComposerManager {
    pub(crate) fn fork(&self) -> Self {
        let mut fork = Self::new(self.executor.clone());
        fork.agent_pool = self.agent_pool.clone();
        fork.threshold = self.threshold.clone();
        fork
    }
    pub(crate) fn has_executor(&self) -> bool {
        self.executor.is_some()
    }
    pub(crate) fn prepare_network_profile(
        &self,
        profile: crate::NetworkProfileSnapshot,
    ) -> Result<Box<dyn FnOnce() + Send>, AppError> {
        self.executor.as_ref().map_or_else(
            || Ok(Box::new(|| {}) as Box<dyn FnOnce() + Send>),
            |executor| {
                executor.prepare_network_profile(profile).map_err(|error| {
                    AppError::new(ErrorCategory::Unavailable, error.to_string(), true)
                })
            },
        )
    }
    pub(crate) fn with_protocols(
        executor: Option<Arc<dyn ReplayExecutor>>,
        allowed: transmog_core::connection_policy::AllowedHttpProtocols,
        reuse: bool,
    ) -> Self {
        let manager = Self::new(executor);
        manager.set_outbound_protocols(allowed);
        manager.set_reuse_server_connections(reuse);
        manager
    }
    pub(crate) fn set_reuse_server_connections(&self, enabled: bool) {
        if let Some(executor) = &self.executor {
            executor.set_reuse_server_connections(enabled);
        }
    }
    pub(crate) fn set_outbound_protocols(
        &self,
        allowed: transmog_core::connection_policy::AllowedHttpProtocols,
    ) {
        if let Some(executor) = &self.executor {
            executor.set_outbound_protocols(allowed);
        }
    }
    pub(crate) fn new(executor: Option<Arc<dyn ReplayExecutor>>) -> Self {
        Self {
            active: Arc::default(),
            executor,
            history: Arc::default(),
            agent_pool: Arc::default(),
            threshold: Arc::default(),
        }
    }
    pub(crate) fn admit(&self) -> ActiveReplay {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = ActiveReplayId::Native(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let cancellation = ExchangeCancellation::new();
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .requests
            .insert(id.clone(), cancellation.clone());
        ActiveReplay {
            id,
            registry: self.active.clone(),
            cancellation,
        }
    }
    pub(crate) fn admit_operation(&self, id: String) -> Result<ActiveReplay, AppError> {
        validate_operation_id(&id)?;
        let cancellation = ExchangeCancellation::new();
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let canceled = active.canceled.contains(&id);
        let key = ActiveReplayId::Operation(id);
        if active.requests.contains_key(&key) {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "This Composer send is already running",
                false,
            ));
        }
        if canceled {
            cancellation.cancel();
        }
        active.requests.insert(key.clone(), cancellation.clone());
        Ok(ActiveReplay {
            id: key,
            registry: self.active.clone(),
            cancellation,
        })
    }
    pub(crate) fn cancel(&self, id: &str) -> Result<(), AppError> {
        validate_operation_id(id)?;
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cancellation) = active
            .requests
            .get(&ActiveReplayId::Operation(id.to_owned()))
        {
            cancellation.cancel();
        }
        if !active.canceled.iter().any(|item| item == id) {
            active.canceled.push_front(id.to_owned());
            active.canceled.truncate(RECENT_CANCELLATIONS);
        }
        Ok(())
    }
    pub(crate) fn cancel_all(&self) {
        // Only the admission guard can release its ID. An older guard must not
        // unregister a replacement while the canceled send is still unwinding.
        let cancellations = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .requests
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for cancellation in cancellations {
            cancellation.cancel();
        }
    }

    #[cfg(test)]
    pub(crate) async fn execute(
        &self,
        service: &ApplicationSessionService,
        input: ComposerRequest,
        body: Option<ReplayInput>,
        source: Option<ComposerOrigin>,
        redact: bool,
    ) -> Result<ComposerResult, AppError> {
        let admission = self.admit();
        self.execute_admitted(
            service,
            input,
            body,
            source,
            redact,
            &admission.cancellation,
            ReplayScope::Desktop,
        )
        .await
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    pub(crate) async fn execute_admitted(
        &self,
        service: &ApplicationSessionService,
        input: ComposerRequest,
        body: Option<ReplayInput>,
        source: Option<ComposerOrigin>,
        redact: bool,
        cancellation: &ExchangeCancellation,
        scope: ReplayScope,
    ) -> Result<ComposerResult, AppError> {
        check_canceled(cancellation)?;
        let began = std::time::Instant::now();
        if input.body_source.is_some() != body.is_some() {
            return Err(AppError::new(
                ErrorCategory::Unavailable,
                "A complete streamed request body is required",
                true,
            ));
        }
        let executor = self.executor.clone().ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "no route-aware replay executor is configured",
                false,
            )
        })?;
        let performance = transmog_core::performance::PerformanceRecorder::new(
            std::time::SystemTime::now(),
            std::time::Instant::now(),
        );
        let executor = executor
            .with_performance(performance.clone())
            .unwrap_or(executor);
        let (mut request, target) = build_request(&input, scope)?;
        let mut request_source: Arc<dyn crate::body_store::SavedBodySource> = Arc::new(
            crate::composer_response::ResponseBytes(request.body.clone()),
        );
        let executor: Arc<dyn ReplayExecutor> = if let Some(body) = body {
            let snapshot = match body {
                ReplayInput::Captured(input) => {
                    input
                        .into_replay_snapshot(cancellation.clone(), u64::MAX)
                        .await?
                }
                ReplayInput::File(file, length) => {
                    crate::replay_context::snapshot_file(file, length, cancellation.clone()).await?
                }
            };
            let length = snapshot.0.len() as u64;
            let reader = snapshot.0.reader(0);
            request_source = Arc::new(snapshot);
            request.headers.remove_all("content-length");
            request.headers.push(
                HeaderField::try_new("Content-Length", length.to_string()).expect("decimal length"),
            );
            Arc::new(StreamReplayExecutor {
                inner: executor,
                body: Mutex::new(Some((Box::new(reader), length))),
            })
        } else {
            executor
        };
        let method = request.method.clone();
        let prepared = crate::composer_response::ComposerResponse::prepare(service)?;
        let head = RequestHead {
            method: request.method.clone(),
            target: request.target.clone(),
            headers: request.headers.clone(),
            source_version: HttpLegVersion::Http1,
        };
        let started_at = std::time::SystemTime::now();
        let response = service
            .replay(executor, request, scope.limits(), cancellation)
            .await
            .map_err(|error| {
                use std::fmt::Write as _;
                let mut error = replay_error(&error);
                if let Some(tls) = performance
                    .snapshot()
                    .transports
                    .iter()
                    .rev()
                    .find_map(|transport| transport.tls.as_ref())
                {
                    if let Some(status) = tls.details.get("Client certificate") {
                        let _ = write!(error.message, ". Client certificate: {status}");
                    }
                    if let Some(required) = tls.details.get("Client certificate requirement") {
                        let _ = write!(error.message, ". {required}");
                    }
                }
                error
            })?;
        check_canceled(cancellation)?;
        let elapsed_ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut submitted = input;
        submitted.acknowledge_non_idempotent = false;
        submitted.acknowledge_credentials = false;
        let (retained, detail) = crate::composer_response::ComposerResponse::retain(
            prepared,
            head,
            &response,
            started_at,
            redact,
            source.clone(),
            performance.snapshot(),
            request_source,
            Some(submitted),
        )?;
        let id = self.record(
            scope,
            retained.clone(),
            method,
            target,
            response.status,
            source.clone(),
            elapsed_ms,
            response.body.len() as u64,
        );
        let (body, body_is_hex, truncated) = body_preview(&response.body);
        Ok(ComposerResult {
            detail,
            traffic_entry_id: None,
            traffic_error: None,
            id,
            status: response.status,
            headers: retained.direct_headers(),
            body,
            body_is_hex,
            truncated,
            attribution: retained.attribution(),
            source,
            elapsed_ms,
            response_body_bytes: response.body.len() as u64,
            sent_request: retained.sent_request(),
        })
    }
}

pub(crate) struct ActiveReplay {
    id: ActiveReplayId,
    registry: Arc<Mutex<ActiveReplays>>,
    pub(crate) cancellation: ExchangeCancellation,
}
impl Drop for ActiveReplay {
    fn drop(&mut self) {
        self.cancellation.cancel();
        let mut registry = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.requests.remove(&self.id);
        if let ActiveReplayId::Operation(id) = &self.id
            && !registry.canceled.contains(id)
        {
            registry.canceled.push_front(id.clone());
            registry.canceled.truncate(RECENT_CANCELLATIONS);
        }
    }
}

fn validate_operation_id(id: &str) -> Result<(), AppError> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "Choose a unique Composer send identifier",
            false,
        ));
    }
    Ok(())
}

pub(crate) fn check_canceled(cancellation: &ExchangeCancellation) -> Result<(), AppError> {
    if cancellation.is_cancelled() {
        return Err(AppError::new(
            ErrorCategory::Unavailable,
            "Composer send canceled; the server may already have received the request",
            false,
        ));
    }
    Ok(())
}

fn history_expired() -> AppError {
    AppError::new(
        ErrorCategory::Unavailable,
        "This replay is no longer retained. Send the current draft again to inspect a new result",
        false,
    )
}

fn replay_error(error: &transmog_session::ReplayError) -> AppError {
    use transmog_session::ReplayError;
    let category = match error {
        ReplayError::NonIdempotentNotAcknowledged
        | ReplayError::CredentialsNotAcknowledged
        | ReplayError::InvalidMethod
        | ReplayError::InvalidTarget
        | ReplayError::InvalidTimeout => ErrorCategory::InvalidInput,
        ReplayError::RequestBodyExceeded { .. }
        | ReplayError::ResponseBodyExceeded { .. }
        | ReplayError::HeaderBytesExceeded { .. }
        | ReplayError::HeaderCountExceeded { .. } => ErrorCategory::Limit,
        _ => ErrorCategory::Unavailable,
    };
    AppError::new(
        category,
        error.to_string(),
        category == ErrorCategory::Unavailable,
    )
}

struct ReplayProducer(tokio::task::JoinHandle<()>, ExchangeCancellation);
impl Drop for ReplayProducer {
    fn drop(&mut self) {
        self.1.cancel();
        self.0.abort();
    }
}

pub(crate) enum ReplayInput {
    Captured(Box<crate::request_actions::RequestFile>),
    File(std::fs::File, u64),
}

type ReplayReader = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

struct StreamReplayExecutor {
    inner: Arc<dyn ReplayExecutor>,
    body: Mutex<Option<(ReplayReader, u64)>>,
}
impl ReplayExecutor for StreamReplayExecutor {
    fn execute_file(
        &self,
        request: ValidatedReplayRequest,
        file: std::fs::File,
        length: u64,
        cancellation: ExchangeCancellation,
    ) -> BoxReplayFuture<'_> {
        self.inner.execute_file(request, file, length, cancellation)
    }
    fn execute(
        &self,
        request: ValidatedReplayRequest,
        cancellation: ExchangeCancellation,
    ) -> BoxReplayFuture<'_> {
        let body = self
            .body
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match body {
            Some((reader, length)) => {
                self.inner
                    .execute_stream(request, reader, length, cancellation)
            }
            None => Box::pin(async {
                Err(ReplayExecutionError::new(
                    "replay body was already consumed",
                ))
            }),
        }
    }
}

/// Canonical TLS-verifying HTTP replay executor.
#[derive(Clone)]
pub struct SystemReplayExecutor {
    force_http3: bool,
    transports: Arc<Mutex<ReplayTransports>>,
    performance: Option<transmog_core::performance::PerformanceRecorder>,
    mode: HyperEgressMode,
}

#[derive(Clone)]
struct ReplayTransports {
    blocked_profile: Option<String>,
    factory: UpstreamTlsContextFactory,
    client: HyperOriginClient,
    h3: Option<transmog_h3::H3OriginClient>,
    protocols: transmog_core::connection_policy::OutboundProtocolPolicy,
}

impl SystemReplayExecutor {
    fn request_transports(
        &self,
    ) -> Result<(HyperOriginClient, Option<transmog_h3::H3OriginClient>), ReplayExecutionError>
    {
        let transports = self
            .transports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(error) = transports.blocked_profile {
            return Err(ReplayExecutionError::new(error));
        }
        let client = transports.client.with_performance(self.performance.clone());
        let allowed = transports.protocols.snapshot();
        let h3 = transports
            .h3
            .map(|h3| h3.with_performance(self.performance.clone()))
            .filter(|_| self.force_http3 || (allowed.http3 && !allowed.http1 && !allowed.http2));
        Ok((client, h3))
    }

    /// Shares a certificate controller while keeping Composer's caller/run pool separate.
    /// # Errors
    /// Returns a bounded TLS client construction failure.
    pub fn with_client_certificate_resolver(
        self,
        resolver: Arc<dyn transmog_tls::client_authentication::ClientAuthenticationResolver>,
        caller: impl Into<String>,
    ) -> Result<Self, AppError> {
        let caller = caller.into();
        let mut transports = self
            .transports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        transports.factory = transports
            .factory
            .clone()
            .with_client_certificate_resolver(resolver.clone(), caller.clone());
        if let Some(h3) = &mut transports.h3 {
            *h3 = h3
                .clone()
                .with_client_certificate_resolver(resolver.clone(), caller.clone());
        }
        transports.client = transports
            .client
            .clone()
            .with_client_certificate_resolver(resolver, caller)
            .map_err(|_| {
                AppError::new(
                    ErrorCategory::Unavailable,
                    "Composer client certificate transport could not be created",
                    true,
                )
            })?;
        drop(transports);
        Ok(self)
    }
    /// Builds a replay executor from a snapshot of operating-system trust.
    ///
    /// # Errors
    /// Returns a bounded trust or TLS client construction failure.
    pub fn new(route: ProxyRoute) -> Result<Self, AppError> {
        let trust = Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "operating-system trust roots could not be loaded for replay",
                true,
            )
        })?);
        Self::with_tls_factory(
            route,
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
        )
    }
    /// Builds a Composer executor with an explicit embedding trust and certificate scope.
    /// # Errors
    /// Returns a bounded route or TLS client construction failure.
    pub fn with_tls_factory(
        route: ProxyRoute,
        factory: UpstreamTlsContextFactory,
    ) -> Result<Self, AppError> {
        let mode = match route {
            ProxyRoute::Auto | ProxyRoute::Http3 => HyperEgressMode::Auto,
            ProxyRoute::Http1 => HyperEgressMode::Http1Only,
            ProxyRoute::Http2 => HyperEgressMode::Http2Only,
        };
        let protocols = transmog_core::connection_policy::OutboundProtocolPolicy::default();
        let client = HyperOriginClient::with_connection_policy(
            &factory,
            HappyEyeballsConfig::default(),
            protocols.clone(),
        )
        .map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "canonical replay TLS client could not be created",
                true,
            )
        })?;
        Ok(Self {
            force_http3: matches!(route, ProxyRoute::Http3),
            performance: None,
            transports: Arc::new(Mutex::new(ReplayTransports {
                blocked_profile: None,
                factory: factory.clone(),
                h3: matches!(route, ProxyRoute::Auto | ProxyRoute::Http3).then(|| {
                    transmog_h3::H3OriginClient::new(
                        factory,
                        transmog_h3::H3TransportLimits::default(),
                    )
                    .with_outbound_protocols(protocols.clone())
                }),
                client,
                protocols,
            })),
            mode,
        })
    }
}

impl ReplayExecutor for SystemReplayExecutor {
    fn defer_unavailable_network_profile(
        &self,
        profile: &crate::NetworkProfileSnapshot,
        error: &ReplayExecutionError,
    ) -> bool {
        if profile.settings.pki_metadata_file.is_none()
            || (!profile.settings.trust_anchor_ids
                && profile.settings.root_store == crate::RootStore::Os)
        {
            return false;
        }
        self.transports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .blocked_profile = Some(format!(
            "Network profile unavailable: {error}. Repair the PKI metadata file or choose another profile in Settings."
        ));
        true
    }
    fn prepare_network_profile(
        &self,
        profile: crate::NetworkProfileSnapshot,
    ) -> Result<Box<dyn FnOnce() + Send>, ReplayExecutionError> {
        let current = self
            .transports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let protocols = transmog_core::connection_policy::OutboundProtocolPolicy::new(
            profile.settings.protocols,
        );
        protocols.set_reuse_connections(profile.settings.reuse_connections);
        let factory = current
            .factory
            .with_network_profile(profile)
            .map_err(|error| ReplayExecutionError::new(error.to_string()))?;
        let client = HyperOriginClient::with_connection_policy(
            &factory,
            HappyEyeballsConfig::default(),
            protocols.clone(),
        )
        .map_err(|error| ReplayExecutionError::new(error.to_string()))?;
        let h3 = current.h3.map(|h3| {
            h3.with_tls_factory(factory.clone())
                .with_outbound_protocols(protocols.clone())
        });
        let next = ReplayTransports {
            blocked_profile: None,
            factory,
            client,
            h3,
            protocols,
        };
        let transports = Arc::clone(&self.transports);
        Ok(Box::new(move || {
            let old = std::mem::replace(
                &mut *transports
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                next,
            );
            if let Some(h3) = old.h3
                && let Ok(runtime) = tokio::runtime::Handle::try_current()
            {
                runtime.spawn(async move {
                    h3.retire_cached_connections().await;
                });
            }
        }))
    }
    fn with_performance(
        &self,
        recorder: transmog_core::performance::PerformanceRecorder,
    ) -> Option<Arc<dyn ReplayExecutor>> {
        let mut executor = self.clone();
        executor.performance = Some(recorder);
        Some(Arc::new(executor))
    }
    fn set_reuse_server_connections(&self, enabled: bool) {
        self.transports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .protocols
            .set_reuse_connections(enabled);
    }
    fn set_outbound_protocols(
        &self,
        allowed: transmog_core::connection_policy::AllowedHttpProtocols,
    ) {
        self.transports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .protocols
            .set(allowed);
    }
    fn execute_file(
        &self,
        request: ValidatedReplayRequest,
        file: std::fs::File,
        length: u64,
        cancellation: ExchangeCancellation,
    ) -> BoxReplayFuture<'_> {
        Box::pin(async move {
            if file
                .metadata()
                .map_err(|_| ReplayExecutionError::new("replay body metadata unavailable"))?
                .len()
                != length
            {
                return Err(ReplayExecutionError::new(
                    "replay body changed before sending",
                ));
            }
            self.execute_stream(
                request,
                Box::new(tokio::fs::File::from_std(file)),
                length,
                cancellation,
            )
            .await
        })
    }

    fn execute_stream(
        &self,
        request: ValidatedReplayRequest,
        mut reader: ReplayReader,
        length: u64,
        cancellation: ExchangeCancellation,
    ) -> BoxReplayFuture<'_> {
        let max_response_bytes = request.max_response_body_bytes();
        let transports = self.request_transports();
        let mode = self.mode;
        cancelable_replay(cancellation.clone(), async move {
            let (client, h3) = transports?;
            if cancellation.is_cancelled() {
                return Err(ReplayExecutionError::new("replay cancelled"));
            }
            let head = RequestHead {
                method: request.method().into(),
                target: request.target().clone(),
                headers: request.headers().clone(),
                source_version: HttpLegVersion::Http1,
            };
            let (sender, body) = BodyStream::channel(NonZeroUsize::new(2).expect("nonzero"));
            let producer_cancel = cancellation.clone();
            let producer = tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut sent = 0_u64;
                loop {
                    let mut bytes = vec![0; 64 * 1024];
                    let read = tokio::select! {()=producer_cancel.cancelled()=>return,read=reader.read(&mut bytes)=>read};
                    let frame = match read {
                        Ok(0) if sent == length => return,
                        Ok(count) if count > 0 && sent.saturating_add(count as u64) <= length => {
                            sent += count as u64;
                            bytes.truncate(count);
                            Ok(BodyFrame::Data(Bytes::from(bytes)))
                        }
                        _ => Err(BodyStreamError::Failed(
                            "Replay body could not be read completely or changed during sending"
                                .into(),
                        )),
                    };
                    let failed = frame.is_err();
                    if tokio::select! {()=producer_cancel.cancelled()=>true,result=sender.send(frame)=>result.is_err()}
                        || failed
                    {
                        return;
                    }
                }
            });
            let _producer = ReplayProducer(producer, cancellation);
            let peer_port = head.target.port;
            let request = StreamingRequest { head, body };
            let mut response = if let Some(h3) = h3 {
                h3.execute_duplex_streaming(
                    request,
                    peer_port,
                    max_response_bytes,
                    NonZeroUsize::new(2).expect("nonzero"),
                )
                .await
                .map_err(|_| {
                    ReplayExecutionError::new("canonical upstream streamed replay failed")
                })?
                .response
            } else {
                client
                    .execute_streaming(
                        request,
                        mode,
                        max_response_bytes,
                        NonZeroUsize::new(2).expect("nonzero"),
                        Duration::from_secs(10),
                    )
                    .await
                    .map_err(|_| {
                        ReplayExecutionError::new("canonical upstream streamed replay failed")
                    })?
            };
            let mut bytes = Vec::new();
            while let Some(frame) = response.body.recv().await {
                if let BodyFrame::Data(data) =
                    frame.map_err(|_| ReplayExecutionError::new("replay response body failed"))?
                {
                    bytes.extend_from_slice(&data);
                }
            }
            Ok(ReplayResponse {
                source_version: response.head.source_version,
                status: response.head.status,
                headers: response.head.headers,
                body: Bytes::from(bytes),
            })
        })
    }

    fn execute(
        &self,
        request: ValidatedReplayRequest,
        cancellation: ExchangeCancellation,
    ) -> BoxReplayFuture<'_> {
        let max_response_bytes = request.max_response_body_bytes();
        let transports = self.request_transports();
        let mode = self.mode;
        cancelable_replay(cancellation.clone(), async move {
            let (client, h3) = transports?;
            if cancellation.is_cancelled() {
                return Err(ReplayExecutionError::new("replay cancelled"));
            }
            let body = if request.body().is_empty() {
                Vec::new()
            } else {
                vec![BodyFrame::Data(request.body().clone())]
            };
            let request = CanonicalRequest {
                head: RequestHead {
                    method: request.method().to_owned(),
                    target: request.target().clone(),
                    headers: request.headers().clone(),
                    source_version: HttpLegVersion::Http1,
                },
                body,
            };
            let response = if let Some(h3) = h3 {
                let peer_port = request.head.target.port;
                h3.execute(request, peer_port, max_response_bytes)
                    .await
                    .map_err(|_| ReplayExecutionError::new("canonical upstream replay failed"))?
                    .response
            } else {
                client
                    .execute(request, mode, max_response_bytes, Duration::from_secs(10))
                    .await
                    .map_err(|_| ReplayExecutionError::new("canonical upstream replay failed"))?
            };
            let mut bytes = Vec::new();
            for frame in response.body {
                if let BodyFrame::Data(data) = frame {
                    bytes.extend_from_slice(&data);
                }
            }
            Ok(ReplayResponse {
                source_version: response.head.source_version,
                status: response.head.status,
                headers: response.head.headers,
                body: Bytes::from(bytes),
            })
        })
    }
}

fn cancelable_replay<'a>(
    cancellation: ExchangeCancellation,
    execution: impl std::future::Future<Output = Result<ReplayResponse, ReplayExecutionError>>
    + Send
    + 'a,
) -> BoxReplayFuture<'a> {
    Box::pin(async move {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(ReplayExecutionError::new("replay cancelled")),
            result = execution => result,
        }
    })
}

pub(crate) fn validate_stream_input(
    input: &ComposerRequest,
    scope: ReplayScope,
) -> Result<(), AppError> {
    build_request(input, scope)?
        .0
        .validate(scope.limits())
        .map(|_| ())
        .map_err(|error| AppError::new(ErrorCategory::InvalidInput, error.to_string(), false))
}

pub(crate) fn build_request(
    input: &ComposerRequest,
    scope: ReplayScope,
) -> Result<(ReplayRequest, String), AppError> {
    if scope == ReplayScope::Agent
        && (input.url.chars().count() > 8 * 1024 || input.body.chars().count() > 8 * 1024 * 1024)
    {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "The URL or body exceeds the agent replay input limit",
            false,
        ));
    }
    if input.body_source.is_some() && !input.body.is_empty() {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "Choose either a streamed body or an inline body",
            false,
        ));
    }
    let (target, label) = composer_target(&input.url)?;
    let mut headers = HeaderBlock::new();
    for header in &input.headers {
        headers.push(
            HeaderField::try_new(header.name.as_bytes(), header.value.as_bytes()).map_err(
                |_| {
                    AppError::new(
                        ErrorCategory::InvalidInput,
                        "composer contains an invalid header",
                        false,
                    )
                },
            )?,
        );
    }
    let body = if input.body_is_hex {
        parse_hex(&input.body)?
    } else {
        input.body.as_bytes().to_vec()
    };
    // The draft owns complete bytes; never reuse captured chunk framing or a
    // Content-Length that predates the user's edits. Preserve content coding.
    headers.remove_all("content-length");
    headers.remove_all("transfer-encoding");
    headers.push(
        HeaderField::try_new("Content-Length", body.len().to_string()).expect("decimal length"),
    );
    Ok((
        ReplayRequest {
            method: input.method.clone(),
            target,
            headers,
            body: Bytes::from(body),
            risk: if input.acknowledge_non_idempotent {
                ReplayRisk::AcknowledgeNonIdempotent
            } else {
                ReplayRisk::RejectNonIdempotent
            },
            credentials: if input.acknowledge_credentials {
                ReplayCredentialPolicy::ExplicitlyProvided
            } else {
                ReplayCredentialPolicy::Reject
            },
        },
        label,
    ))
}

fn composer_target(value: &str) -> Result<(Target, String), AppError> {
    let uri: Uri = value.parse().map_err(|_| {
        AppError::new(
            ErrorCategory::InvalidInput,
            "composer URL must be an absolute HTTP or HTTPS URL",
            false,
        )
    })?;
    let scheme = uri.scheme_str().unwrap_or_default();
    if !matches!(scheme, "http" | "https") {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "composer URL must use HTTP or HTTPS",
            false,
        ));
    }
    let authority = uri.authority().ok_or_else(|| {
        AppError::new(
            ErrorCategory::InvalidInput,
            "composer URL must include an authority",
            false,
        )
    })?;
    if authority.as_str().contains('@') {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "composer URL must not contain user information",
            false,
        ));
    }
    let explicit_port = authority.as_str().len() > authority.host().len();
    let port = if explicit_port {
        authority
            .port_u16()
            .filter(|port| *port != 0)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCategory::InvalidInput,
                    "composer URL port must be between 1 and 65535",
                    false,
                )
            })?
    } else if scheme == "https" {
        443
    } else {
        80
    };
    let path_and_query = uri
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    let (path, query) = path_and_query
        .split_once('?')
        .map_or((path_and_query, None), |(path, query)| (path, Some(query)));
    let host = authority
        .host()
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    let normalized_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let normalized_authority =
        if (scheme == "https" && port == 443) || (scheme == "http" && port == 80) {
            normalized_host
        } else {
            format!("{normalized_host}:{port}")
        };
    let target = Target {
        scheme: scheme.to_owned(),
        authority: normalized_authority.clone(),
        host,
        port,
        path: path.to_owned(),
        query: query.map(str::to_owned),
    };
    Ok((
        target,
        format!("{scheme}://{normalized_authority}{path_and_query}"),
    ))
}

fn parse_hex(value: &str) -> Result<Vec<u8>, AppError> {
    let compact = value
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect::<Vec<_>>();
    if compact.len() % 2 != 0 || !compact.iter().all(u8::is_ascii_hexdigit) {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "hexadecimal body is invalid",
            false,
        ));
    }
    compact
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|value| u8::from_str_radix(value, 16).ok())
                .ok_or_else(|| {
                    AppError::new(
                        ErrorCategory::InvalidInput,
                        "hexadecimal body is invalid",
                        false,
                    )
                })
        })
        .collect()
}

fn body_preview(bytes: &[u8]) -> (String, bool, bool) {
    const PREVIEW_LIMIT: usize = 64 * 1024;
    if let Some(text) = crate::inspector::printable(bytes) {
        let preview: String = text.chars().take(PREVIEW_LIMIT).collect();
        let truncated = preview.len() < bytes.len();
        (preview, false, truncated)
    } else {
        let preview = &bytes[..bytes.len().min(PREVIEW_LIMIT)];
        (
            crate::inspector::hex_text(preview),
            true,
            preview.len() < bytes.len(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoExecutor;

    fn draft() -> ComposerRequest {
        ComposerRequest {
            method: "PUT".into(),
            url: "https://example.invalid/history".into(),
            headers: Vec::new(),
            body: "original".into(),
            body_source: None,
            source_entry_id: None,
            body_is_hex: false,
            acknowledge_non_idempotent: false,
            acknowledge_credentials: false,
        }
    }

    #[test]
    fn public_operation_ids_cannot_collide_with_or_cancel_automatic_sends() {
        let manager = ComposerManager::new(None);
        let native = manager.admit();
        let operation_id = match &native.id {
            ActiveReplayId::Native(id) => format!("native-{id}"),
            ActiveReplayId::Operation(_) => {
                panic!("Automatic admission needs an internal identity")
            }
        };
        let explicit = manager.admit_operation(operation_id.clone()).unwrap();
        manager.cancel(&operation_id).unwrap();
        assert!(explicit.cancellation.is_cancelled());
        assert!(!native.cancellation.is_cancelled());
        drop(native);
        assert_eq!(manager.active.lock().unwrap().requests.len(), 1);
        drop(explicit);
        let automatic = manager.admit();
        let next_id = match &automatic.id {
            ActiveReplayId::Native(id) => format!("native-{id}"),
            ActiveReplayId::Operation(_) => {
                panic!("Automatic admission needs an internal identity")
            }
        };
        manager.cancel(&next_id).unwrap();
        assert!(!automatic.cancellation.is_cancelled());
        assert!(
            manager
                .admit_operation(next_id)
                .unwrap()
                .cancellation
                .is_cancelled()
        );
        drop(automatic);
        assert_eq!(manager.active.lock().unwrap().canceled.len(), 2);
        let later = manager.admit();
        manager.cancel_all();
        assert!(later.cancellation.is_cancelled());
    }

    #[test]
    fn cancel_all_keeps_operation_ids_reserved_until_the_send_exits() {
        let owner = ComposerManager::new(None);
        let send = owner.admit_operation("in-flight".into()).unwrap();
        owner.cancel_all();
        assert!(send.cancellation.is_cancelled());
        assert!(owner.admit_operation("in-flight".into()).is_err());
        drop(send);
        let retry = owner.admit_operation("in-flight".into()).unwrap();
        assert!(retry.cancellation.is_cancelled());
    }

    #[test]
    fn cancellation_before_admission_is_bounded_and_window_scoped() {
        let owner = ComposerManager::new(None);
        let other = owner.fork();
        owner.cancel("early-send").unwrap();
        assert!(
            owner
                .admit_operation("early-send".into())
                .unwrap()
                .cancellation
                .is_cancelled()
        );
        let unrelated = other.admit_operation("early-send".into()).unwrap();
        assert!(!unrelated.cancellation.is_cancelled());
        let active = owner.admit_operation("active-send".into()).unwrap();
        assert!(owner.admit_operation("active-send".into()).is_err());
        owner.cancel("active-send").unwrap();
        assert!(active.cancellation.is_cancelled());
        assert!(!unrelated.cancellation.is_cancelled());
        for index in 0..RECENT_CANCELLATIONS * 2 {
            owner.cancel(&format!("unused-{index}")).unwrap();
        }
        assert_eq!(
            owner.active.lock().unwrap().canceled.len(),
            RECENT_CANCELLATIONS
        );
    }

    #[tokio::test]
    async fn cancellation_stops_in_flight_execution_and_early_cancel_prevents_send() {
        struct WaitingExecutor(Arc<tokio::sync::Notify>);
        impl ReplayExecutor for WaitingExecutor {
            fn execute(
                &self,
                _: ValidatedReplayRequest,
                _: ExchangeCancellation,
            ) -> BoxReplayFuture<'_> {
                self.0.notify_one();
                Box::pin(std::future::pending())
            }
            fn execute_file(
                &self,
                _: ValidatedReplayRequest,
                _: std::fs::File,
                _: u64,
                _: ExchangeCancellation,
            ) -> BoxReplayFuture<'_> {
                Box::pin(std::future::pending())
            }
        }
        let started = Arc::new(tokio::sync::Notify::new());
        let app = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(WaitingExecutor(started.clone()))),
            ..Default::default()
        })
        .unwrap();
        app.cancel_composer("early").unwrap();
        assert!(
            app.execute_composer_operation(draft(), Some("early".into()))
                .await
                .unwrap_err()
                .message
                .contains("canceled")
        );
        let sending = app.clone();
        let work = tokio::spawn(async move {
            sending
                .execute_composer_operation(draft(), Some("running".into()))
                .await
        });
        started.notified().await;
        app.cancel_composer("running").unwrap();
        let error = tokio::time::timeout(Duration::from_secs(1), work)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.message.contains("canceled"));
        assert!(error.message.contains("server may already"));
        assert_eq!(app.composer_history(), []);
    }

    #[tokio::test]
    async fn history_preserves_submitted_draft_and_prepared_framing_with_full_bytes() {
        let app = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let mut preferences = app.product_state();
        preferences.privacy.redact_sensitive_headers = false;
        app.save_product_state(preferences).unwrap();
        let input = ComposerRequest {
            method: "POST".into(),
            headers: vec![
                ComposerHeader {
                    name: "Content-Length".into(),
                    value: "999".into(),
                },
                ComposerHeader {
                    name: "Transfer-Encoding".into(),
                    value: "chunked".into(),
                },
                ComposerHeader {
                    name: "X-Duplicate".into(),
                    value: "one".into(),
                },
                ComposerHeader {
                    name: "X-Duplicate".into(),
                    value: "two".into(),
                },
            ],
            body: "00 ff 3c".into(),
            body_is_hex: true,
            acknowledge_non_idempotent: true,
            ..draft()
        };
        let result = app.execute_composer(input.clone()).await.unwrap();
        assert_eq!(result.response_body_bytes, 3);
        assert_eq!(result.sent_request.evidence, "reconstructed");
        let retained = app.composer.response(&result.detail.id).unwrap();
        let prepared = &retained.snapshot.request_heads[0].head.headers;
        assert_eq!(
            prepared.values("content-length").next(),
            Some(b"3".as_slice())
        );
        assert!(prepared.values("transfer-encoding").next().is_none());
        let restored = app.composer_history_request(result.id).unwrap();
        assert_eq!(restored.request.headers, input.headers);
        assert_eq!(restored.request.body, input.body);
        assert!(restored.request.body_is_hex);
        assert!(!restored.request.acknowledge_non_idempotent);
        assert!(!restored.request.acknowledge_credentials);
        assert_eq!(restored.body_bytes, Some(3));
        let large = ComposerRequest {
            body: "x".repeat(200_000),
            ..draft()
        };
        let later = app.execute_composer(large.clone()).await.unwrap();
        assert!(later.truncated);
        assert_eq!(
            app.composer_history_request(later.id).unwrap().request.body,
            large.body
        );
        assert_eq!(
            app.composer_history_result(result.id).unwrap().detail.id,
            result.detail.id
        );
        assert!(app.composer_history().iter().all(|row| row.retained));
    }

    #[tokio::test]
    async fn history_respects_header_redaction_and_explains_missing_credentials() {
        let app = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let mut preferences = app.product_state();
        preferences.privacy.redact_sensitive_headers = true;
        app.save_product_state(preferences).unwrap();
        let request = ComposerRequest {
            headers: vec![
                ComposerHeader {
                    name: "Authorization".into(),
                    value: "Bearer private-token".into(),
                },
                ComposerHeader {
                    name: "X-Keep".into(),
                    value: "public".into(),
                },
            ],
            acknowledge_credentials: true,
            ..draft()
        };
        let sent = app.execute_composer(request).await.unwrap();
        let restored = app.composer_history_request(sent.id).unwrap();
        assert!(!restored.request.acknowledge_credentials);
        assert_eq!(
            restored.request.headers,
            [ComposerHeader {
                name: "X-Keep".into(),
                value: "public".into()
            }]
        );
        assert!(
            restored
                .notices
                .iter()
                .any(|notice| notice.contains("redacted") && notice.contains("omitted"))
        );
        let serialized = serde_json::to_string(&restored).unwrap();
        assert!(!serialized.contains("private-token"));
        let retained = app.composer.response(&sent.detail.id).unwrap();
        assert!(
            retained.snapshot.request_heads[0]
                .head
                .headers
                .iter()
                .find(|header| header.name_eq("authorization"))
                .unwrap()
                .is_redacted()
        );
    }

    #[tokio::test]
    async fn freezing_incomplete_request_preserves_unavailable_replay_body() {
        use transmog_core::observe::ExchangeBoundary;
        let app = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let input = draft();
        let sent = app.execute_composer(input.clone()).await.unwrap();
        let retained = app.composer.response(&sent.detail.id).unwrap();
        retained.store.register_saved(
            retained.snapshot.exchange_id,
            ExchangeBoundary::ClientRequest,
            &retained.snapshot.request_heads[0].head.headers,
            None,
            Arc::new(crate::composer_response::ResponseBytes(Bytes::from_static(
                b"prefix",
            ))),
            100,
            false,
        );
        let frozen = crate::replay_context::freeze_exchange(
            retained.snapshot.clone(),
            &retained.store,
            None,
            input,
            false,
        )
        .unwrap();
        let body = frozen
            .store
            .metadata(frozen.snapshot.exchange_id)
            .into_iter()
            .find(|body| body.boundary == "client-request")
            .unwrap();
        assert_eq!(body.retained_bytes, 6);
        assert_eq!(body.observed_bytes, 100);
        assert_ne!(body.availability, crate::BodyAvailability::Complete);
        assert!(
            crate::request_actions::prepare_snapshot_file(&frozen.snapshot, Some(&frozen.store))
                .is_err()
        );
    }

    #[tokio::test]
    async fn oversized_replay_keeps_complete_evidence_without_replacing_earlier_results() {
        #[derive(Debug)]
        struct LargeSource;
        impl crate::body_store::SavedBodySource for LargeSource {
            fn open(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
                Ok(Box::new(std::io::empty()))
            }
            fn length(&self) -> Option<u64> {
                Some(256 * 1024 * 1024 + 1)
            }
        }
        let app = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let sent = app.execute_composer(draft()).await.unwrap();
        let request = build_request(&draft(), ReplayScope::Desktop).unwrap().0;
        let (retained, detail) = crate::composer_response::ComposerResponse::retain(
            crate::composer_response::ComposerResponse::prepare(&app.service).unwrap(),
            RequestHead {
                method: request.method,
                target: request.target,
                headers: request.headers,
                source_version: HttpLegVersion::Http1,
            },
            &ReplayResponse {
                source_version: HttpLegVersion::Http1,
                status: 200,
                headers: HeaderBlock::new(),
                body: Bytes::new(),
            },
            std::time::SystemTime::now(),
            false,
            None,
            transmog_core::performance::PerformanceRecorder::new(
                std::time::SystemTime::now(),
                std::time::Instant::now(),
            )
            .snapshot(),
            Arc::new(LargeSource),
            None,
        )
        .unwrap();
        let id = app.composer.record(
            ReplayScope::Desktop,
            retained,
            "GET".into(),
            draft().url,
            200,
            None,
            0,
            0,
        );
        assert!(app.composer.response(&sent.detail.id).is_some());
        assert_eq!(app.composer_history().len(), 2);
        assert_eq!(
            app.composer_history_result(id).unwrap().detail.id,
            detail.id
        );
        assert!(
            detail
                .stored_bodies
                .iter()
                .any(|body| body.retained_bytes > 256 * 1024 * 1024)
        );
    }

    #[tokio::test]
    async fn desktop_accepts_large_inline_requests_responses_and_headers_while_agents_stay_bounded()
    {
        let app = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let mut request = draft();
        request.body = "x".repeat(16 * 1024 * 1024 + 1);
        request.body_is_hex = false;
        assert!(
            app.execute_agent_request(request.clone(), false)
                .await
                .is_err()
        );
        request.url.push_str(&"x".repeat(9000));
        let long_url = ComposerRequest {
            url: request.url.clone(),
            ..draft()
        };
        assert!(app.validate_agent_request(&long_url, false).is_err());
        for _ in 0..130 {
            request.headers.push(ComposerHeader {
                name: "X-Test".into(),
                value: "v".repeat(600),
            });
        }
        let sent = app.execute_composer(request.clone()).await.unwrap();
        assert_eq!(sent.response_body_bytes, request.body.len() as u64);
        assert_eq!(
            app.composer_history_request(sent.id).unwrap().request.body,
            request.body
        );
    }

    #[tokio::test]
    async fn streamed_history_replays_frozen_bytes_after_source_file_changes() {
        struct FileEcho;
        impl ReplayExecutor for FileEcho {
            fn execute(
                &self,
                request: ValidatedReplayRequest,
                cancellation: ExchangeCancellation,
            ) -> BoxReplayFuture<'_> {
                EchoExecutor.execute(request, cancellation)
            }
            fn execute_file(
                &self,
                _: ValidatedReplayRequest,
                _: std::fs::File,
                _: u64,
                _: ExchangeCancellation,
            ) -> BoxReplayFuture<'_> {
                panic!("Composer must send the frozen stream")
            }
            fn execute_stream(
                &self,
                _: ValidatedReplayRequest,
                mut reader: ReplayReader,
                length: u64,
                _: ExchangeCancellation,
            ) -> BoxReplayFuture<'_> {
                Box::pin(async move {
                    use tokio::io::AsyncReadExt as _;
                    let mut bytes = Vec::new();
                    reader.read_to_end(&mut bytes).await.unwrap();
                    assert_eq!(bytes.len() as u64, length);
                    Ok(ReplayResponse {
                        source_version: HttpLegVersion::Http1,
                        status: 200,
                        headers: HeaderBlock::new(),
                        body: Bytes::from(bytes),
                    })
                })
            }
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("body.bin");
        std::fs::write(&path, [0, 255, 3, 4]).unwrap();
        let app = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(FileEcho)),
            ..Default::default()
        })
        .unwrap();
        let input = ComposerRequest {
            body: String::new(),
            body_source: Some(ComposerBodySource::File {
                path: path.to_string_lossy().into_owned(),
            }),
            ..draft()
        };
        let first = app.execute_composer(input).await.unwrap();
        std::fs::write(&path, b"changed").unwrap();
        let restored = app.composer_history_request(first.id).unwrap();
        assert!(
            matches!(restored.request.body_source, Some(ComposerBodySource::Captured { ref entry_id }) if entry_id == &first.detail.id)
        );
        let second = app.execute_composer(restored.request).await.unwrap();
        assert_eq!(second.body, "00 ff 03 04");
        std::fs::remove_file(path).unwrap();
        let restored = app.composer_history_request(first.id).unwrap();
        assert_eq!(
            app.execute_composer(restored.request).await.unwrap().body,
            second.body
        );
        let subject = |id| crate::comparison::ComparisonSubject::Exchange {
            id,
            request_boundary: "client-request".into(),
            response_boundary: "client-response".into(),
        };
        let compared = app
            .compare_evidence(
                crate::comparison::ComparisonRequest {
                    operation_id: "retained-replay-comparison".into(),
                    left: subject(first.detail.id.clone()),
                    right: subject(second.detail.id.clone()),
                    options: crate::comparison::ComparisonOptions::default(),
                },
                [None, None],
            )
            .await
            .unwrap();
        assert!(
            compared
                .rows
                .iter()
                .any(|row| row.field == "Exact body representation"
                    && row.state == crate::comparison::ComparisonState::Equal)
        );
        assert!(!app.comparison_stale(&compared.id).unwrap());
    }

    #[tokio::test]
    async fn save_holds_published_replays_through_history_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let app = crate::Application::new(crate::AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                root.path().join("bodies"),
            )),
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let mut request = draft();
        request.body = "616263".into();
        request.body_is_hex = true;
        let first = app
            .execute_composer_in_traffic(request.clone(), None)
            .await
            .unwrap();
        let id = first.traffic_entry_id.unwrap();
        app.execute_composer_in_traffic(request, None)
            .await
            .unwrap();
        let writer = app.clone();
        let held = id.clone();
        let result = app
            .save_traffic_trace_with_progress(
                root.path().join("history.tmcap"),
                crate::TraceSaveOptions::default(),
                Arc::new(move |progress| {
                    if progress.phase == "writing" && progress.completed == 0 {
                        assert!(writer.composer.sample_history(u64::MAX, 10));
                        assert!(writer.session_detail(&held).is_ok());
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(result.entries, 2);
        assert_eq!(result.incomplete_bodies, 0);
        assert!(app.session_detail(&id).is_err());
    }

    #[tokio::test]
    async fn overlapping_exports_keep_a_replay_until_the_last_writer_finishes() {
        let root = tempfile::tempdir().unwrap();
        let app = crate::Application::new(crate::AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                root.path().join("bodies"),
            )),
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let first = app
            .execute_composer_in_traffic(draft(), None)
            .await
            .unwrap();
        let id = first.traffic_entry_id.unwrap();
        app.execute_composer_in_traffic(draft(), None)
            .await
            .unwrap();
        let store = app.body_store().unwrap();
        let export = || {
            crate::trace_save::export_sessions(
                &app,
                store,
                None,
                &crate::trace_save::SaveScope::Workspace,
            )
        };
        let (first_save, _) = export();
        assert!(app.composer.sample_history(u64::MAX, 1));
        assert!(app.composer_history_request(first.id).is_err());
        let (second_save, sessions) = export();
        assert_eq!(sessions.len(), 2);
        drop(first_save);
        assert!(app.prepare_response_file(&id, "client-response").is_ok());
        drop(second_save);
        assert!(app.session_detail(&id).is_err());
        assert_eq!(
            store.metadata(sessions[0].exchange_id),
            [] as [crate::StoredBodyMetadata; 0]
        );
    }

    #[tokio::test]
    async fn concurrent_agent_sends_keep_the_newest_history_ids() {
        let app = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let mut workers = Vec::new();
        for _ in 0..4 {
            let owner = app.clone();
            workers.push(tokio::task::spawn_blocking(move || {
                let runtime = tokio::runtime::Handle::current();
                for _ in 0..40 {
                    runtime
                        .block_on(owner.execute_agent_request(draft(), false))
                        .unwrap();
                }
            }));
        }
        for worker in workers {
            worker.await.unwrap();
        }
        let ids = app
            .composer_history()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, (61..=160).rev().collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn agent_retention_and_desktop_pressure_are_independent() {
        let app = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let first = app.execute_composer(draft()).await.unwrap();
        let agent = app.execute_agent_request(draft(), false).await.unwrap();
        for _ in 0..100 {
            app.execute_agent_request(draft(), false).await.unwrap();
        }
        assert!(app.composer_history_result(agent.id).is_err());
        assert!(app.composer_history_result(first.id).is_ok());
        assert_eq!(app.composer_history().len(), 101);

        app.composer
            .threshold
            .store(1, std::sync::atomic::Ordering::Release);
        let newest = app.execute_composer(draft()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while app.composer_history_result(first.id).is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(app.composer_history_result(newest.id).is_ok());
        assert_eq!(app.composer_history().len(), 101);
    }

    #[tokio::test]
    async fn pressure_retires_only_older_window_history_and_honors_close_capture() {
        let root = tempfile::tempdir().unwrap();
        let app = crate::Application::new(crate::AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                root.path().join("bodies"),
            )),
            replay_executor: Some(Arc::new(EchoExecutor)),
            ..Default::default()
        })
        .unwrap();
        let first = app
            .execute_composer_in_traffic(draft(), None)
            .await
            .unwrap();
        let traffic_id = first.traffic_entry_id.unwrap();
        let exchange = transmog_core::intercept::ExchangeId(
            crate::inspector::parse_session_id(&traffic_id).unwrap(),
        );
        let close_capture = app.prepare_workspace_live_capture();
        assert!(close_capture.has_traffic());
        let other = app
            .create_inspection_session(root.path().join("viewer"))
            .unwrap();
        for _ in 0..101 {
            other.execute_composer(draft()).await.unwrap();
        }
        let owner = &app.composer;
        assert_eq!(other.composer.history().len(), 101);
        assert!(!owner.sample_history(u64::MAX, 10));
        assert!(owner.history_request(first.id).is_ok());
        let latest = app
            .execute_composer_in_traffic(draft(), None)
            .await
            .unwrap();
        let mut preferences = app.product_state();
        preferences.privacy.buffer_limit = crate::BufferLimit::Memory;
        app.save_product_state(preferences.clone()).unwrap();
        assert!(!owner.sample_history(u64::MAX, 10));
        assert!(!other.composer.sample_history(u64::MAX, 10));
        preferences.privacy.buffer_limit = crate::BufferLimit::Automatic;
        app.save_product_state(preferences).unwrap();
        assert!(owner.sample_history(u64::MAX, 10));
        assert_eq!(owner.history().len(), 1);
        assert!(owner.history_request(latest.id).is_ok());
        assert!(owner.history_request(first.id).is_err());
        assert!(owner.history_result(first.id).is_err());
        assert!(owner.response(&first.detail.id).is_none());
        let accepted_capture = close_capture.with_current_composer_responses();
        drop(close_capture);
        let capture = accepted_capture
            .save(root.path().join("close.tmcap"))
            .await
            .unwrap();
        assert_eq!(capture.entries, 2);
        assert_eq!(capture.incomplete_bodies, 0);
        drop(accepted_capture);
        assert!(app.service.catalog().get(exchange).is_none());
        assert_eq!(
            app.body_store().unwrap().metadata(exchange),
            [] as [crate::StoredBodyMetadata; 0]
        );
        assert_eq!(other.composer.history().len(), 101);
    }

    impl ReplayExecutor for EchoExecutor {
        fn execute_file(
            &self,
            _request: ValidatedReplayRequest,
            _file: std::fs::File,
            _length: u64,
            _cancellation: ExchangeCancellation,
        ) -> BoxReplayFuture<'_> {
            Box::pin(async {
                Err(ReplayExecutionError::new(
                    "this test executor does not support file bodies",
                ))
            })
        }
        fn execute(
            &self,
            request: ValidatedReplayRequest,
            _cancellation: ExchangeCancellation,
        ) -> BoxReplayFuture<'_> {
            let body = request.body().clone();
            Box::pin(async move {
                Ok(ReplayResponse {
                    source_version: HttpLegVersion::Http1,
                    status: 201,
                    headers: HeaderBlock::new(),
                    body,
                })
            })
        }
    }

    #[tokio::test]
    async fn invalid_enabled_pki_file_does_not_activate_a_profile() {
        let application = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(
                SystemReplayExecutor::new(ProxyRoute::Http1).unwrap(),
            )),
            ..crate::AppConfig::default()
        })
        .unwrap();
        let before = application
            .product_state
            .snapshot()
            .preferences
            .network_profiles;
        let mut profile = crate::NetworkProfileSnapshot {
            id: "custom-invalid-pki".into(),
            name: "Invalid PKI".into(),
            ..Default::default()
        };
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("crs.pb");
        std::fs::write(&file, b"incomplete protobuf").unwrap();
        profile.settings.pki_metadata_file = Some(file.to_string_lossy().into_owned());
        assert!(
            application
                .save_network_profiles(
                    before.revision,
                    vec![profile.clone()],
                    Some(profile.id.clone())
                )
                .await
                .is_err()
        );
        assert_eq!(
            application
                .product_state
                .snapshot()
                .preferences
                .network_profiles,
            before
        );
        profile.settings.trust_anchor_ids = false;
        assert!(
            application
                .save_network_profiles(
                    before.revision,
                    vec![profile.clone()],
                    Some(profile.id.clone())
                )
                .await
                .is_err(),
            "Root store metadata must load even with IDs disabled"
        );
        profile.settings.root_store = crate::RootStore::Os;
        assert!(
            application
                .save_network_profiles(
                    before.revision,
                    vec![profile.clone()],
                    Some(profile.id.clone())
                )
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn missing_pki_file_after_restart_preserves_settings_and_blocks_sends_until_repaired() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let directory = tempfile::tempdir().unwrap();
        let preferences = directory.path().join("preferences.json");
        let file = directory.path().join("crs.pb");
        std::fs::write(
            &file,
            include_bytes!("../../../third_party/chromium-root-store/crs.pb"),
        )
        .unwrap();
        let make = || {
            crate::Application::new(crate::AppConfig {
                replay_executor: Some(Arc::new(
                    SystemReplayExecutor::new(ProxyRoute::Http1).unwrap(),
                )),
                product_state_path: Some(preferences.clone()),
                ..crate::AppConfig::default()
            })
            .unwrap()
        };
        let application = make();
        let mut profile = crate::NetworkProfileSnapshot {
            id: "custom-file".into(),
            name: "Local file".into(),
            ..Default::default()
        };
        profile.settings.pki_metadata_file = Some(file.to_string_lossy().into_owned());
        application
            .save_network_profiles(1, vec![profile], Some("custom-file".into()))
            .await
            .unwrap();
        drop(application);
        std::fs::remove_file(&file).unwrap();
        let reopened = make();
        let catalog = reopened
            .product_state
            .snapshot()
            .preferences
            .network_profiles;
        assert_eq!(catalog.active_profile.id, "custom-file");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let input = ComposerRequest {
            method: "GET".into(),
            url: format!("http://{}/", listener.local_addr().unwrap()),
            headers: vec![],
            body: String::new(),
            body_is_hex: false,
            body_source: None,
            source_entry_id: None,
            acknowledge_non_idempotent: false,
            acknowledge_credentials: false,
        };
        let error = reopened.execute_composer(input.clone()).await.unwrap_err();
        assert!(error.message.contains("Repair the PKI metadata file"));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        std::fs::write(
            &file,
            include_bytes!("../../../third_party/chromium-root-store/crs.pb"),
        )
        .unwrap();
        reopened
            .save_network_profiles(
                catalog.revision,
                catalog.custom_profiles,
                Some(catalog.active_profile.id),
            )
            .await
            .unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            assert!(socket.read(&mut bytes).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });
        assert_eq!(reopened.execute_composer(input).await.unwrap().body, "ok");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn composer_requires_explicit_risk_and_credentials_acknowledgements() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let manager = ComposerManager::new(Some(Arc::new(EchoExecutor)));
        let mut request = ComposerRequest {
            method: "POST".to_owned(),
            url: "https://example.test/path".to_owned(),
            headers: vec![ComposerHeader {
                name: "authorization".to_owned(),
                value: "secret".to_owned(),
            }],
            body: "hello".to_owned(),
            body_source: None,
            source_entry_id: None,
            body_is_hex: false,
            acknowledge_non_idempotent: false,
            acknowledge_credentials: false,
        };
        assert!(
            manager
                .execute(&service, request.clone(), None, None, true)
                .await
                .is_err()
        );
        request.acknowledge_non_idempotent = true;
        assert!(
            manager
                .execute(&service, request.clone(), None, None, true)
                .await
                .is_err()
        );
        request.acknowledge_credentials = true;
        let result = manager
            .execute(&service, request, None, None, true)
            .await
            .unwrap();
        assert_eq!(result.status, 201);
        assert_eq!(result.body, "hello");
        assert_eq!(manager.history().len(), 1);
    }

    async fn serve_binary_replay(
        listener: tokio::net::TcpListener,
        length: usize,
        response_length: usize,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap();
        assert!(head.starts_with("POST /edited HTTP/1.1"));
        let declared = head
            .lines()
            .find_map(|line| {
                line.split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();
        assert_eq!(declared, length);
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer explicit")
        );
        let mut read = 0;
        let mut chunk = vec![0; 32768];
        while read < length {
            let count = socket.read(&mut chunk).await.unwrap();
            assert!(count > 0);
            for (index, byte) in chunk[..count].iter().enumerate() {
                assert_eq!(*byte, u8::try_from((read + index) % 251).unwrap());
            }
            read += count;
        }
        socket
                .write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {response_length}\r\nConnection: close\r\n\r\n").as_bytes())
                .await
                .unwrap();
        socket
            .write_all(&vec![b'x'; response_length])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn file_replay_streams_large_binary_body_and_preserves_source_after_edits() {
        use std::io::{Seek, Write};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let length = 8 * 1024 * 1024 + 193;
        let response_length = 16 * 1024 * 1024 + 1;
        let server = tokio::spawn(serve_binary_replay(listener, length, response_length));
        let mut file = tempfile::tempfile().unwrap();
        let chunk = (0..65536)
            .map(|index| u8::try_from(index % 251).unwrap())
            .collect::<Vec<_>>();
        // Write the position-dependent pattern without retaining the whole body.
        for offset in (0..length).step_by(chunk.len()) {
            let chunk = (offset..(offset + 65536).min(length))
                .map(|index| u8::try_from(index % 251).unwrap())
                .collect::<Vec<_>>();
            file.write_all(&chunk).unwrap();
        }
        file.rewind().unwrap();
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let manager = ComposerManager::new(Some(Arc::new(
            SystemReplayExecutor::new(ProxyRoute::Http1).unwrap(),
        )));
        let origin = ComposerOrigin {
            entry_id: "00000000000000000000000000000001".into(),
            trace_id: Some("trace-original".into()),
            trace_name: Some("original.tmcap".into()),
            original_id: Some("17".into()),
        };
        let input = ComposerRequest {
            method: "POST".into(),
            url: format!("http://{address}/edited"),
            headers: vec![ComposerHeader {
                name: "Authorization".into(),
                value: "Bearer explicit".into(),
            }],
            body: String::new(),
            body_is_hex: false,
            body_source: Some(ComposerBodySource::Captured {
                entry_id: origin.entry_id.clone(),
            }),
            source_entry_id: Some(origin.entry_id.clone()),
            acknowledge_non_idempotent: true,
            acknowledge_credentials: true,
        };
        let result = manager
            .execute(
                &service,
                input,
                Some(ReplayInput::File(file, u64::try_from(length).unwrap())),
                Some(origin.clone()),
                true,
            )
            .await
            .unwrap();
        assert_eq!(result.response_body_bytes, response_length as u64);
        assert!(result.truncated);
        assert_eq!(
            manager
                .history_result(result.id)
                .unwrap()
                .response_body_bytes,
            response_length as u64
        );
        assert_eq!(result.source, Some(origin.clone()));
        assert_eq!(manager.history()[0].source, Some(origin));
        assert!(manager.history()[0].target.ends_with("/edited"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn composer_profile_changes_retire_cached_sockets_and_block_new_work() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = origin.local_addr().unwrap();
        let arrived = Arc::new(tokio::sync::Notify::new());
        let server_arrived = arrived.clone();
        let (finish, waiting) = tokio::sync::oneshot::channel();
        let (release, retained) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = origin.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            server_arrived.notify_one();
            waiting.await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            let _ = retained.await;
            drop(socket);
        });
        let root = tempfile::tempdir().unwrap();
        let preferences = root.path().join("preferences.json");
        let application = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(
                SystemReplayExecutor::new(ProxyRoute::Http1).unwrap(),
            )),
            product_state_path: Some(preferences.clone()),
            ..crate::AppConfig::default()
        })
        .unwrap();
        let input = ComposerRequest {
            method: "GET".into(),
            url: format!("http://{address}/"),
            headers: vec![],
            body: String::new(),
            body_is_hex: false,
            body_source: None,
            source_entry_id: None,
            acknowledge_non_idempotent: false,
            acknowledge_credentials: false,
        };
        let sending = application.clone();
        let in_flight = input.clone();
        let active = tokio::spawn(async move { sending.execute_composer(in_flight).await });
        arrived.notified().await;
        let mut profile = crate::NetworkProfileSnapshot {
            id: "custom-blocked".into(),
            name: "Blocked".into(),
            ..Default::default()
        };
        profile.settings.protocols = transmog_core::connection_policy::AllowedHttpProtocols {
            http1: false,
            http2: false,
            http3: false,
        };
        application
            .save_network_profiles(1, vec![profile], Some("custom-blocked".into()))
            .await
            .unwrap();
        finish.send(()).unwrap();
        assert_eq!(active.await.unwrap().unwrap().body, "ok");
        assert!(application.execute_composer(input.clone()).await.is_err());
        release.send(()).unwrap();
        server.await.unwrap();
        let denied_origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let denied = ComposerRequest {
            url: format!("http://{}/", denied_origin.local_addr().unwrap()),
            ..input
        };
        assert!(application.execute_composer(denied.clone()).await.is_err());
        let reopened = crate::Application::new(crate::AppConfig {
            replay_executor: Some(Arc::new(
                SystemReplayExecutor::new(ProxyRoute::Http1).unwrap(),
            )),
            product_state_path: Some(preferences),
            ..crate::AppConfig::default()
        })
        .unwrap();
        assert!(reopened.execute_composer(denied).await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), denied_origin.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn unsupported_executor_rejects_file_body_instead_of_sending_empty_bytes() {
        use std::io::{Seek, Write};
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"body").unwrap();
        file.rewind().unwrap();
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let manager = ComposerManager::new(Some(Arc::new(EchoExecutor)));
        let input = ComposerRequest {
            method: "PUT".into(),
            url: "https://example.invalid/".into(),
            headers: vec![],
            body: String::new(),
            body_is_hex: false,
            body_source: Some(ComposerBodySource::File {
                path: "unused".into(),
            }),
            source_entry_id: None,
            acknowledge_non_idempotent: false,
            acknowledge_credentials: false,
        };
        let error = manager
            .execute(
                &service,
                input,
                Some(ReplayInput::File(file, 4)),
                None,
                true,
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not support streamed request bodies")
        );
        assert_eq!(manager.history(), [] as [crate::ComposerSnapshot; 0]);
    }

    #[test]
    fn explicit_default_ports_are_normalized_before_replay_validation() {
        for url in [
            "https://placeholder.invalid:65536/",
            "https://placeholder.invalid:0/",
            "https://placeholder.invalid:invalid/",
        ] {
            assert!(composer_target(url).is_err());
        }
        for (url, authority, host) in [
            (
                "https://EXAMPLE.invalid:443/resource",
                "example.invalid",
                "example.invalid",
            ),
            (
                "http://example.invalid:80/resource",
                "example.invalid",
                "example.invalid",
            ),
            ("https://[::1]:443/resource", "[::1]", "::1"),
            (
                "https://example.invalid:8443/resource",
                "example.invalid:8443",
                "example.invalid",
            ),
        ] {
            let (target, _) = composer_target(url).unwrap();
            assert_eq!(target.authority, authority);
            assert_eq!(target.host, host);
            assert!(
                transmog_core::route::UpstreamDestination::from_target(&target)
                    .matches_target(&target)
            );
            ReplayRequest {
                method: "GET".into(),
                target,
                headers: HeaderBlock::default(),
                body: Bytes::new(),
                risk: ReplayRisk::RejectNonIdempotent,
                credentials: ReplayCredentialPolicy::Reject,
            }
            .validate(ReplayLimits::default())
            .unwrap();
        }
    }

    #[test]
    fn target_and_hex_validation_are_deterministic() {
        assert_eq!(parse_hex("00 ff 3c").unwrap(), [0, 255, 60]);
        assert!(parse_hex("0").is_err());
        let input = ComposerRequest {
            method: "GET".to_owned(),
            url: "relative".to_owned(),
            headers: vec![],
            body: String::new(),
            body_source: None,
            source_entry_id: None,
            body_is_hex: false,
            acknowledge_non_idempotent: false,
            acknowledge_credentials: false,
        };
        assert!(build_request(&input, ReplayScope::Desktop).is_err());
    }

    #[test]
    fn edited_encoded_request_repairs_framing_and_preserves_content_coding() {
        let input = ComposerRequest {
            method: "POST".into(),
            url: "https://example.invalid/".into(),
            headers: vec![
                ComposerHeader {
                    name: "Content-Length".into(),
                    value: "999".into(),
                },
                ComposerHeader {
                    name: "Transfer-Encoding".into(),
                    value: "chunked".into(),
                },
                ComposerHeader {
                    name: "Content-Encoding".into(),
                    value: "gzip".into(),
                },
            ],
            body: "00 ff 3c".into(),
            body_source: None,
            source_entry_id: None,
            body_is_hex: true,
            acknowledge_non_idempotent: true,
            acknowledge_credentials: false,
        };
        let (request, _) = build_request(&input, ReplayScope::Desktop).unwrap();
        assert_eq!(request.body.as_ref(), [0, 255, 60]);
        assert_eq!(
            request.headers.values("content-length").collect::<Vec<_>>(),
            [b"3".as_slice()]
        );
        assert!(request.headers.values("transfer-encoding").next().is_none());
        assert_eq!(
            request.headers.values("content-encoding").next(),
            Some(b"gzip".as_slice())
        );
    }
}
