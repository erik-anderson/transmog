use std::{
    future::Future,
    net::SocketAddr,
    num::NonZeroUsize,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use thiserror::Error;
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedMutexGuard},
    task::JoinHandle,
};
use transmog_control_model::Handshake;
use transmog_control_transport::TransportConfig;
use transmog_core::{
    intercept::{ExchangeCancellation, InterceptorRegistration, InterceptorRequirement},
    observe::{Observer, ObserverConfig, ObserverEventKind},
};
use transmog_runtime::{ProxyComponents, ProxyControl, ProxyServer, SensitiveHeaderRedaction};

use crate::{
    AttachedController, CaptureManager, CaptureServiceError, CaptureStart, CaptureStatus,
    ControlConnectionError, ControlConnector, ControlPolicy, HostIntegrationPlan,
    INTERACTIVE_CONTROL_HOOK_ID, ReplayError, ReplayExecutor, ReplayLimits, ReplayRequest,
    ReplayResponse, SessionCatalog, SessionLimits, SessionObserver, execute_replay,
    host::HostTransaction, session_observer_config,
};

/// Finite composition settings for one application/session service.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    /// Live catalog retention and fan-out limits.
    pub sessions: SessionLimits,
    /// Runtime-to-service observer queue capacity.
    pub observer_queue_capacity: NonZeroUsize,
    /// Service-to-capture-writer queue capacity.
    pub capture_queue_capacity: NonZeroUsize,
    /// Opaque identity required to match experimental same-build controllers.
    pub control_build_id: Arc<str>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            sessions: SessionLimits::default(),
            observer_queue_capacity: NonZeroUsize::new(2_048).expect("constant is nonzero"),
            capture_queue_capacity: NonZeroUsize::new(2_048).expect("constant is nonzero"),
            control_build_id: Arc::from(concat!("transmog-session/", env!("CARGO_PKG_VERSION"))),
        }
    }
}

/// Public lifecycle state for one owned proxy run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceStatus {
    /// No runtime task is active.
    Stopped,
    /// The listener is accepting traffic.
    Running {
        /// Bound listener address.
        local_addr: SocketAddr,
    },
    /// Host settings were restored; active work is finishing without a deadline.
    Draining {
        /// Existing listener, retained so this transition can be reversed.
        local_addr: SocketAddr,
    },
    /// Graceful shutdown and bounded drain are in progress.
    Stopping {
        /// Bound listener address.
        local_addr: SocketAddr,
    },
    /// The runtime or an owned shutdown operation failed.
    Failed {
        /// Listener address, when binding had completed.
        local_addr: Option<SocketAddr>,
        /// Redaction-safe operator description.
        message: String,
    },
}

/// Application/session lifecycle operation failure.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ServiceError {
    /// Start was requested while a run was active or stopping.
    #[error("application/session service is already running")]
    AlreadyRunning,
    /// The bound listener address could not be read.
    #[error("proxy listener address is unavailable: {0}")]
    ListenerAddress(String),
    /// The runtime task failed.
    #[error("proxy runtime failed: {0}")]
    Runtime(String),
    /// Dynamic capture failed during a service operation.
    #[error(transparent)]
    Capture(#[from] CaptureServiceError),
    /// Host apply failed before the listener was published.
    #[error("host integration apply failed: {0}")]
    HostApply(String),
    /// Exact host restoration failed and remains retryable.
    #[error("host integration restore failed: {0}")]
    HostRestore(String),
    /// A prior host restore must succeed before another run starts.
    #[error("a host integration restore is still pending")]
    HostRestorePending,
    /// A failed runtime task must be stopped before another run starts.
    #[error("the failed proxy run must be stopped before restart")]
    FailedRunNeedsStop,
}

struct RunTask {
    force_stopped: Arc<AtomicBool>,
    drain_generation: Option<u64>,
    host_plan: Option<HostIntegrationPlan>,
    generation: u64,
    local_addr: SocketAddr,
    shutdown: ExchangeCancellation,
    control: Option<ProxyControl>,
    host: Option<HostTransaction>,
    handle: JoinHandle<Result<(), String>>,
}

struct Lifecycle {
    runtime_abort: Option<(tokio::task::AbortHandle, Arc<AtomicBool>)>,
    stopping_control: Option<ProxyControl>,
    stopping_with_host: Option<bool>,
    status: ServiceStatus,
    next_generation: u64,
    task: Option<RunTask>,
    pending_restore: Option<HostTransaction>,
}

struct ServiceInner {
    body_observer: Option<(Arc<dyn Observer>, ObserverConfig)>,
    redact_sensitive: Arc<SensitiveHeaderRedaction>,
    catalog: SessionCatalog,
    capture: CaptureManager,
    controller: ControlConnector,
    observer_queue_capacity: NonZeroUsize,
    lifecycle: Mutex<Lifecycle>,
    operation: Arc<AsyncMutex<()>>,
    finalization: AsyncMutex<()>,
    stopping: tokio::sync::Notify,
}

impl Drop for ServiceInner {
    fn drop(&mut self) {
        let lifecycle = self
            .lifecycle
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(task) = lifecycle.task.take() {
            task.shutdown.cancel();
            task.handle.abort();
            drop(task.host);
        }
        drop(lifecycle.pending_restore.take());
    }
}

/// UI-independent owner of one proxy run and its bounded live state.
#[derive(Clone)]
pub struct ApplicationSessionService {
    inner: Arc<ServiceInner>,
}

impl std::fmt::Debug for ApplicationSessionService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApplicationSessionService")
            .field("status", &self.status())
            .field("capture", &self.inner.capture.status())
            .finish_non_exhaustive()
    }
}

impl ApplicationSessionService {
    /// Creates an idle service with finite state, observer, and capture limits.
    ///
    /// # Errors
    ///
    /// Returns a typed capture-worker or control-build-identity error.
    pub fn new(config: ServiceConfig) -> Result<Self, ServiceError> {
        Self::with_body_observer(config, None)
    }

    /// Registers the owner's body worker for retained traffic, including
    /// terminal failures synthesized after a run's dispatchers have drained.
    ///
    /// # Errors
    /// Returns a typed capture-worker or control-build-identity error.
    pub fn with_body_observer(
        config: ServiceConfig,
        body_observer: Option<(Arc<dyn Observer>, ObserverConfig)>,
    ) -> Result<Self, ServiceError> {
        let capture = CaptureManager::new(config.capture_queue_capacity)?;
        let redact_sensitive = Arc::new(SensitiveHeaderRedaction::default());
        let controller = ControlConnector::with_redaction_policy(
            config.control_build_id,
            redact_sensitive.clone(),
        )
        .map_err(|error| ServiceError::Runtime(error.to_string()))?;
        Ok(Self {
            inner: Arc::new(ServiceInner {
                body_observer,
                catalog: SessionCatalog::new(config.sessions),
                capture,
                controller,
                observer_queue_capacity: config.observer_queue_capacity,
                lifecycle: Mutex::new(Lifecycle {
                    runtime_abort: None,
                    stopping_control: None,
                    stopping_with_host: None,
                    status: ServiceStatus::Stopped,
                    next_generation: 0,
                    task: None,
                    pending_restore: None,
                }),
                operation: Arc::new(AsyncMutex::new(())),
                finalization: AsyncMutex::new(()),
                stopping: tokio::sync::Notify::new(),
                redact_sensitive,
            }),
        })
    }

    /// Adds the service observer and identified interactive hook without
    /// replacing application-supplied observers or hooks.
    ///
    /// Call exactly once before binding the returned components. This method
    /// must run within a Tokio runtime because observer registration starts a
    /// bounded worker.
    #[must_use]
    pub fn prepare_components(&self, components: ProxyComponents) -> ProxyComponents {
        self.prepare_components_with_traffic(components, true)
    }

    /// Adds capture observation while optionally skipping retained traffic.
    #[must_use]
    pub fn prepare_components_with_traffic(
        &self,
        components: ProxyComponents,
        retain: bool,
    ) -> ProxyComponents {
        // Admit body work before metadata so detail readers can flush it.
        let components =
            if let Some((store, config)) = self.inner.body_observer.as_ref().filter(|_| retain) {
                components.with_observer(store.clone(), *config)
            } else {
                components
            };
        let observer = SessionObserver::new(self.inner.catalog.clone(), self.inner.capture.clone())
            .with_control(self.inner.controller.clone())
            .with_revisioned_redaction_policy(Arc::clone(&self.inner.redact_sensitive))
            .with_traffic_retention(retain);
        components
            .with_interceptor(InterceptorRegistration::named(
                INTERACTIVE_CONTROL_HOOK_ID,
                "Interactive controller",
                self.inner.controller.interceptor_factory(),
                InterceptorRequirement::Required,
            ))
            .with_observer(
                Arc::<dyn Observer>::from(observer),
                session_observer_config(self.inner.observer_queue_capacity),
            )
    }

    /// Returns the authoritative bounded live catalog.
    pub fn catalog(&self) -> &SessionCatalog {
        &self.inner.catalog
    }

    /// Sets credential-value redaction for subsequently observed events.
    pub fn set_redact_sensitive_headers(&self, redact: bool) {
        self.inner.redact_sensitive.set_enabled(redact);
    }

    /// Whether subsequently observed credential values must be masked.
    pub fn redact_sensitive_headers(&self) -> bool {
        self.inner.redact_sensitive.enabled()
    }

    /// Returns the dynamic native-capture controller.
    pub fn capture(&self) -> &CaptureManager {
        &self.inner.capture
    }

    /// Returns the same-process experimental controller connector.
    pub fn controller(&self) -> &ControlConnector {
        &self.inner.controller
    }

    /// Negotiates one exclusive same-build interactive controller.
    ///
    /// # Errors
    ///
    /// Returns a typed exclusivity, handshake, or capability failure.
    pub fn connect_controller(
        &self,
        peer: &Handshake,
        transport: TransportConfig,
        policy: ControlPolicy,
    ) -> Result<AttachedController, ControlConnectionError> {
        self.inner.controller.connect(peer, transport, policy)
    }

    /// Returns the current lifecycle state.
    pub fn status(&self) -> ServiceStatus {
        self.lock_lifecycle().status.clone()
    }

    /// Returns a runtime control handle while a bound run remains owned.
    pub fn proxy_control(&self) -> Option<ProxyControl> {
        let lifecycle = self.lock_lifecycle();
        lifecycle
            .task
            .as_ref()
            .and_then(|task| task.control.clone())
            .or_else(|| lifecycle.stopping_control.clone())
    }

    /// Returns lifecycle and whether the owned run has host integration.
    pub fn status_with_host_integration(&self) -> (ServiceStatus, Option<bool>) {
        let lifecycle = self.lock_lifecycle();
        let uses_host = lifecycle
            .task
            .as_ref()
            .map(|task| task.host_plan.is_some())
            .or(lifecycle.stopping_with_host);
        (lifecycle.status.clone(), uses_host)
    }

    /// Registers an already running manual listener as the system proxy, optionally
    /// taking over another live service's host transaction.
    ///
    /// # Errors
    /// Returns a lifecycle or host integration failure. Neither runtime is restarted.
    pub async fn claim_running_host(
        &self,
        prior: Option<Self>,
        plan: HostIntegrationPlan,
    ) -> Result<(), ServiceError> {
        let target = self.clone();
        let mut operations = vec![self.inner.operation.clone()];
        if let Some(source) = &prior {
            if Arc::ptr_eq(&source.inner, &self.inner) {
                return Ok(());
            }
            operations.push(source.inner.operation.clone());
        }
        operations.sort_by_key(Arc::as_ptr);
        let mut locks = Vec::with_capacity(operations.len());
        for operation in operations {
            locks.push(operation.lock_owned().await);
        }
        tokio::task::spawn_blocking(move || {
            let _locks = locks;
            let mut target = target.lock_lifecycle();
            if !matches!(target.status, ServiceStatus::Running { .. }) {
                return Err(ServiceError::HostApply(
                    "Start the destination listener first.".into(),
                ));
            }
            if target.pending_restore.is_some() {
                return Err(ServiceError::HostRestorePending);
            }
            let run = target
                .task
                .as_mut()
                .ok_or(ServiceError::FailedRunNeedsStop)?;
            if run.host.is_some() {
                return Ok(());
            }
            let transaction = if let Some(source) = prior {
                let mut source = source.lock_lifecycle();
                if !matches!(source.status, ServiceStatus::Running { .. }) {
                    return Err(ServiceError::HostApply(
                        "The previous listener is no longer running.".into(),
                    ));
                }
                let before = source
                    .task
                    .as_mut()
                    .ok_or(ServiceError::FailedRunNeedsStop)?;
                let host = before.host.take().ok_or_else(|| {
                    ServiceError::HostApply("System proxy ownership changed.".into())
                })?;
                if let Err(error) = host.retarget(run.local_addr) {
                    before.host = Some(host);
                    return Err(ServiceError::HostApply(error.message));
                }
                before.host_plan = None;
                host
            } else {
                HostTransaction::apply(plan, run.local_addr)
                    .map_err(|error| ServiceError::HostApply(error.message))?
            };
            run.host_plan = Some(transaction.plan());
            run.host = Some(transaction);
            Ok(())
        })
        .await
        .map_err(|_| ServiceError::HostApply("system proxy handoff task failed".into()))?
    }

    /// Starts a bound runtime task and begins collecting WebSocket evidence.
    ///
    /// # Errors
    ///
    /// Returns a listener-address error or [`ServiceError::AlreadyRunning`].
    pub async fn start(&self, server: ProxyServer) -> Result<SocketAddr, ServiceError> {
        let runner = self.proxy_runner(server)?;
        self.start_runner(runner).await
    }

    /// Applies caller-owned host configuration before publishing a bound
    /// runtime. The exact returned restore token remains owned until stop.
    ///
    /// # Errors
    ///
    /// Returns a lifecycle, apply, or worker failure. Apply failure prevents
    /// the listener task from starting.
    pub async fn start_with_host(
        &self,
        server: ProxyServer,
        plan: HostIntegrationPlan,
    ) -> Result<SocketAddr, ServiceError> {
        let runner = self.proxy_runner(server)?;
        self.start_runner_with_host(runner, plan).await
    }

    async fn start_runner_with_host(
        &self,
        runner: Box<dyn SessionRunner>,
        plan: HostIntegrationPlan,
    ) -> Result<SocketAddr, ServiceError> {
        let endpoint = runner.local_addr();
        let operation = Arc::clone(&self.inner.operation).lock_owned().await;
        self.prepare_start().await?;
        let (transaction, _operation) = self.apply_host(operation, plan, endpoint).await?.commit();
        Ok(self.launch_runner(runner, Some(transaction)))
    }

    async fn apply_host(
        &self,
        operation: OwnedMutexGuard<()>,
        plan: HostIntegrationPlan,
        endpoint: SocketAddr,
    ) -> Result<PendingHostApply, ServiceError> {
        let service = self.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let transaction = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                HostTransaction::apply(plan, endpoint)
            }))
            .map_err(|_| ServiceError::HostApply("host integration panicked".into()))?
            .map_err(|error| ServiceError::HostApply(error.message))?;
            Ok(PendingHostApply {
                service,
                runtime,
                pending: Some((transaction, operation)),
            })
        })
        .await
        .map_err(|_| ServiceError::HostApply("host apply task failed".into()))?
    }

    /// Starts a create-new native capture while the service remains live.
    ///
    /// # Errors
    ///
    /// Returns typed capture state, destination, queue, or writer failures.
    pub async fn start_capture(&self, request: CaptureStart) -> Result<(), ServiceError> {
        self.inner.capture.start(request).await.map_err(Into::into)
    }

    /// Seals the active native capture.
    ///
    /// # Errors
    ///
    /// Returns typed capture state, queue, or writer failures.
    pub async fn stop_capture(&self) -> Result<crate::SealedCapture, ServiceError> {
        self.inner.capture.stop().await.map_err(Into::into)
    }

    /// Validates and executes an owned composer/replay request through a
    /// caller-supplied route-aware executor.
    ///
    /// # Errors
    ///
    /// Returns typed validation, timeout, cancellation, executor, or response
    /// bound failures.
    pub async fn replay(
        &self,
        executor: Arc<dyn ReplayExecutor>,
        request: ReplayRequest,
        limits: ReplayLimits,
        cancellation: &ExchangeCancellation,
    ) -> Result<ReplayResponse, ReplayError> {
        execute_replay(executor, request, limits, cancellation).await
    }

    /// Requests graceful runtime shutdown, waits for bounded drain, and seals
    /// an active capture. Concurrent callers serialize and the stopped result
    /// is idempotent. Once admitted, cleanup continues if the caller disconnects.
    ///
    /// # Errors
    ///
    /// Returns a runtime or capture failure after owned cleanup is attempted.
    pub async fn stop(&self) -> Result<(), ServiceError> {
        self.complete_cleanup(|service| async move { service.stop_locked().await })
            .await
    }

    /// Explicitly terminates unfinished runtime work, then seals the available
    /// capture prefix and restores host settings. Intended for a user's force
    /// stop action, not normal desktop Off.
    ///
    /// # Errors
    /// Returns capture or host restoration failures after cleanup is attempted.
    pub async fn stop_now(&self) -> Result<(), ServiceError> {
        let interrupted_generation = {
            let lifecycle = self.lock_lifecycle();
            lifecycle.runtime_abort.as_ref().map(|(abort, forced)| {
                forced.store(true, Ordering::Release);
                abort.abort();
                lifecycle.next_generation
            })
        };
        // Force can release a runtime another stop is already joining.
        // Once signalled, finish cleanup even if this waiter goes away.
        let service = self.clone();
        await_cleanup(tokio::spawn(async move {
            let _operation = service.inner.operation.lock().await;
            if interrupted_generation
                .is_some_and(|generation| service.lock_lifecycle().next_generation != generation)
            {
                return Ok(());
            }
            service.stop_locked().await
        }))
        .await
    }

    async fn complete_cleanup<T, F>(
        &self,
        cleanup: impl FnOnce(Self) -> F + Send + 'static,
    ) -> Result<T, ServiceError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ServiceError>> + Send + 'static,
    {
        // Let a queued request cancel before it owns the lifecycle. Once
        // admitted, transfer the lock with the work so a dropped waiter
        // cannot split cleanup from its local state update.
        let operation = Arc::clone(&self.inner.operation).lock_owned().await;
        let service = self.clone();
        await_cleanup(tokio::spawn(async move {
            let _operation = operation;
            cleanup(service).await
        }))
        .await
    }

    async fn stop_locked(&self) -> Result<(), ServiceError> {
        let (task, pending_restore) = {
            let mut lifecycle = self.lock_lifecycle();
            let task = lifecycle.task.take();
            if let Some(task) = &task {
                lifecycle.stopping_control.clone_from(&task.control);
                lifecycle.stopping_with_host = Some(task.host_plan.is_some());
                task.shutdown.cancel();
                lifecycle.status = ServiceStatus::Stopping {
                    local_addr: task.local_addr,
                };
                self.inner.stopping.notify_waiters();
            }
            (task, lifecycle.pending_restore.take())
        };

        let (runtime_result, host) = if let Some(task) = task {
            let RunTask {
                handle,
                host,
                force_stopped,
                ..
            } = task;
            let result = match handle.await {
                Ok(result) => result,
                Err(error) if error.is_cancelled() && force_stopped.load(Ordering::Acquire) => {
                    Ok(())
                }
                Err(error) => Err(format!("runtime task join failed: {error}")),
            };
            (result, host.or(pending_restore))
        } else {
            (Ok(()), pending_restore)
        };

        finish_run(&self.inner).await;
        let capture_result = if matches!(
            self.inner.capture.status(),
            CaptureStatus::Active { .. } | CaptureStatus::Failed(_)
        ) {
            // The capture keeps its failure details after its writer is finalized.
            match self.inner.capture.stop().await {
                Ok(_) | Err(CaptureServiceError::NotActive) => Ok(()),
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        };

        let host_result = if let Some(transaction) = host {
            self.restore_host_locked(transaction).await
        } else {
            Ok(())
        };

        let result = runtime_result
            .map_err(ServiceError::Runtime)
            .and_then(|()| capture_result.map_err(ServiceError::Capture))
            .and(host_result);
        let mut lifecycle = self.lock_lifecycle();
        lifecycle.runtime_abort = None;
        lifecycle.stopping_control = None;
        lifecycle.stopping_with_host = None;
        lifecycle.status = match &result {
            Ok(()) => ServiceStatus::Stopped,
            Err(error) => ServiceStatus::Failed {
                local_addr: match &lifecycle.status {
                    ServiceStatus::Stopping { local_addr } => Some(*local_addr),
                    ServiceStatus::Failed { local_addr, .. } => *local_addr,
                    _ => None,
                },
                message: error.to_string(),
            },
        };
        result
    }

    /// Restores host configuration, then lets admitted work finish. Returns
    /// promptly; the current run owns the eventual shutdown and capture seal.
    ///
    /// # Errors
    /// Returns an exact host-restore failure while keeping the runtime usable.
    pub async fn begin_drain(&self) -> Result<ServiceStatus, ServiceError> {
        self.complete_cleanup(|service| async move { service.begin_drain_locked().await })
            .await
    }

    async fn begin_drain_locked(&self) -> Result<ServiceStatus, ServiceError> {
        let prepared = {
            let mut lifecycle = self.lock_lifecycle();
            if matches!(lifecycle.status, ServiceStatus::Draining { .. }) {
                return Ok(lifecycle.status.clone());
            }
            let control = lifecycle.task.as_ref().and_then(|task| {
                task.control
                    .clone()
                    .map(|control| (control, task.local_addr))
            });
            control.map(|(control, local_addr)| {
                let pending = lifecycle.pending_restore.take();
                let host = lifecycle
                    .task
                    .as_mut()
                    .and_then(|task| task.host.take())
                    .or(pending);
                (control, local_addr, host)
            })
        };
        let Some((control, local_addr, host)) = prepared else {
            self.stop_locked().await?;
            return Ok(self.status());
        };
        if let Some(host) = host {
            self.restore_host_locked(host).await?;
        }
        let generation = control.begin_drain();
        {
            let mut lifecycle = self.lock_lifecycle();
            if let Some(task) = lifecycle.task.as_mut() {
                task.drain_generation = Some(generation);
            }
            lifecycle.status = ServiceStatus::Draining { local_addr };
        }
        let inner = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            if !control.wait_for_drain(generation).await {
                return;
            }
            let Some(inner) = inner.upgrade() else {
                return;
            };
            let service = ApplicationSessionService { inner };
            let _operation = service.inner.operation.lock().await;
            let current = service
                .lock_lifecycle()
                .task
                .as_ref()
                .is_some_and(|task| task.drain_generation == Some(generation));
            if current && control.finish_drain(generation) {
                let _ = service.stop_locked().await;
            }
        });
        Ok(self.status())
    }

    /// Re-enables a still-pending drain with the same listener and run. If the
    /// run has sealed, expedites idle connection cleanup and returns false so
    /// the caller can start a fresh run without waiting out its grace period.
    ///
    /// # Errors
    /// Returns host apply/recovery errors without discarding active work.
    pub async fn resume_drain(&self) -> Result<bool, ServiceError> {
        // Start must also wake a sealed run that is only waiting for idle
        // physical peers. Register before inspecting state to cover the race
        // between waiting for this lock and the drain entering Stopping.
        let operation = Arc::clone(&self.inner.operation).lock_owned();
        tokio::pin!(operation);
        let operation = loop {
            let stopping = self.inner.stopping.notified();
            tokio::pin!(stopping);
            stopping.as_mut().enable();
            let control = self.lock_lifecycle().stopping_control.clone();
            if let Some(control) = control {
                control.finish_connection_cleanup();
            }
            tokio::select! {
                guard = &mut operation => break guard,
                () = stopping => {},
            }
        };
        if self.has_pending_host_restore() {
            return Err(ServiceError::HostRestorePending);
        }
        let Some((control, generation, endpoint, plan)) = ({
            let lifecycle = self.lock_lifecycle();
            lifecycle.task.as_ref().and_then(|task| {
                task.drain_generation
                    .zip(task.control.clone())
                    .map(|(generation, control)| {
                        (control, generation, task.local_addr, task.host_plan.clone())
                    })
            })
        }) else {
            return Ok(false);
        };
        let (applied, _manual_operation) = if let Some(plan) = plan {
            (
                Some(self.apply_host(operation, plan, endpoint).await?),
                None,
            )
        } else {
            (None, Some(operation))
        };
        if !control.resume_drain(generation) {
            if let Some(applied) = applied {
                applied.rollback().await?;
            }
            return Ok(false);
        }
        let (host, _host_operation) = applied.map(PendingHostApply::commit).unzip();
        let mut lifecycle = self.lock_lifecycle();
        if let Some(task) = lifecycle.task.as_mut() {
            task.drain_generation = None;
            task.host = host;
        }
        lifecycle.status = ServiceStatus::Running {
            local_addr: endpoint,
        };
        Ok(true)
    }

    /// Whether an exact host restore token remains pending after failure.
    pub fn has_pending_host_restore(&self) -> bool {
        self.lock_lifecycle().pending_restore.is_some()
    }

    /// Retries exact host restoration with the same opaque token.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::HostRestore`] while the adapter still fails, or
    /// [`ServiceError::HostRestorePending`] when no retry is pending.
    pub async fn retry_host_restore(&self) -> Result<(), ServiceError> {
        self.complete_cleanup(|service| async move { service.retry_host_restore_locked().await })
            .await
    }

    async fn retry_host_restore_locked(&self) -> Result<(), ServiceError> {
        let transaction = self
            .lock_lifecycle()
            .pending_restore
            .take()
            .ok_or(ServiceError::HostRestorePending)?;
        self.restore_host_locked(transaction).await?;
        let mut lifecycle = self.lock_lifecycle();
        if lifecycle.task.is_none() {
            lifecycle.status = ServiceStatus::Stopped;
        }
        Ok(())
    }

    async fn restore_host_locked(&self, transaction: HostTransaction) -> Result<(), ServiceError> {
        match restore_transaction(transaction).await {
            Ok(()) => Ok(()),
            Err((transaction, message)) => {
                self.lock_lifecycle().pending_restore = transaction;
                Err(ServiceError::HostRestore(message))
            }
        }
    }

    async fn start_runner(
        &self,
        runner: Box<dyn SessionRunner>,
    ) -> Result<SocketAddr, ServiceError> {
        let _operation = self.inner.operation.lock().await;
        self.prepare_start().await?;
        Ok(self.launch_runner(runner, None))
    }

    async fn prepare_start(&self) -> Result<(), ServiceError> {
        let old_task = {
            let mut lifecycle = self.lock_lifecycle();
            if lifecycle.pending_restore.is_some() {
                return Err(ServiceError::HostRestorePending);
            }
            if matches!(
                lifecycle.status,
                ServiceStatus::Running { .. }
                    | ServiceStatus::Draining { .. }
                    | ServiceStatus::Stopping { .. }
            ) {
                return Err(ServiceError::AlreadyRunning);
            }
            if lifecycle.task.is_some() && matches!(lifecycle.status, ServiceStatus::Failed { .. })
            {
                return Err(ServiceError::FailedRunNeedsStop);
            }
            lifecycle.task.take()
        };
        if let Some(task) = old_task {
            task.shutdown.cancel();
            let _ = task.handle.await;
        }
        Ok(())
    }

    fn launch_runner(
        &self,
        runner: Box<dyn SessionRunner>,
        host: Option<HostTransaction>,
    ) -> SocketAddr {
        let local_addr = runner.local_addr();
        let control = runner.control();
        let shutdown = ExchangeCancellation::new();
        let task_shutdown = shutdown.clone();
        let inner = Arc::downgrade(&self.inner);
        let generation = {
            let mut lifecycle = self.lock_lifecycle();
            lifecycle.next_generation = lifecycle.next_generation.saturating_add(1);
            lifecycle.next_generation
        };
        let (published, wait_until_published) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let _ = wait_until_published.await;
            let result = runner.run(task_shutdown).await;
            let Some(inner) = inner.upgrade() else {
                return result;
            };
            finish_run(&inner).await;
            let mut lifecycle = inner
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if lifecycle
                .task
                .as_ref()
                .is_none_or(|task| task.generation == generation)
            {
                match &result {
                    Err(message) => {
                        lifecycle.status = ServiceStatus::Failed {
                            local_addr: Some(local_addr),
                            message: message.clone(),
                        };
                    }
                    Ok(()) if matches!(lifecycle.status, ServiceStatus::Running { .. }) => {
                        lifecycle.status = ServiceStatus::Stopped;
                    }
                    Ok(()) => {}
                }
            }
            result
        });
        let mut lifecycle = self.lock_lifecycle();
        lifecycle.status = ServiceStatus::Running { local_addr };
        let force_stopped = Arc::new(AtomicBool::new(false));
        lifecycle.runtime_abort = Some((handle.abort_handle(), force_stopped.clone()));
        lifecycle.task = Some(RunTask {
            force_stopped,
            drain_generation: None,
            host_plan: host.as_ref().map(HostTransaction::plan),
            generation,
            local_addr,
            shutdown,
            control,
            host,
            handle,
        });
        drop(lifecycle);
        let _ = published.send(());
        local_addr
    }

    fn proxy_runner(&self, server: ProxyServer) -> Result<Box<dyn SessionRunner>, ServiceError> {
        let local_addr = server
            .local_addr()
            .map_err(|error| ServiceError::ListenerAddress(error.to_string()))?;
        let control = server.control();
        let websocket = server.subscribe_websocket_evidence();
        Ok(Box::new(ProxyRunner {
            server,
            local_addr,
            control,
            websocket,
            catalog: self.inner.catalog.clone(),
        }))
    }

    fn lock_lifecycle(&self) -> std::sync::MutexGuard<'_, Lifecycle> {
        self.inner
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

type RunnerFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// Uncommitted host settings and their exclusive lifecycle lock. The
/// blocking worker keeps both through apply and hands them back together.
struct PendingHostApply {
    service: ApplicationSessionService,
    runtime: tokio::runtime::Handle,
    pending: Option<(HostTransaction, OwnedMutexGuard<()>)>,
}

impl PendingHostApply {
    fn commit(mut self) -> (HostTransaction, OwnedMutexGuard<()>) {
        self.pending.take().expect("pending host transaction")
    }

    fn start_rollback(&mut self) -> Option<JoinHandle<Result<(), ServiceError>>> {
        let (transaction, operation) = self.pending.take()?;
        let service = self.service.clone();
        Some(self.runtime.spawn(async move {
            let _operation = operation;
            service.restore_host_locked(transaction).await
        }))
    }

    async fn rollback(mut self) -> Result<(), ServiceError> {
        await_cleanup(self.start_rollback().expect("pending host transaction")).await
    }
}

impl Drop for PendingHostApply {
    fn drop(&mut self) {
        // The caller may disconnect while apply is running or after its
        // result is ready. Roll back any successful apply it never committed.
        drop(self.start_rollback());
    }
}

async fn await_cleanup<T>(task: JoinHandle<Result<T, ServiceError>>) -> Result<T, ServiceError> {
    task.await
        .map_err(|error| ServiceError::Runtime(format!("proxy cleanup task failed: {error}")))?
}

async fn finish_run(inner: &Arc<ServiceInner>) {
    let inner = Arc::clone(inner);
    // Capture admission can outlive its waiting caller. Keep finalization owned
    // until every local terminal event is recorded, even if force-stop aborts
    // the run wrapper or a caller drops its stop future. A retry waits for it.
    let _ = tokio::spawn(async move {
        let _finalization = inner.finalization.lock().await;
        let control = {
            let lifecycle = inner
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lifecycle.stopping_control.clone().or_else(|| {
                lifecycle
                    .task
                    .as_ref()
                    .and_then(|task| task.control.clone())
            })
        };
        if let Some(control) = control {
            control.finish_observation().await;
        }
        for event in inner.catalog.finish_live() {
            // The runtime cannot emit these missing terminals after shutdown.
            // Finish partial bodies even if retention already removed the row.
            if matches!(event.kind, ObserverEventKind::Failed(_))
                && let Some((store, _)) = &inner.body_observer
            {
                let _ = store.on_event(event.clone()).await;
            }
            inner.capture.record(event).await;
        }
    })
    .await;
}

trait SessionRunner: Send {
    fn local_addr(&self) -> SocketAddr;
    fn control(&self) -> Option<ProxyControl>;
    fn run(self: Box<Self>, shutdown: ExchangeCancellation) -> RunnerFuture;
}

async fn restore_transaction(
    transaction: HostTransaction,
) -> Result<(), (Option<HostTransaction>, String)> {
    let restored = tokio::task::spawn_blocking(move || transaction.restore()).await;
    match restored {
        Ok(Ok(())) => Ok(()),
        Ok(Err((transaction, message))) => Err((Some(transaction), message)),
        Err(_) => {
            // `spawn_blocking` tasks are not abortable. A join failure is only
            // possible during runtime teardown, and the moved transaction's
            // Drop guard still attempts exact restoration.
            Err((
                None,
                "host restore task failed during runtime teardown".into(),
            ))
        }
    }
}

struct ProxyRunner {
    server: ProxyServer,
    local_addr: SocketAddr,
    control: ProxyControl,
    websocket: tokio::sync::broadcast::Receiver<transmog_runtime::WebSocketSessionEvidence>,
    catalog: SessionCatalog,
}

impl SessionRunner for ProxyRunner {
    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn control(&self) -> Option<ProxyControl> {
        Some(self.control.clone())
    }

    fn run(self: Box<Self>, shutdown: ExchangeCancellation) -> RunnerFuture {
        Box::pin(async move {
            let ProxyRunner {
                server,
                mut websocket,
                catalog,
                ..
            } = *self;
            let serve = server.serve(shutdown.cancelled());
            tokio::pin!(serve);
            let mut websocket_open = true;
            loop {
                tokio::select! {
                    result = &mut serve => return result.map_err(|error| error.to_string()),
                    evidence = websocket.recv(), if websocket_open => match evidence {
                        Ok(evidence) => { catalog.apply_websocket(evidence); }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                            catalog.record_websocket_lag(count);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            websocket_open = false;
                        }
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Mutex as StdMutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use super::*;

    struct TestRunner {
        address: SocketAddr,
        immediate_failure: Option<String>,
    }

    impl SessionRunner for TestRunner {
        fn local_addr(&self) -> SocketAddr {
            self.address
        }

        fn control(&self) -> Option<ProxyControl> {
            None
        }

        fn run(self: Box<Self>, shutdown: ExchangeCancellation) -> RunnerFuture {
            Box::pin(async move {
                if let Some(failure) = self.immediate_failure {
                    return Err(failure);
                }
                shutdown.cancelled().await;
                Ok(())
            })
        }
    }

    fn runner(failure: Option<&str>) -> Box<dyn SessionRunner> {
        Box::new(TestRunner {
            address: "127.0.0.1:43210".parse().unwrap(),
            immediate_failure: failure.map(str::to_owned),
        })
    }

    fn request_metadata(id: u128) -> Arc<transmog_core::intercept::ExchangeMetadata> {
        use transmog_core::{
            ConnectionId, HttpLegVersion, SessionId, SessionMetadata, StreamId, Target,
            intercept::ExchangeMetadata,
        };
        Arc::new(ExchangeMetadata::from_session(
            &SessionMetadata {
                session_id: SessionId(id),
                downstream_connection_id: ConnectionId(id),
                stream_id: StreamId(id),
                client_addr: "127.0.0.1:1234".parse().unwrap(),
                proxy_addr: "127.0.0.1:43210".parse().unwrap(),
                client_identity: transmog_core::ClientIdentity::default(),
                ingress_version: HttpLegVersion::Http2,
                egress_version: None,
            },
            Target {
                scheme: "https".into(),
                authority: "example.test:443".into(),
                host: "example.test".into(),
                port: 443,
                path: "/".into(),
                query: None,
            },
        ))
    }

    fn pending_request(service: &ApplicationSessionService, id: u128) {
        use transmog_core::observe::{ObserverEvent, ObserverEventKind};
        service.catalog().apply(ObserverEvent {
            exchange_id: transmog_core::intercept::ExchangeId(id),
            sequence: 1,
            kind: ObserverEventKind::ExchangeStarted {
                metadata: request_metadata(id),
            },
        });
    }

    fn assert_request_stopped(service: &ApplicationSessionService, id: u128) {
        let snapshot = service
            .catalog()
            .get(transmog_core::intercept::ExchangeId(id))
            .unwrap();
        assert_eq!(snapshot.state(), "failed");
        assert!(snapshot.terminal_at.is_some());
    }

    #[tokio::test]
    async fn run_finalization_survives_cancellation_of_its_waiting_caller() {
        use std::{
            future::{Future, poll_fn},
            task::Poll,
        };
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        pending_request(&service, 1);
        let held = service.inner.finalization.lock().await;
        let mut finalization = Box::pin(finish_run(&service.inner));
        poll_fn(|cx| {
            assert!(finalization.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(finalization);
        drop(held);
        tokio::time::timeout(Duration::from_secs(1), async {
            while service
                .catalog()
                .get(transmog_core::intercept::ExchangeId(1))
                .unwrap()
                .terminal_at
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_request_stopped(&service, 1);
        finish_run(&service.inner).await;
    }

    #[tokio::test]
    async fn stop_records_orphaned_requests_before_sealing_capture() {
        use transmog_core::{
            intercept::ExchangeId,
            observe::{ObserverEvent, ObserverEventKind},
            stream::{StreamProtocol, StreamState, StreamStatus},
        };
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "transmog-stopped-request-{}-{}.tmcap",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        service
            .start_capture(CaptureStart {
                path: path.clone(),
                encoding: transmog_capture::CaptureEncoding::default(),
                metadata: None,
                limits: transmog_capture::CaptureLimits::default(),
                policy: transmog_capture::CapturePolicy::default(),
            })
            .await
            .unwrap();
        service.start_runner(runner(None)).await.unwrap();
        for (id, stream) in [
            (1, None),
            (2, Some(StreamProtocol::Sse)),
            (3, Some(StreamProtocol::WebSocket)),
        ] {
            pending_request(&service, id);
            service
                .capture()
                .record(ObserverEvent {
                    exchange_id: ExchangeId(id),
                    sequence: 1,
                    kind: ObserverEventKind::ExchangeStarted {
                        metadata: service.catalog().get(ExchangeId(id)).unwrap().metadata,
                    },
                })
                .await;
            if let Some(protocol) = stream {
                let event = ObserverEvent {
                    exchange_id: ExchangeId(id),
                    sequence: 2,
                    kind: ObserverEventKind::StreamState(StreamState::now(
                        protocol,
                        StreamStatus::Open,
                        None,
                    )),
                };
                service.catalog().apply(event.clone());
                service.capture().record(event).await;
            }
        }
        service.stop().await.unwrap();
        assert_request_stopped(&service, 1);
        let saved = transmog_capture::recover(
            std::fs::File::open(&path).unwrap(),
            transmog_capture::CaptureLimits::default(),
        )
        .unwrap();
        assert!(saved.sealed);
        assert!(saved.records.iter().all(|record| !matches!(
            record.kind,
            transmog_capture::CaptureRecordKind::Loss { .. }
        )));
        assert_eq!(saved.records.iter().filter(|record| matches!(&record.kind, transmog_capture::CaptureRecordKind::Failed { category, .. } if category == "Shutdown")).count(), 3);
        assert_eq!(saved.records.iter().filter(|record| matches!(&record.kind, transmog_capture::CaptureRecordKind::StreamState(state) if state.status == StreamStatus::Interrupted)).count(), 2);
        for id in 2..=3 {
            assert_eq!(
                service.catalog().get(ExchangeId(id)).unwrap().state(),
                "interrupted"
            );
        }
        service.capture().shutdown().await;
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn force_stop_closes_observation_before_finalizing_and_sealing_capture() {
        use transmog_core::{
            intercept::{HookLimits, InterceptorChainFactory},
            observe::{ObserverDelivery, ObserverEventKind, ObserverHub},
            performance::PerformanceEvidence,
        };
        use transmog_tls::{
            CachedMitmCertificateResolver, ProxyCa, SystemTrustSource, TrustSnapshot,
        };

        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let observers = ObserverHub::new(vec![(
            Arc::new(SessionObserver::new(
                service.catalog().clone(),
                service.capture().clone(),
            )),
            session_observer_config(NonZeroUsize::new(8).unwrap()),
        )]);
        let server = ProxyServer::bind_with_components(
            transmog_runtime::ProxyConfig::default(),
            Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).unwrap()),
            ProxyComponents::new(
                InterceptorChainFactory::new(Vec::new(), HookLimits::default()),
                Arc::new(
                    CachedMitmCertificateResolver::new(
                        ProxyCa::generate("Force stop observation test", 2).unwrap(),
                        16,
                        1,
                    )
                    .unwrap(),
                ),
            )
            .with_observers(observers.clone()),
        )
        .await
        .unwrap();
        let path = std::env::temp_dir().join(format!(
            "transmog-forced-request-{}-{}.tmcap",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        service
            .start_capture(CaptureStart {
                path: path.clone(),
                encoding: transmog_capture::CaptureEncoding::default(),
                metadata: None,
                limits: transmog_capture::CaptureLimits::default(),
                policy: transmog_capture::CapturePolicy::default(),
            })
            .await
            .unwrap();
        service.start(server).await.unwrap();
        let metadata = request_metadata(1);
        let exchange = observers.start_exchange(metadata.clone());
        exchange
            .emit(ObserverEventKind::ExchangeStarted { metadata })
            .await;
        service.stop_now().await.unwrap();
        assert_eq!(
            exchange
                .emit(ObserverEventKind::Performance(
                    PerformanceEvidence::default()
                ))
                .await
                .deliveries(),
            [ObserverDelivery::AlreadyDisconnected]
        );
        assert_request_stopped(&service, 1);
        let saved = transmog_capture::recover(
            std::fs::File::open(&path).unwrap(),
            transmog_capture::CaptureLimits::default(),
        )
        .unwrap();
        assert!(saved.sealed);
        assert!(saved.records.iter().all(|record| !matches!(
            record.kind,
            transmog_capture::CaptureRecordKind::Loss { .. }
        )));
        assert!(matches!(
            &saved.records[0].kind,
            transmog_capture::CaptureRecordKind::ExchangeStarted { .. }
        ));
        assert!(
            matches!(&saved.records[1].kind, transmog_capture::CaptureRecordKind::Failed { category, .. } if category == "Shutdown")
        );
        service.capture().shutdown().await;
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn disconnecting_stop_waiter_still_seals_and_retains_failed_restore() {
        struct WaitingRunner(Arc<tokio::sync::Notify>);
        impl SessionRunner for WaitingRunner {
            fn local_addr(&self) -> SocketAddr {
                "127.0.0.1:43211".parse().unwrap()
            }
            fn control(&self) -> Option<ProxyControl> {
                None
            }
            fn run(self: Box<Self>, shutdown: ExchangeCancellation) -> RunnerFuture {
                Box::pin(async move {
                    shutdown.cancelled().await;
                    self.0.notified().await;
                    Ok(())
                })
            }
        }

        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let host = Arc::new(TestHost::default());
        host.restore_failures.store(1, Ordering::Relaxed);
        let release_runner = Arc::new(tokio::sync::Notify::new());
        let directory = tempfile::tempdir().unwrap();
        service
            .start_capture(CaptureStart {
                path: directory.path().join("disconnected-stop.tmcap"),
                encoding: transmog_capture::CaptureEncoding::default(),
                metadata: None,
                limits: transmog_capture::CaptureLimits::default(),
                policy: transmog_capture::CapturePolicy::default(),
            })
            .await
            .unwrap();
        service
            .start_runner_with_host(
                Box::new(WaitingRunner(release_runner.clone())),
                HostIntegrationPlan {
                    integration: host.clone(),
                },
            )
            .await
            .unwrap();

        let waiting_service = service.clone();
        let stop_request = tokio::spawn(async move { waiting_service.stop().await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(service.status(), ServiceStatus::Stopping { .. }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        stop_request.abort();
        assert!(stop_request.await.unwrap_err().is_cancelled());
        release_runner.notify_one();

        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(service.status(), ServiceStatus::Failed { .. }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cleanup must finish after the stop waiter disconnects");
        assert!(matches!(
            service.capture().status(),
            CaptureStatus::Sealed(_)
        ));
        assert!(service.has_pending_host_restore());
        assert_eq!(*host.restored.lock().unwrap(), [42]);
        service.retry_host_restore().await.unwrap();
        assert_eq!(*host.restored.lock().unwrap(), [42, 42]);
        assert_eq!(service.status(), ServiceStatus::Stopped);
    }

    #[tokio::test]
    async fn explicit_force_stop_unblocks_shutdown_and_leaves_the_next_run_running() {
        struct StalledRunner;
        impl SessionRunner for StalledRunner {
            fn local_addr(&self) -> SocketAddr {
                "127.0.0.1:43211".parse().unwrap()
            }
            fn control(&self) -> Option<ProxyControl> {
                None
            }
            fn run(self: Box<Self>, _: ExchangeCancellation) -> RunnerFuture {
                Box::pin(std::future::pending())
            }
        }
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let host = Arc::new(TestHost::default());
        service
            .start_runner_with_host(
                Box::new(StalledRunner),
                HostIntegrationPlan {
                    integration: host.clone(),
                },
            )
            .await
            .unwrap();
        pending_request(&service, 1);
        let stopping = {
            let service = service.clone();
            tokio::spawn(async move { service.stop().await })
        };
        while !matches!(service.status(), ServiceStatus::Stopping { .. }) {
            tokio::task::yield_now().await;
        }
        let replacement = service.start_runner(runner(None));
        tokio::pin!(replacement);
        tokio::select! {
            biased;
            _ = &mut replacement => panic!("replacement must wait behind the first stop"),
            () = tokio::task::yield_now() => {}
        }
        let (replacement, forced) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(replacement, service.stop_now())
        })
        .await
        .unwrap();
        let local_addr = replacement.unwrap();
        forced.unwrap();
        stopping.await.unwrap().unwrap();
        assert_eq!(service.status(), ServiceStatus::Running { local_addr });
        assert_eq!(host.restored.lock().unwrap().len(), 1);
        assert_request_stopped(&service, 1);
        service.stop().await.unwrap();
    }

    #[tokio::test]
    async fn start_twice_is_typed_and_stop_is_idempotent() {
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let address = service.start_runner(runner(None)).await.unwrap();
        pending_request(&service, 1);
        assert_eq!(
            service.status(),
            ServiceStatus::Running {
                local_addr: address
            }
        );
        assert_eq!(
            service.start_runner(runner(None)).await,
            Err(ServiceError::AlreadyRunning)
        );
        service.stop().await.unwrap();
        service.stop().await.unwrap();
        assert_eq!(service.status(), ServiceStatus::Stopped);
        assert_request_stopped(&service, 1);
    }

    #[tokio::test]
    async fn unexpected_runner_failure_becomes_visible_and_restartable() {
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        pending_request(&service, 1);
        service
            .start_runner(runner(Some("accept failed")))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while !matches!(service.status(), ServiceStatus::Failed { .. }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_request_stopped(&service, 1);
        assert_eq!(
            service.start_runner(runner(None)).await,
            Err(ServiceError::FailedRunNeedsStop)
        );
        assert!(matches!(
            service.stop().await,
            Err(ServiceError::Runtime(_))
        ));
        assert_eq!(service.stop_now().await, Ok(()));
        assert_eq!(service.status(), ServiceStatus::Stopped);
        service.start_runner(runner(None)).await.unwrap();
        assert!(matches!(service.status(), ServiceStatus::Running { .. }));
        service.stop().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_retry_preserves_failed_capture_evidence_and_completes_host_restore() {
        use transmog_core::observe::{ObserverEvent, ObserverEventKind};

        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("failed-capture.tmcap");
        service
            .start_capture(CaptureStart {
                path: path.clone(),
                encoding: transmog_capture::CaptureEncoding::default(),
                metadata: None,
                limits: transmog_capture::CaptureLimits {
                    max_record_bytes: 16,
                    ..transmog_capture::CaptureLimits::default()
                },
                policy: transmog_capture::CapturePolicy::default(),
            })
            .await
            .unwrap();
        let host = Arc::new(TestHost {
            restore_failures: AtomicUsize::new(1),
            ..TestHost::default()
        });
        service
            .start_runner_with_host(
                runner(None),
                HostIntegrationPlan {
                    integration: host.clone(),
                },
            )
            .await
            .unwrap();
        service
            .capture()
            .record(ObserverEvent {
                exchange_id: transmog_core::intercept::ExchangeId(1),
                sequence: 1,
                kind: ObserverEventKind::ExchangeStarted {
                    metadata: request_metadata(1),
                },
            })
            .await;
        assert!(matches!(
            service.stop_now().await,
            Err(ServiceError::Capture(CaptureServiceError::Writer(_)))
        ));
        assert!(service.has_pending_host_restore());
        let failure = service.capture().status();
        assert!(matches!(failure, CaptureStatus::Failed(_)));
        let evidence = std::fs::read(&path).unwrap();

        assert_eq!(service.stop_now().await, Ok(()));
        assert_eq!(service.status(), ServiceStatus::Stopped);
        assert_eq!(*host.restored.lock().unwrap(), [42, 42]);
        assert!(!service.has_pending_host_restore());
        assert_eq!(service.capture().status(), failure);
        assert_eq!(std::fs::read(&path).unwrap(), evidence);
    }

    #[tokio::test]
    async fn concurrent_stop_waits_for_one_owned_run() {
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        service.start_runner(runner(None)).await.unwrap();
        let first = {
            let service = service.clone();
            tokio::spawn(async move { service.stop().await })
        };
        let second = {
            let service = service.clone();
            tokio::spawn(async move { service.stop().await })
        };
        assert_eq!(first.await.unwrap(), Ok(()));
        assert_eq!(second.await.unwrap(), Ok(()));
        assert_eq!(service.status(), ServiceStatus::Stopped);
    }

    #[derive(Default)]
    struct TestHost {
        applied: StdMutex<Vec<SocketAddr>>,
        restored: StdMutex<Vec<u64>>,
        restore_failures: AtomicUsize,
        apply_pause: Option<HostPause>,
        restore_pause: Option<HostPause>,
        apply_failure: bool,
    }

    struct HostPause {
        attempt: usize,
        entered: Arc<tokio::sync::Notify>,
        release: StdMutex<std::sync::mpsc::Receiver<()>>,
    }

    impl HostPause {
        fn wait(&self, attempt: usize) {
            if self.attempt == attempt {
                self.entered.notify_one();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release the test host worker");
            }
        }
    }

    impl crate::HostIntegration for TestHost {
        fn apply(
            &self,
            endpoint: SocketAddr,
        ) -> Result<crate::HostRestoreToken, crate::HostIntegrationError> {
            if self.apply_failure {
                return Err(crate::HostIntegrationError::new("apply rejected"));
            }
            let attempt = {
                let mut applied = self.applied.lock().unwrap();
                applied.push(endpoint);
                applied.len()
            };
            if let Some(pause) = &self.apply_pause {
                pause.wait(attempt);
            }
            Ok(crate::HostRestoreToken::new(42_u64))
        }

        fn restore(
            &self,
            token: &crate::HostRestoreToken,
        ) -> Result<(), crate::HostIntegrationError> {
            let token = *token.downcast_ref::<u64>().expect("test token type");
            let attempt = {
                let mut restored = self.restored.lock().unwrap();
                restored.push(token);
                restored.len()
            };
            if let Some(pause) = &self.restore_pause {
                pause.wait(attempt);
            }
            if self
                .restore_failures
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(crate::HostIntegrationError::new("restore rejected"));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelled_host_start_blocks_replacement_until_the_exact_restore_is_recoverable() {
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, receiver) = std::sync::mpsc::channel();
        let host = Arc::new(TestHost {
            restore_failures: AtomicUsize::new(1),
            apply_pause: Some(HostPause {
                attempt: 1,
                entered: entered.clone(),
                release: StdMutex::new(receiver),
            }),
            ..TestHost::default()
        });
        let start = {
            let service = service.clone();
            let integration = host.clone();
            tokio::spawn(async move {
                service
                    .start_runner_with_host(runner(None), HostIntegrationPlan { integration })
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        start.abort();
        assert!(start.await.unwrap_err().is_cancelled());

        let replacement = service.start_runner(runner(None));
        tokio::pin!(replacement);
        let waited = tokio::select! {
            biased;
            _ = &mut replacement => false,
            () = tokio::task::yield_now() => true,
        };
        release.send(()).unwrap();
        assert!(waited, "replacement overlapped the abandoned host apply");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), replacement)
                .await
                .unwrap(),
            Err(ServiceError::HostRestorePending)
        );
        assert_eq!(service.status(), ServiceStatus::Stopped);
        assert_eq!(*host.restored.lock().unwrap(), [42]);
        service.retry_host_restore().await.unwrap();
        assert_eq!(*host.restored.lock().unwrap(), [42, 42]);
        service.start_runner(runner(None)).await.unwrap();
        service.stop().await.unwrap();
    }

    #[tokio::test]
    async fn host_apply_failure_does_not_publish_runner() {
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let host = Arc::new(TestHost {
            apply_failure: true,
            ..TestHost::default()
        });
        let result = service
            .start_runner_with_host(runner(None), HostIntegrationPlan { integration: host })
            .await;
        assert!(matches!(result, Err(ServiceError::HostApply(_))));
        assert_eq!(service.status(), ServiceStatus::Stopped);
    }

    #[tokio::test]
    async fn failed_host_restore_retries_with_the_exact_token() {
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let host = Arc::new(TestHost::default());
        host.restore_failures.store(1, Ordering::Relaxed);
        service
            .start_runner_with_host(
                runner(None),
                HostIntegrationPlan {
                    integration: host.clone(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            service.stop().await,
            Err(ServiceError::HostRestore(_))
        ));
        assert!(service.has_pending_host_restore());
        assert_eq!(
            service.start_runner(runner(None)).await,
            Err(ServiceError::HostRestorePending)
        );
        service.retry_host_restore().await.unwrap();
        assert!(!service.has_pending_host_restore());
        assert_eq!(*host.restored.lock().unwrap(), [42, 42]);
        assert_eq!(service.status(), ServiceStatus::Stopped);
    }

    #[tokio::test]
    async fn disconnecting_restore_waiter_keeps_the_exact_token_after_another_failure() {
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, receiver) = std::sync::mpsc::channel();
        let host = Arc::new(TestHost {
            restore_failures: AtomicUsize::new(2),
            restore_pause: Some(HostPause {
                attempt: 2,
                entered: entered.clone(),
                release: StdMutex::new(receiver),
            }),
            ..TestHost::default()
        });
        service
            .start_runner_with_host(
                runner(None),
                HostIntegrationPlan {
                    integration: host.clone(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            service.stop().await,
            Err(ServiceError::HostRestore(_))
        ));

        let waiting_service = service.clone();
        let retry = tokio::spawn(async move { waiting_service.retry_host_restore().await });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        retry.abort();
        assert!(retry.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(5), service.retry_host_restore())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*host.restored.lock().unwrap(), [42, 42, 42]);
        assert_eq!(service.status(), ServiceStatus::Stopped);
    }

    #[tokio::test]
    async fn dropping_the_last_service_owner_cancels_and_restores() {
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let host = Arc::new(TestHost::default());
        service
            .start_runner_with_host(
                runner(None),
                HostIntegrationPlan {
                    integration: host.clone(),
                },
            )
            .await
            .unwrap();
        drop(service);
        assert_eq!(*host.restored.lock().unwrap(), [42]);
    }

    #[tokio::test]
    async fn restart_expedites_idle_cleanup_already_holding_the_lifecycle_lock() {
        use transmog_core::intercept::{HookLimits, InterceptorChainFactory};
        use transmog_runtime::{ClientIdentityResolver, ProxyConfig, RuntimeLimits};
        use transmog_tls::{
            CachedMitmCertificateResolver, ProxyCa, SystemTrustSource, TrustSnapshot,
        };

        struct StalledIdentity {
            entered: tokio::sync::Notify,
            release: StdMutex<std::sync::mpsc::Receiver<()>>,
        }
        impl ClientIdentityResolver for StalledIdentity {
            fn resolve(&self, _: SocketAddr, _: SocketAddr) -> transmog_core::ClientIdentity {
                self.entered.notify_one();
                let _ = self
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                transmog_core::ClientIdentity::LocalUnknown
            }
        }
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let identity = Arc::new(StalledIdentity {
            entered: tokio::sync::Notify::new(),
            release: StdMutex::new(release_rx),
        });
        let certificates = Arc::new(
            CachedMitmCertificateResolver::new(
                ProxyCa::generate("Idle cleanup restart test", 2).unwrap(),
                16,
                1,
            )
            .unwrap(),
        );
        let trust = Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).unwrap());
        let server = ProxyServer::bind_with_components(
            ProxyConfig {
                limits: RuntimeLimits {
                    shutdown_timeout: Duration::from_mins(1),
                    ..RuntimeLimits::default()
                },
                ..ProxyConfig::default()
            },
            trust.clone(),
            ProxyComponents::new(
                InterceptorChainFactory::new(Vec::new(), HookLimits::default()),
                certificates,
            )
            .with_client_identity_resolver(identity.clone()),
        )
        .await
        .unwrap();
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let endpoint = service.start(server).await.unwrap();
        let _idle = tokio::net::TcpStream::connect(endpoint).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), identity.entered.notified())
            .await
            .unwrap();
        service.begin_drain().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while !matches!(service.status(), ServiceStatus::Stopping { .. }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // This is the Start path even when the old run has sealed and removed
        // its task from the lifecycle. It must not wait out the 60-second grace.
        assert!(
            !tokio::time::timeout(Duration::from_secs(1), service.resume_drain())
                .await
                .expect("Start waited for idle connection cleanup")
                .unwrap()
        );
        assert_eq!(service.status(), ServiceStatus::Stopped);
        release_tx.send(()).unwrap();
        let mut config = ProxyConfig::default();
        config.listener.listen_addr = endpoint;
        let restarted = ProxyServer::bind(
            config,
            ProxyCa::generate("Idle cleanup new run", 2).unwrap(),
            trust,
            Arc::new(transmog_core::intercept::NoopInterceptorFactory),
        )
        .await
        .unwrap();
        assert_eq!(service.start(restarted).await.unwrap(), endpoint);
        assert!(matches!(service.status(), ServiceStatus::Running { .. }));
        service.stop().await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // Streaming drain, resume, and restart share one owned run.
    async fn drain_restores_first_keeps_a_stream_alive_and_resume_invalidates_old_shutdown() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use transmog_runtime::ProxyConfig;
        use transmog_tls::{ProxyCa, SystemTrustSource, TrustSnapshot};
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let origin_task = tokio::spawn(async move {
            let (mut socket, _) = origin.accept().await.unwrap();
            let mut header = Vec::new();
            let mut byte = [0];
            while !header.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).await.unwrap();
                header.push(byte[0]);
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nA")
                .await
                .unwrap();
            ready_tx.send(()).unwrap();
            finish_rx.await.unwrap();
            socket.write_all(b"BCD").await.unwrap();
        });
        let service = ApplicationSessionService::new(ServiceConfig::default()).unwrap();
        let apply_entered = Arc::new(tokio::sync::Notify::new());
        let (release_apply, apply_receiver) = std::sync::mpsc::channel();
        let host = Arc::new(TestHost {
            apply_pause: Some(HostPause {
                attempt: 2,
                entered: apply_entered.clone(),
                release: StdMutex::new(apply_receiver),
            }),
            ..TestHost::default()
        });
        let server = ProxyServer::bind(
            ProxyConfig {
                limits: transmog_runtime::RuntimeLimits {
                    shutdown_timeout: Duration::from_millis(50),
                    ..transmog_runtime::RuntimeLimits::default()
                },
                ..ProxyConfig::default()
            },
            ProxyCa::generate("Drain test", 2).unwrap(),
            Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).unwrap()),
            Arc::new(transmog_core::intercept::NoopInterceptorFactory),
        )
        .await
        .unwrap();
        let endpoint = service
            .start_with_host(
                server,
                HostIntegrationPlan {
                    integration: host.clone(),
                },
            )
            .await
            .unwrap();
        let _idle = tokio::net::TcpStream::connect(endpoint).await.unwrap();
        let client = tokio::spawn(async move {
            let mut socket = tokio::net::TcpStream::connect(endpoint).await.unwrap();
            socket.write_all(format!("GET http://{origin_addr}/ HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = Vec::new();
            socket.read_to_end(&mut response).await.unwrap();
            response
        });
        ready_rx.await.unwrap();
        assert!(matches!(
            service.begin_drain().await.unwrap(),
            ServiceStatus::Draining { .. }
        ));
        assert_eq!(
            host.restored.lock().unwrap().len(),
            1,
            "Host restoration waited for the response"
        );
        assert!(service.proxy_control().unwrap().activity().requests > 0);
        // Connection cleanup deadlines must not time out admitted requests.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(matches!(service.status(), ServiceStatus::Draining { .. }));
        host.restore_failures.store(1, Ordering::Relaxed);
        let requesting_service = service.clone();
        let resume = tokio::spawn(async move { requesting_service.resume_drain().await });
        tokio::time::timeout(Duration::from_secs(5), apply_entered.notified())
            .await
            .unwrap();
        resume.abort();
        assert!(resume.await.unwrap_err().is_cancelled());
        release_apply.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), service.retry_host_restore())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(service.status(), ServiceStatus::Draining { .. }));
        assert_eq!(*host.restored.lock().unwrap(), [42, 42, 42]);
        assert!(service.resume_drain().await.unwrap());
        assert_eq!(host.applied.lock().unwrap().len(), 3);
        assert!(matches!(service.status(), ServiceStatus::Running { .. }));
        assert!(matches!(
            service.begin_drain().await.unwrap(),
            ServiceStatus::Draining { .. }
        ));
        assert_eq!(host.restored.lock().unwrap().len(), 4);
        finish_tx.send(()).unwrap();
        origin_task.await.unwrap();
        let response = client.await.unwrap();
        assert!(
            response.ends_with(b"ABCD"),
            "An in-flight response was truncated"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while service.status() != ServiceStatus::Stopped {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("An idle connected client blocked shutdown");
        assert_eq!(
            host.restored.lock().unwrap().len(),
            4,
            "Old drain restored host state a second time"
        );
        let mut config = ProxyConfig::default();
        config.listener.listen_addr = endpoint;
        let restarted = ProxyServer::bind(
            config,
            ProxyCa::generate("Restart after drain test", 2).unwrap(),
            Arc::new(TrustSnapshot::load(&SystemTrustSource, 2).unwrap()),
            Arc::new(transmog_core::intercept::NoopInterceptorFactory),
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), service.start(restarted))
                .await
                .expect("Completed shutdown blocked restart")
                .unwrap(),
            endpoint
        );
        assert!(matches!(service.status(), ServiceStatus::Running { .. }));
        service.stop().await.unwrap();
    }
}
