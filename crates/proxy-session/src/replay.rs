use std::{future::Future, num::NonZeroUsize, pin::Pin, sync::Arc, time::Duration};

use bytes::Bytes;
use http::{Method, StatusCode, uri::PathAndQuery};
use thiserror::Error;
use tokio::time::timeout;
use transmog_core::{
    HeaderBlock, Target, intercept::ExchangeCancellation, route::UpstreamDestination,
};

/// Finite validation and execution limits for one replay request and response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReplayLimits {
    /// Maximum number of request or response header fields.
    pub max_header_fields: NonZeroUsize,
    /// Maximum aggregate request or response header name/value bytes.
    pub max_header_bytes: NonZeroUsize,
    /// Maximum complete request body bytes.
    pub max_request_body_bytes: usize,
    /// Maximum complete response body bytes returned by the executor.
    pub max_response_body_bytes: usize,
    /// Maximum executor duration.
    pub timeout: Duration,
}

impl Default for ReplayLimits {
    fn default() -> Self {
        Self {
            max_header_fields: NonZeroUsize::new(128).expect("constant is nonzero"),
            max_header_bytes: NonZeroUsize::new(64 * 1024).expect("constant is nonzero"),
            max_request_body_bytes: 4 * 1024 * 1024,
            max_response_body_bytes: 16 * 1024 * 1024,
            timeout: Duration::from_secs(30),
        }
    }
}

/// Explicit acknowledgement required for methods that may not be idempotent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReplayRisk {
    /// Reject a method that is not known to be idempotent.
    #[default]
    RejectNonIdempotent,
    /// The caller explicitly accepts duplicate side-effect risk.
    AcknowledgeNonIdempotent,
}

/// How credential-bearing headers in an owned request are handled.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReplayCredentialPolicy {
    /// Reject authorization and cookie headers by default.
    #[default]
    Reject,
    /// Caller explicitly confirms these owned header values were supplied for replay.
    ExplicitlyProvided,
}

/// Caller-owned request proposed for replay/composer execution.
#[derive(Clone, Debug)]
pub struct ReplayRequest {
    /// HTTP method token.
    pub method: String,
    /// Complete normalized target.
    pub target: Target,
    /// Ordered duplicate-preserving fields.
    pub headers: HeaderBlock,
    /// Explicitly bounded complete body.
    pub body: Bytes,
    /// Side-effect acknowledgement.
    pub risk: ReplayRisk,
    /// Credential acknowledgement.
    pub credentials: ReplayCredentialPolicy,
}

/// Validated replay request accepted by an injected executor.
#[derive(Clone, Debug)]
pub struct ValidatedReplayRequest {
    method: String,
    target: Target,
    headers: HeaderBlock,
    body: Bytes,
    max_response_body_bytes: usize,
}

impl ValidatedReplayRequest {
    /// Response budget chosen by the caller, including for streaming transports.
    pub fn max_response_body_bytes(&self) -> usize {
        self.max_response_body_bytes
    }

    /// Validated HTTP method token.
    pub fn method(&self) -> &str {
        &self.method
    }

    /// Validated normalized target.
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Validated ordered fields.
    pub fn headers(&self) -> &HeaderBlock {
        &self.headers
    }

    /// Validated complete request body.
    pub fn body(&self) -> &Bytes {
        &self.body
    }
}

/// Owned replay response checked against the caller's limits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplayResponse {
    /// Protocol actually used by the origin response.
    pub source_version: transmog_core::HttpLegVersion,
    /// Numeric HTTP status.
    pub status: u16,
    /// Ordered duplicate-preserving fields.
    pub headers: HeaderBlock,
    /// Complete response body.
    pub body: Bytes,
}

/// Redaction-safe executor implementation failure.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[error("replay executor failed: {message}")]
pub struct ReplayExecutionError {
    /// Operator-safe description.
    pub message: String,
}

impl ReplayExecutionError {
    /// Creates an operator-safe executor error.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Boxed replay executor result.
pub type BoxReplayFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ReplayResponse, ReplayExecutionError>> + Send + 'a>>;

/// Caller-supplied replay path, normally backed by the application's existing
/// routing and network stack.
pub trait ReplayExecutor: Send + Sync {
    /// Retains an unavailable external-file recipe during host startup so Settings
    /// can repair it. Return true only when sends are blocked until a valid profile
    /// is applied. The default preserves the existing startup error behavior.
    fn defer_unavailable_network_profile(
        &self,
        _profile: &transmog_core::network_profile::NetworkProfileSnapshot,
        _error: &ReplayExecutionError,
    ) -> bool {
        false
    }
    /// Prepares an immutable transport recipe; the returned action commits only after persistence.
    /// Custom executors retain responsibility for their own network stack.
    /// # Errors
    /// Returns a construction error without changing any active transports.
    fn prepare_network_profile(
        &self,
        _profile: transmog_core::network_profile::NetworkProfileSnapshot,
    ) -> Result<Box<dyn FnOnce() + Send>, ReplayExecutionError> {
        Ok(Box::new(|| {}))
    }
    /// Binds public connection evidence to one execution while sharing pools.
    /// Providers without native transport observation may retain the default.
    fn with_performance(
        &self,
        _recorder: transmog_core::performance::PerformanceRecorder,
    ) -> Option<Arc<dyn ReplayExecutor>> {
        None
    }
    /// Updates pooling policy for subsequent built-in replay requests.
    /// Custom executors may keep their own connection policy.
    fn set_reuse_server_connections(&self, _enabled: bool) {}

    /// Updates admission for newly created outbound connections. Executors that
    /// expose their own routing policy may keep the default no-op implementation.
    /// Existing connections continue serving requests until they close.
    fn set_outbound_protocols(
        &self,
        _allowed: transmog_core::connection_policy::AllowedHttpProtocols,
    ) {
    }

    /// Executes a file body from its current position. The caller validates its
    /// length and repairs framing before dispatch. Implementations explicitly
    /// provide streaming support or return a capability error.
    fn execute_file(
        &self,
        request: ValidatedReplayRequest,
        file: std::fs::File,
        length: u64,
        cancellation: ExchangeCancellation,
    ) -> BoxReplayFuture<'_>;

    /// Sends a frozen request from memory with framing set to its exact length.
    /// An executor without stream support must never send the empty inline body.
    fn execute_stream(
        &self,
        _request: ValidatedReplayRequest,
        _body: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        _length: u64,
        _cancellation: ExchangeCancellation,
    ) -> BoxReplayFuture<'_> {
        Box::pin(async {
            Err(ReplayExecutionError::new(
                "This executor does not support streamed request bodies",
            ))
        })
    }

    /// Executes one fully owned and validated request.
    fn execute(
        &self,
        request: ValidatedReplayRequest,
        cancellation: ExchangeCancellation,
    ) -> BoxReplayFuture<'_>;
}

/// Replay validation or contained execution failure.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ReplayError {
    /// Execution timeout was zero.
    #[error("replay timeout must be nonzero")]
    InvalidTimeout,
    /// Method token was not valid HTTP syntax.
    #[error("replay method is invalid")]
    InvalidMethod,
    /// Scheme, authority, host, port, path, or query was not normalized.
    #[error("replay target is invalid or not normalized")]
    InvalidTarget,
    /// Method may have side effects and lacked explicit acknowledgement.
    #[error("non-idempotent replay requires explicit acknowledgement")]
    NonIdempotentNotAcknowledged,
    /// Credential-bearing fields lacked explicit acknowledgement.
    #[error("credential-bearing replay headers require explicit acknowledgement")]
    CredentialsNotAcknowledged,
    /// Header field count exceeded the configured limit.
    #[error("replay contains {actual} header fields, exceeding limit {limit}")]
    HeaderCountExceeded {
        /// Actual field count.
        actual: usize,
        /// Configured field count.
        limit: usize,
    },
    /// Aggregate header bytes exceeded the configured limit.
    #[error("replay headers contain {actual} bytes, exceeding limit {limit}")]
    HeaderBytesExceeded {
        /// Actual aggregate bytes.
        actual: usize,
        /// Configured byte count.
        limit: usize,
    },
    /// Request body exceeded the configured limit.
    #[error("replay request body contains {actual} bytes, exceeding limit {limit}")]
    RequestBodyExceeded {
        /// Actual bytes.
        actual: usize,
        /// Configured bytes.
        limit: usize,
    },
    /// Response status was invalid.
    #[error("replay executor returned an invalid response status")]
    InvalidResponseStatus,
    /// Response body exceeded the configured limit.
    #[error("replay response body contains {actual} bytes, exceeding limit {limit}")]
    ResponseBodyExceeded {
        /// Actual bytes.
        actual: usize,
        /// Configured bytes.
        limit: usize,
    },
    /// The caller cancelled execution.
    #[error("replay execution was cancelled")]
    Cancelled,
    /// The finite execution deadline elapsed.
    #[error("replay execution timed out")]
    TimedOut,
    /// The executor panicked or its task was otherwise lost.
    #[error("replay executor task failed")]
    ExecutorTaskFailed,
    /// The injected executor returned a redaction-safe failure.
    #[error(transparent)]
    Executor(#[from] ReplayExecutionError),
}

impl ReplayRequest {
    /// Validates ownership, safety acknowledgements, normalization, and bounds.
    ///
    /// # Errors
    ///
    /// Returns a typed syntax, acknowledgement, or finite-limit error.
    pub fn validate(self, limits: ReplayLimits) -> Result<ValidatedReplayRequest, ReplayError> {
        if limits.timeout.is_zero() {
            return Err(ReplayError::InvalidTimeout);
        }
        let method =
            Method::from_bytes(self.method.as_bytes()).map_err(|_| ReplayError::InvalidMethod)?;
        if !is_idempotent(&method) && self.risk != ReplayRisk::AcknowledgeNonIdempotent {
            return Err(ReplayError::NonIdempotentNotAcknowledged);
        }
        if self.credentials == ReplayCredentialPolicy::Reject
            && self.headers.iter().any(|field| {
                field.name_eq("authorization")
                    || field.name_eq("proxy-authorization")
                    || field.name_eq("cookie")
            })
        {
            return Err(ReplayError::CredentialsNotAcknowledged);
        }
        validate_target(&self.target)?;
        validate_headers(&self.headers, limits)?;
        if self.body.len() > limits.max_request_body_bytes {
            return Err(ReplayError::RequestBodyExceeded {
                actual: self.body.len(),
                limit: limits.max_request_body_bytes,
            });
        }
        Ok(ValidatedReplayRequest {
            method: self.method,
            target: self.target,
            headers: self.headers,
            body: self.body,
            max_response_body_bytes: limits.max_response_body_bytes,
        })
    }
}

// Dropping a plain JoinHandle detaches the executor. A desktop send can have
// no deadline, so its lifetime must also be tied to the calling future.
struct ReplayTask {
    handle: tokio::task::JoinHandle<Result<ReplayResponse, ReplayError>>,
    cancellation: ExchangeCancellation,
}

impl ReplayTask {
    fn abort(&self) {
        self.cancellation.cancel();
        self.handle.abort();
    }
}

impl Drop for ReplayTask {
    fn drop(&mut self) {
        if !self.handle.is_finished() {
            self.abort();
        }
    }
}

/// Validates and executes one replay behind cancellation, panic, timeout, and
/// response-bound containment.
///
/// # Errors
///
/// Returns a typed request-validation, execution, cancellation, timeout, or
/// response-validation error.
pub async fn execute_replay(
    executor: Arc<dyn ReplayExecutor>,
    request: ReplayRequest,
    limits: ReplayLimits,
    cancellation: &ExchangeCancellation,
) -> Result<ReplayResponse, ReplayError> {
    let request = request.validate(limits)?;
    let attempt_cancellation = ExchangeCancellation::new();
    let executor_cancellation = attempt_cancellation.clone();
    let caller = cancellation.clone();
    let mut task = ReplayTask {
        handle: tokio::spawn(async move {
            // The caller can cancel during validation or while this task is queued.
            // Check here before even constructing an executor future with side effects.
            if caller.is_cancelled() || executor_cancellation.is_cancelled() {
                return Err(ReplayError::Cancelled);
            }
            executor
                .execute(request, executor_cancellation)
                .await
                .map_err(ReplayError::Executor)
        }),
        cancellation: attempt_cancellation,
    };
    let result = tokio::select! {
        joined = timeout(limits.timeout, &mut task.handle) => match joined {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ReplayError::ExecutorTaskFailed),
            Err(_) => Err(ReplayError::TimedOut),
        },
        () = cancellation.cancelled() => Err(ReplayError::Cancelled),
    };
    if result.is_err() && !task.handle.is_finished() {
        task.abort();
        let _ = (&mut task.handle).await;
    }
    let response = result?;
    StatusCode::from_u16(response.status).map_err(|_| ReplayError::InvalidResponseStatus)?;
    validate_headers(&response.headers, limits)?;
    if response.body.len() > limits.max_response_body_bytes {
        return Err(ReplayError::ResponseBodyExceeded {
            actual: response.body.len(),
            limit: limits.max_response_body_bytes,
        });
    }
    Ok(response)
}

fn validate_target(target: &Target) -> Result<(), ReplayError> {
    if !(target.scheme.eq_ignore_ascii_case("http") || target.scheme.eq_ignore_ascii_case("https"))
        || target.host.is_empty()
        || target.port == 0
        || !UpstreamDestination::from_target(target).matches_target(target)
    {
        return Err(ReplayError::InvalidTarget);
    }
    let combined = target.query.as_ref().map_or_else(
        || target.path.clone(),
        |query| format!("{}?{query}", target.path),
    );
    combined
        .parse::<PathAndQuery>()
        .map_err(|_| ReplayError::InvalidTarget)?;
    Ok(())
}

fn validate_headers(headers: &HeaderBlock, limits: ReplayLimits) -> Result<(), ReplayError> {
    if headers.fields().len() > limits.max_header_fields.get() {
        return Err(ReplayError::HeaderCountExceeded {
            actual: headers.fields().len(),
            limit: limits.max_header_fields.get(),
        });
    }
    let bytes = headers.iter().try_fold(0_usize, |total, field| {
        total
            .checked_add(field.name().len())?
            .checked_add(field.value().len())
    });
    let actual = bytes.unwrap_or(usize::MAX);
    if actual > limits.max_header_bytes.get() {
        return Err(ReplayError::HeaderBytesExceeded {
            actual,
            limit: limits.max_header_bytes.get(),
        });
    }
    Ok(())
}

fn is_idempotent(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::PUT | Method::DELETE | Method::OPTIONS | Method::TRACE
    )
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use transmog_core::HeaderField;

    use super::*;

    struct Echo;

    impl ReplayExecutor for Echo {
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
            Box::pin(async move {
                Ok(ReplayResponse {
                    source_version: transmog_core::HttpLegVersion::Http1,
                    status: 200,
                    headers: request.headers,
                    body: request.body,
                })
            })
        }
    }

    #[derive(Default)]
    struct Wait(std::sync::OnceLock<ExchangeCancellation>);

    impl ReplayExecutor for Wait {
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
            _request: ValidatedReplayRequest,
            cancellation: ExchangeCancellation,
        ) -> BoxReplayFuture<'_> {
            self.0.set(cancellation).unwrap();
            Box::pin(pending())
        }
    }

    fn request(method: &str) -> ReplayRequest {
        ReplayRequest {
            method: method.into(),
            target: Target {
                scheme: "https".into(),
                authority: "example.test".into(),
                host: "example.test".into(),
                port: 443,
                path: "/path".into(),
                query: Some("q=1".into()),
            },
            headers: HeaderBlock::new(),
            body: Bytes::from_static(b"body"),
            risk: ReplayRisk::RejectNonIdempotent,
            credentials: ReplayCredentialPolicy::Reject,
        }
    }

    #[test]
    fn non_idempotent_credentials_and_authority_need_explicit_safe_input() {
        assert_eq!(
            request("POST")
                .validate(ReplayLimits::default())
                .unwrap_err(),
            ReplayError::NonIdempotentNotAcknowledged
        );
        let mut credentialed = request("GET");
        credentialed
            .headers
            .push(HeaderField::try_new("authorization", b"Bearer explicit".to_vec()).unwrap());
        assert_eq!(
            credentialed
                .clone()
                .validate(ReplayLimits::default())
                .unwrap_err(),
            ReplayError::CredentialsNotAcknowledged
        );
        credentialed.credentials = ReplayCredentialPolicy::ExplicitlyProvided;
        assert!(credentialed.validate(ReplayLimits::default()).is_ok());
        let mut malformed = request("GET");
        malformed.target.authority = "other.test".into();
        assert_eq!(
            malformed.validate(ReplayLimits::default()).unwrap_err(),
            ReplayError::InvalidTarget
        );
    }

    #[tokio::test]
    async fn executor_is_used_and_response_is_bounded() {
        let cancellation = ExchangeCancellation::new();
        let response = execute_replay(
            Arc::new(Echo),
            request("GET"),
            ReplayLimits::default(),
            &cancellation,
        )
        .await
        .unwrap();
        assert_eq!(response.body, Bytes::from_static(b"body"));

        let limits = ReplayLimits {
            max_response_body_bytes: 3,
            ..ReplayLimits::default()
        };
        assert_eq!(
            execute_replay(Arc::new(Echo), request("GET"), limits, &cancellation)
                .await
                .unwrap_err(),
            ReplayError::ResponseBodyExceeded {
                actual: 4,
                limit: 3
            }
        );
    }

    #[tokio::test]
    async fn cancellation_before_dispatch_never_calls_the_executor() {
        let executor = Arc::new(Wait::default());
        let cancellation = ExchangeCancellation::new();
        let mut replay = Box::pin(execute_replay(
            executor.clone(),
            request("PUT"),
            ReplayLimits::default(),
            &cancellation,
        ));
        // Queue the task, then cancel before the single-thread runtime can start it.
        tokio::select! {
            biased;
            result = &mut replay => panic!("replay ended early: {result:?}"),
            () = std::future::ready(()) => {}
        }
        cancellation.cancel();
        // Give the queued task a chance to run before polling the caller again.
        timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&executor) > 1 && executor.0.get().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            executor.0.get().is_none(),
            "a canceled send reached its executor"
        );
        assert_eq!(replay.await.unwrap_err(), ReplayError::Cancelled);
    }

    #[tokio::test]
    async fn dropping_an_unlimited_replay_cancels_and_releases_the_executor() {
        let executor = Arc::new(Wait::default());
        let cancellation = ExchangeCancellation::new();
        let mut replay = Box::pin(execute_replay(
            executor.clone(),
            request("GET"),
            ReplayLimits {
                timeout: Duration::MAX,
                ..ReplayLimits::default()
            },
            &cancellation,
        ));
        timeout(Duration::from_secs(5), async {
            while executor.0.get().is_none() {
                tokio::select! {
                    result = &mut replay => panic!("replay ended early: {result:?}"),
                    () = tokio::task::yield_now() => {}
                }
            }
            drop(replay);
            assert!(executor.0.get().unwrap().is_cancelled());
            while Arc::strong_count(&executor) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn timeout_and_cancellation_abort_executor_task() {
        let timeout_limits = ReplayLimits {
            timeout: Duration::from_millis(1),
            ..ReplayLimits::default()
        };
        assert_eq!(
            execute_replay(
                Arc::new(Wait::default()),
                request("GET"),
                timeout_limits,
                &ExchangeCancellation::new(),
            )
            .await
            .unwrap_err(),
            ReplayError::TimedOut
        );
        let cancellation = ExchangeCancellation::new();
        cancellation.cancel();
        assert_eq!(
            execute_replay(
                Arc::new(Wait::default()),
                request("GET"),
                ReplayLimits::default(),
                &cancellation,
            )
            .await
            .unwrap_err(),
            ReplayError::Cancelled
        );
    }
}
