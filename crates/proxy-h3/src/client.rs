use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    net::SocketAddr,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use boring::{hash::MessageDigest, rand::rand_bytes};
use bytes::Bytes;
use quiche::h3::NameValue;
use thiserror::Error;
use tokio::{
    net::UdpSocket,
    sync::{Mutex, mpsc, oneshot, watch},
    time::sleep,
};
use transmog_core::{
    BodyFrame, BodyStream, BodyStreamError, BodyStreamSender, CanonicalRequest, CanonicalResponse,
    HeaderBlock, HeaderField, HttpLegVersion, MessageKind, ResponseHead, StreamingRequest,
    StreamingResponse, TranslationOptions, prepare_headers,
};
use transmog_network::{
    HappyEyeballsConfig, HappyEyeballsError, race_candidates_with_retry, resolve_candidates,
};
use transmog_tls::session_cache::{SessionCache, SessionLifetime};
use transmog_tls::{TrustError, UpstreamTlsContextFactory};

use crate::{H3ConfigError, H3TransportLimits};

use transmog_core::performance::{
    ConnectionSetupTime, Milestone, PerformanceRecorder, ProtocolObservation, QuicObservation,
    TransportObservation, TransportOutcome,
};

const MAX_DATAGRAM_SIZE: usize = 1_350;
// Chromium advertises the Ethernet MTU minus IPv4/UDP overhead. Sending is
// still bounded independently; Initial padding is handled by quiche.
const MAX_RECEIVE_UDP_PAYLOAD: usize = 1_472;
const MAX_UDP_PACKET_SIZE: usize = 65_535;

/// Evidence captured from one verified quiche HTTP/3 exchange.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct H3Telemetry {
    /// Negotiated HTTP/3 ALPN.
    pub alpn: String,
    /// UDP peer selected for the exchange.
    pub peer_addr: SocketAddr,
    /// SHA-256 fingerprints for the received peer chain, leaf first.
    pub peer_chain_sha256: Vec<String>,
    /// Immutable trust generation used to create the connection.
    pub trust_generation: u64,
}

/// Canonical response and transport evidence from quiche.
#[derive(Clone, Debug)]
pub struct H3OriginResponse {
    /// Protocol-neutral response.
    pub response: CanonicalResponse,
    /// Verified transport evidence.
    pub telemetry: H3Telemetry,
}

/// Streaming canonical response and transport evidence from quiche.
#[derive(Debug)]
pub struct H3StreamingResponse {
    /// Protocol-neutral response head and backpressured body.
    pub response: StreamingResponse,
    /// Verified transport evidence.
    pub telemetry: H3Telemetry,
}

/// Direct Tokio driver over quiche using the shared `BoringSSL` context.
#[derive(Clone, Debug)]
pub struct H3OriginClient {
    protocols: transmog_core::connection_policy::OutboundProtocolPolicy,
    network_isolation: transmog_core::connection_policy::NetworkIsolationKey,
    performance: Option<PerformanceRecorder>,
    tls: UpstreamTlsContextFactory,
    limits: H3TransportLimits,
    happy_eyeballs: HappyEyeballsConfig,
    pool: Arc<Mutex<HashMap<PoolKey, PoolEntry>>>,
    connections: Arc<tokio::sync::Semaphore>,
    tickets: Arc<SessionCache<TicketKey, Vec<u8>>>,
}

impl H3OriginClient {
    /// Replaces TLS and cached sessions while retaining the physical connection limit.
    #[must_use]
    pub fn with_tls_factory(mut self, tls: UpstreamTlsContextFactory) -> Self {
        self.tls = tls;
        self.pool = Arc::new(Mutex::new(HashMap::new()));
        self.tickets = Arc::new(SessionCache::default());
        self
    }

    /// Releases idle sessions in a retired generation; admitted streams finish normally.
    pub async fn retire_cached_connections(&self) {
        let entries = self
            .pool
            .lock()
            .await
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        retire_entries(entries).await;
    }
    /// Shares live admission restrictions while preserving established QUIC sessions.
    #[must_use]
    pub fn with_outbound_protocols(
        mut self,
        policy: transmog_core::connection_policy::OutboundProtocolPolicy,
    ) -> Self {
        self.protocols = policy;
        self
    }
    /// Selects the caller/session partition while retaining the shared bounded registry.
    #[must_use]
    pub fn with_network_isolation(
        mut self,
        key: transmog_core::connection_policy::NetworkIsolationKey,
    ) -> Self {
        self.tls = self
            .tls
            .clone()
            .for_client_certificate_caller(format!("{key:?}"));
        self.network_isolation = key;
        self
    }
    /// Associates measurements with an exchange while sharing the original QUIC pool.
    #[must_use]
    pub fn with_performance(mut self, performance: Option<PerformanceRecorder>) -> Self {
        self.performance = performance;
        self
    }

    /// Installs a controller in a fresh caller/run pool.
    #[must_use]
    pub fn with_client_certificate_resolver(
        mut self,
        resolver: Arc<dyn transmog_tls::client_authentication::ClientAuthenticationResolver>,
        caller: impl Into<String>,
    ) -> Self {
        self.tls = self.tls.with_client_certificate_resolver(resolver, caller);
        self.pool = Arc::new(Mutex::new(HashMap::new()));
        self.tickets = Arc::new(SessionCache::default());
        self.connections = connection_slots(self.limits);
        self
    }

    /// Creates an HTTP/3 client tied to one immutable trust generation.
    pub fn new(tls: UpstreamTlsContextFactory, limits: H3TransportLimits) -> Self {
        Self::with_happy_eyeballs(tls, limits, HappyEyeballsConfig::default())
    }

    /// Creates an HTTP/3 client with explicit Happy Eyeballs policy.
    pub fn with_happy_eyeballs(
        tls: UpstreamTlsContextFactory,
        limits: H3TransportLimits,
        happy_eyeballs: HappyEyeballsConfig,
    ) -> Self {
        Self {
            tls,
            protocols: transmog_core::connection_policy::OutboundProtocolPolicy::default(),
            network_isolation: transmog_core::connection_policy::NetworkIsolationKey::shared(),
            limits,
            happy_eyeballs,
            pool: Arc::new(Mutex::new(HashMap::new())),
            connections: connection_slots(limits),
            performance: None,
            tickets: Arc::new(SessionCache::default()),
        }
    }

    /// Sends one bounded canonical request to an HTTP/3 origin.
    ///
    /// `peer_port` may come from a validated same-host Alt-Svc entry. The
    /// request's original authority remains in `:authority` and in hostname
    /// verification/SNI.
    ///
    /// # Errors
    ///
    /// Returns [`H3OriginError`] for DNS, UDP, QUIC, HTTP/3, verification, or
    /// canonical translation failures. No protocol fallback occurs here.
    pub async fn execute(
        &self,
        request: CanonicalRequest,
        peer_port: u16,
        max_response_bytes: usize,
    ) -> Result<H3OriginResponse, H3OriginError> {
        self.execute_with_response_end(request, peer_port, max_response_bytes)
            .await
            .map(|(response, _)| response)
    }

    /// Buffers one response and reports if its final head ended the stream.
    ///
    /// # Errors
    /// Returns the same transport and body errors as [`Self::execute`].
    pub async fn execute_with_response_end(
        &self,
        request: CanonicalRequest,
        peer_port: u16,
        max_response_bytes: usize,
    ) -> Result<(H3OriginResponse, bool), H3OriginError> {
        let host = request.head.target.host.clone();
        let origin_port = request.head.target.port;
        let prepared = PreparedRequest::new(request)?;
        self.execute_prepared_buffered(host, origin_port, prepared, peer_port, max_response_bytes)
            .await
    }

    /// Streams a bounded request body into one pooled HTTP/3 stream.
    ///
    /// The response remains available through the explicitly bounded
    /// compatibility type.
    ///
    /// # Errors
    ///
    /// Returns [`H3OriginError`] for canonical translation, pool, QUIC, HTTP/3,
    /// or certificate-verification failures.
    pub async fn execute_streaming_request(
        &self,
        request: StreamingRequest,
        peer_port: u16,
        max_response_bytes: usize,
    ) -> Result<H3OriginResponse, H3OriginError> {
        let host = request.head.target.host.clone();
        let origin_port = request.head.target.port;
        let prepared = PreparedRequest::streaming(request)?;
        self.execute_prepared_buffered(host, origin_port, prepared, peer_port, max_response_bytes)
            .await
            .map(|(response, _)| response)
    }

    /// Streams both sides of an exchange over one pooled HTTP/3 request
    /// stream, returning as soon as the final response head is available.
    ///
    /// # Errors
    ///
    /// Returns [`H3OriginError`] for failures before a final response head.
    /// Later body failures are carried by the returned body stream.
    pub async fn execute_duplex_streaming(
        &self,
        request: StreamingRequest,
        peer_port: u16,
        max_response_bytes: usize,
        body_channel_capacity: NonZeroUsize,
    ) -> Result<H3StreamingResponse, H3OriginError> {
        let host = request.head.target.host.clone();
        let origin_port = request.head.target.port;
        let prepared = PreparedRequest::streaming(request)?;
        self.tls.prepare_trust().await?;
        let key = self.pool_key(host, origin_port, peer_port);
        let (body_sender, body) = BodyStream::channel(body_channel_capacity);
        let (head_completion, head_result) = oneshot::channel();
        self.submit(
            &key,
            DriverCommand {
                lease: None,
                performance: self.performance.clone(),
                request: prepared,
                response: ResponseTarget::Streaming {
                    head_completion: Some(head_completion),
                    body_sender,
                    bytes: 0,
                    limit: max_response_bytes,
                    pending: VecDeque::new(),
                    finished: false,
                },
            },
        )
        .await?;
        let StreamingHead {
            head,
            telemetry,
            ended_at_headers,
        } = head_result
            .await
            .map_err(|_| H3OriginError::PoolDriverStopped)??;
        let body = if ended_at_headers {
            body.with_end_at_headers()
        } else {
            body
        };
        Ok(H3StreamingResponse {
            response: StreamingResponse { head, body },
            telemetry,
        })
    }

    async fn execute_prepared_buffered(
        &self,
        host: String,
        origin_port: u16,
        prepared: PreparedRequest,
        peer_port: u16,
        max_response_bytes: usize,
    ) -> Result<(H3OriginResponse, bool), H3OriginError> {
        self.tls.prepare_trust().await?;
        let key = self.pool_key(host, origin_port, peer_port);
        let (completion, result) = oneshot::channel();
        self.submit(
            &key,
            DriverCommand {
                lease: None,
                performance: self.performance.clone(),
                request: prepared,
                response: ResponseTarget::Buffered {
                    accumulator: ResponseAccumulator::new(max_response_bytes),
                    completion,
                },
            },
        )
        .await?;
        result.await.map_err(|_| H3OriginError::PoolDriverStopped)?
    }

    fn pool_key(&self, host: String, origin_port: u16, peer_port: u16) -> PoolKey {
        static NEXT_SCOPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let scope = if self.protocols.reuse_connections()
            && self
                .tls
                .permits_client_certificate_reuse(&host, origin_port)
        {
            0
        } else {
            NEXT_SCOPE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        };
        PoolKey {
            host,
            origin_port,
            scope,
            authentication_generation: self.tls.client_certificate_generation(),
            network_isolation: self.network_isolation.clone(),
            peer_port,
            trust_epoch: self.tls.trust_epoch(),
        }
    }

    async fn submit(&self, key: &PoolKey, mut command: DriverCommand) -> Result<(), H3OriginError> {
        for _ in 0..2 {
            let (sender, lease) = self.sender_for(key).await?;
            command.lease = Some(lease);
            match sender.send(command).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    command = error.0;
                    self.remove_sender(key, &sender).await;
                }
            }
        }
        Err(H3OriginError::PoolDriverStopped)
    }

    async fn sender_for(
        &self,
        key: &PoolKey,
    ) -> Result<(mpsc::Sender<DriverCommand>, RequestLease), H3OriginError> {
        self.limits.validate()?;
        loop {
            self.tls.prepare_trust().await?;
            let generation = self.tls.client_certificate_generation();
            let trust_epoch = self.tls.trust_epoch();
            if key.trust_epoch != trust_epoch {
                return Err(TrustError::LocalPolicy(
                    "Certificate trust changed during HTTP/3 admission; retry the request.".into(),
                )
                .into());
            }
            let mut pool = self.pool.lock().await;
            let mut retired = Vec::new();
            pool.retain(|key, entry| {
                if entry.sender.is_closed()
                    || key.authentication_generation != generation
                    || key.trust_epoch != trust_epoch
                {
                    retired.push(entry.clone());
                    false
                } else {
                    true
                }
            });
            if !retired.is_empty() {
                drop(pool);
                retire_entries(retired).await;
                continue;
            }
            if let Some(entry) = pool.get(key) {
                return Ok(entry.borrow_request());
            }
            if !self.protocols.snapshot().http3 {
                return Err(H3OriginError::ProtocolDisabled);
            }
            if pool.len() >= self.limits.max_pool_entries {
                return Err(H3OriginError::PoolCapacityExceeded {
                    limit: self.limits.max_pool_entries,
                });
            }

            let reservation = self.connections.clone().try_acquire_owned().map_err(|_| {
                H3OriginError::PoolCapacityExceeded {
                    limit: self.limits.max_pool_entries,
                }
            })?;

            let (sender, receiver) = mpsc::channel(self.limits.pending_requests_per_connection);
            let (stopped, stopping) = watch::channel(false);
            let abort = self.start_connection(key, &sender, receiver, reservation, stopped);
            let entry = PoolEntry {
                sender,
                requests: Arc::new(AtomicUsize::new(0)),
                abort,
                stopped: stopping,
            };
            let borrowed = entry.borrow_request();
            if key.scope == 0 {
                pool.insert(key.clone(), entry);
            }
            drop(pool);
            return Ok(borrowed);
        }
    }

    fn start_connection(
        &self,
        key: &PoolKey,
        sender: &mpsc::Sender<DriverCommand>,
        receiver: mpsc::Receiver<DriverCommand>,
        reservation: tokio::sync::OwnedSemaphorePermit,
        stopped: watch::Sender<bool>,
    ) -> tokio::task::AbortHandle {
        let registry = Arc::downgrade(&self.pool);
        // The driver must not keep its own input channel alive when every
        // admitted producer and the pool entry have been dropped.
        let cached_sender = (key.scope == 0).then(|| sender.downgrade());
        // Reserve this key under the registry lock, then establish independently.
        // Other origins and callers continue while this peer awaits a certificate.
        let tls = self
            .tls
            .clone()
            .for_client_certificate_epoch(key.authentication_generation);
        let key = key.clone();
        let mut ticket_key = key.clone();
        // Physical no-reuse scopes do not forbid TLS session resumption.
        ticket_key.scope = 0;
        let tickets = tls
            .permits_session_resumption(&key.host, key.origin_port)
            .then(|| TicketPartition {
                cache: self.tickets.clone(),
                key: ticket_key,
            });
        let limits = self.limits;
        let happy = self.happy_eyeballs;
        let performance = self.performance.clone();
        // Field drop order guarantees release before notification even if the
        // spawned future is aborted before its first poll.
        let reservation = DriverReservation {
            _permit: reservation,
            _stopped: DriverStopped(stopped),
        };
        let task = tokio::spawn(async move {
            let _reservation = reservation;
            let mut receiver = receiver;
            let Some(mut first) = receiver.recv().await else {
                return;
            };
            let result = {
                let connect = H3ConnectionDriver::connect(
                    key.host.clone(),
                    key.origin_port,
                    key.peer_port,
                    tls.clone(),
                    limits,
                    happy,
                    performance,
                    tickets,
                );
                tokio::pin!(connect);
                loop {
                    tokio::select! {
                        result = &mut connect => break result,
                        () = sleep(std::time::Duration::from_millis(5)) => {
                            if first.response.is_cancelled() {
                                let mut replacement = None;
                                while let Ok(command) = receiver.try_recv() { if !command.response.is_cancelled() { replacement = Some(command); break; } }
                                let Some(command) = replacement else { return; };
                                first = command;
                            }
                        }
                    }
                }
            };
            match result {
                Ok(driver) => {
                    let identity = driver.authentication.as_ref().and_then(transmog_tls::client_authentication::ClientAuthenticationAttempt::selected_identity);
                    if !tls.permits_selected_client_certificate_reuse(
                        &key.host,
                        key.origin_port,
                        identity.as_deref(),
                    ) && let (Some(registry), Some(sender)) = (
                        registry.upgrade(),
                        cached_sender.as_ref().and_then(mpsc::WeakSender::upgrade),
                    ) {
                        let mut pool = registry.lock().await;
                        if pool
                            .get(&key)
                            .is_some_and(|current| current.sender.same_channel(&sender))
                        {
                            pool.remove(&key);
                        }
                    }
                    drop(cached_sender);
                    Box::pin(driver.run(receiver, Some(first))).await;
                }
                Err(error) => {
                    let authentication = matches!(error, H3OriginError::ClientAuthenticationFailed);
                    let message = error.to_string();
                    first.response.fail(error);
                    receiver.close();
                    while let Some(command) = receiver.recv().await {
                        command.response.fail(if authentication {
                            H3OriginError::ClientAuthenticationFailed
                        } else {
                            H3OriginError::ConnectionFailed(message.clone())
                        });
                    }
                }
            }
        });
        task.abort_handle()
    }

    async fn remove_sender(&self, key: &PoolKey, sender: &mpsc::Sender<DriverCommand>) {
        let mut pool = self.pool.lock().await;
        if pool
            .get(key)
            .is_some_and(|current| current.sender.same_channel(sender))
        {
            pool.remove(key);
        }
    }
}

fn connection_slots(limits: H3TransportLimits) -> Arc<tokio::sync::Semaphore> {
    // Keep the infallible client constructors compatible. Admission reports the
    // validated configuration error before creating any channel or connection.
    Arc::new(tokio::sync::Semaphore::new(if limits.validate().is_ok() {
        limits.max_pool_entries
    } else {
        0
    }))
}

#[derive(Clone, Debug)]
struct PoolEntry {
    sender: mpsc::Sender<DriverCommand>,
    requests: Arc<AtomicUsize>,
    abort: tokio::task::AbortHandle,
    stopped: watch::Receiver<bool>,
}
impl PoolEntry {
    fn borrow_request(&self) -> (mpsc::Sender<DriverCommand>, RequestLease) {
        self.requests.fetch_add(1, Ordering::AcqRel);
        (self.sender.clone(), RequestLease(self.requests.clone()))
    }
}
struct RequestLease(Arc<AtomicUsize>);
impl Drop for RequestLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
struct DriverStopped(watch::Sender<bool>);
impl Drop for DriverStopped {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}
struct DriverReservation {
    _permit: tokio::sync::OwnedSemaphorePermit,
    _stopped: DriverStopped,
}
async fn retire_entries(entries: Vec<PoolEntry>) {
    let mut stopping = Vec::new();
    for entry in entries {
        // Leases are acquired under the registry lock and survive queued sends,
        // connection establishment and active response streaming. A zero count
        // proves there is no admitted exchange to interrupt or future sender.
        if entry.requests.load(Ordering::Acquire) != 0 {
            continue;
        }
        entry.abort.abort();
        stopping.push(entry.stopped);
        drop(entry.sender);
    }
    // Abort every idle owner before awaiting cleanup so cancellation of this
    // admission cannot strand later entries with their physical permits.
    for mut stopped in stopping {
        while !*stopped.borrow_and_update() {
            if stopped.changed().await.is_err() {
                break;
            }
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct PoolKey {
    origin_port: u16,
    authentication_generation: u64,
    scope: u64,
    network_isolation: transmog_core::connection_policy::NetworkIsolationKey,
    host: String,
    peer_port: u16,
    trust_epoch: transmog_tls::local_trust::TrustEpoch,
}

#[derive(Clone)]
struct TicketPartition {
    cache: Arc<SessionCache<TicketKey, Vec<u8>>>,
    key: PoolKey,
}
#[derive(Clone, Debug, Eq, PartialEq)]
struct TicketKey {
    partition: PoolKey,
    peer: std::net::IpAddr,
    ech: Option<Vec<u8>>,
}

struct DriverCommand {
    performance: Option<PerformanceRecorder>,
    request: PreparedRequest,
    response: ResponseTarget,
    lease: Option<RequestLease>,
}

struct ActiveRequest {
    performance: Option<PerformanceRecorder>,
    transport: TransportObservation,
    body: ActiveRequestBody,
    response: ResponseTarget,
    lease: Option<RequestLease>,
}

struct StreamingHead {
    head: ResponseHead,
    telemetry: H3Telemetry,
    ended_at_headers: bool,
}

enum ResponseTarget {
    Buffered {
        accumulator: ResponseAccumulator,
        completion: oneshot::Sender<Result<(H3OriginResponse, bool), H3OriginError>>,
    },
    Streaming {
        head_completion: Option<oneshot::Sender<Result<StreamingHead, H3OriginError>>>,
        body_sender: BodyStreamSender,
        bytes: usize,
        limit: usize,
        pending: VecDeque<Result<BodyFrame, BodyStreamError>>,
        finished: bool,
    },
}

impl ResponseTarget {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Buffered { completion, .. } => completion.is_closed(),
            Self::Streaming {
                head_completion,
                body_sender,
                ..
            } => {
                head_completion
                    .as_ref()
                    .is_some_and(oneshot::Sender::is_closed)
                    || (head_completion.is_none() && body_sender.is_closed())
            }
        }
    }

    fn fail(self, error: H3OriginError) {
        match self {
            Self::Buffered { completion, .. } => {
                let _ = completion.send(Err(error));
            }
            Self::Streaming {
                head_completion: Some(completion),
                ..
            } => {
                let _ = completion.send(Err(error));
            }
            Self::Streaming {
                body_sender,
                head_completion: None,
                ..
            } => {
                tokio::spawn(async move {
                    let _ = body_sender
                        .send(Err(BodyStreamError::Failed(error.to_string())))
                        .await;
                });
            }
        }
    }
}

struct HandshakeWake(Arc<tokio::sync::Notify>);
impl std::task::Wake for HandshakeWake {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one();
    }
}

async fn drive_authenticated_handshake<F: Future>(
    authentication: Option<&transmog_tls::client_authentication::ClientAuthenticationAttempt>,
    ready: &Arc<tokio::sync::Notify>,
    future: F,
) -> F::Output {
    if let Some(attempt) = authentication {
        let waker = std::task::Waker::from(Arc::new(HandshakeWake(ready.clone())));
        // Certificate completion must notify the reactor throughout each poll,
        // without a temporary registration of the task waker between polls.
        attempt.drive_with_waker(future, waker).await
    } else {
        future.await
    }
}

struct H3ConnectionDriver {
    handshake_ready: Arc<tokio::sync::Notify>,
    host: String,
    origin_port: u16,
    authentication: Option<transmog_tls::client_authentication::ClientAuthenticationAttempt>,
    capture: transmog_tls::TlsCapture,
    tls: UpstreamTlsContextFactory,
    limits: H3TransportLimits,
    socket: UdpSocket,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    connection: quiche::Connection,
    h3_config: quiche::h3::Config,
    transport: TransportObservation,
    setup_timings: Vec<ConnectionSetupTime>,
    uses: u64,
    ech: Option<transmog_tls::ech::EchOffer>,
    tickets: Option<TicketPartition>,
    ticket_generation: u64,
    last_ticket: Option<Vec<u8>>,
}

impl H3ConnectionDriver {
    #[allow(clippy::too_many_arguments)] // Transport setup and its isolated ticket partition.
    #[allow(clippy::too_many_lines)] // Ordered service alternatives, each with address racing and correct timing.
    async fn connect(
        host: String,
        origin_port: u16,
        peer_port: u16,
        tls: UpstreamTlsContextFactory,
        limits: H3TransportLimits,
        happy_eyeballs: HappyEyeballsConfig,
        performance: Option<PerformanceRecorder>,
        tickets: Option<TicketPartition>,
    ) -> Result<Self, H3OriginError> {
        let dns_begin = Instant::now();
        // Alt-Svc destinations also resolve HTTPS metadata. Identity remains the
        // logical origin; discovery uses the actual destination's service port.
        let offers = tls.ech_offers(&host, peer_port, vec!["h3".into()]).await;
        let discovery_done = Instant::now();
        let mut dns_elapsed = discovery_done.duration_since(dns_begin);
        let mut dns_timings = vec![ConnectionSetupTime {
            phase: "dns",
            began: dns_begin,
            ended: discovery_done,
        }];
        let offers = if offers.is_empty() {
            vec![None]
        } else {
            offers.into_iter().map(Some).collect()
        };
        let mut last_error = H3OriginError::DnsNoAddresses(host.clone());
        for ech in offers {
            let endpoint = ech
                .as_ref()
                .map_or(host.as_str(), |offer| offer.endpoint.as_str());
            let endpoint_port = ech.as_ref().map_or(peer_port, |offer| offer.port);
            let resolution_begin = Instant::now();
            let resolved = resolve_candidates(endpoint, endpoint_port, happy_eyeballs).await;
            let dns_done = Instant::now();
            dns_elapsed += dns_done.duration_since(resolution_begin);
            dns_timings.push(ConnectionSetupTime {
                phase: "dns",
                began: resolution_begin,
                ended: dns_done,
            });
            let candidates = match resolved {
                Ok(candidates) if !candidates.is_empty() => candidates,
                Ok(_) => {
                    last_error = H3OriginError::DnsNoAddresses(endpoint.to_owned());
                    continue;
                }
                Err(error) => {
                    last_error = error.into();
                    continue;
                }
            };
            match race_candidates_with_retry(
                candidates,
                happy_eyeballs,
                |peer_addr| {
                    Self::connect_address(
                        host.clone(),
                        origin_port,
                        peer_addr,
                        tls.clone(),
                        limits,
                        performance.clone(),
                        tickets.clone(),
                        ech.clone(),
                    )
                },
                H3OriginError::permits_endpoint_fallback,
            )
            .await
            {
                Ok((mut driver, _)) => {
                    if host.parse::<std::net::IpAddr>().is_err() {
                        driver.transport.dns_micros =
                            Some(u64::try_from(dns_elapsed.as_micros()).unwrap_or(u64::MAX));
                        driver.setup_timings.splice(0..0, dns_timings);
                    }
                    return Ok(driver);
                }
                Err(HappyEyeballsError::NoCandidates) => {
                    last_error = H3OriginError::DnsNoAddresses(endpoint.to_owned());
                }
                Err(HappyEyeballsError::AttemptsFailed(error)) => {
                    if !error.permits_endpoint_fallback() {
                        return Err(error);
                    }
                    last_error = error;
                }
            }
        }
        Err(last_error)
    }

    #[allow(clippy::too_many_arguments)] // Physical endpoint plus frozen TLS, tickets and service binding.
    #[allow(clippy::too_many_lines)] // Constructs and establishes one owned physical QUIC handshake.
    async fn connect_address(
        host: String,
        origin_port: u16,
        peer_addr: SocketAddr,
        tls: UpstreamTlsContextFactory,
        limits: H3TransportLimits,
        performance: Option<PerformanceRecorder>,
        tickets: Option<TicketPartition>,
        ech: Option<transmog_tls::ech::EchOffer>,
    ) -> Result<Self, H3OriginError> {
        let setup_begin = Instant::now();
        tls.prepare_trust().await?;
        let tls = tls.for_connection();
        let bind_addr = if peer_addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let socket = UdpSocket::bind(bind_addr).await?;
        socket.connect(peer_addr).await?;
        let local_addr = socket.local_addr()?;

        let mut evidence = tls
            .capture(Some(host.clone()), vec!["h3".into()])
            .snapshot();
        evidence.offered_versions = vec!["TLSv1.3".into()];
        let capture = transmog_tls::TlsCapture::new(evidence);
        let authentication = tls.client_certificate_attempt(
            &host,
            origin_port,
            tls.client_certificate_admission_generation(),
            capture.clone(),
        );
        let mut config = crate::config::build_quiche_config_authenticated(
            &tls,
            limits,
            Some(&capture),
            authentication.as_ref(),
        )?;
        config.set_max_recv_udp_payload_size(MAX_RECEIVE_UDP_PAYLOAD);
        config.set_max_send_udp_payload_size(MAX_DATAGRAM_SIZE);
        config.set_initial_packet_size(1_250)?;
        config.omit_default_ack_parameters(true);
        config.enable_version_information();
        config.enable_chromium_wire_format();
        // Zero-length local CIDs already prohibit peer migration. The UDP
        // socket remains pinned, without adding Chrome's omitted migration TP.
        config.set_disable_active_migration(false);
        let mut random = [0_u8; 8];
        rand_bytes(&mut random)?;
        let reserved = 31 * (u64::from_le_bytes(random) % ((1_u64 << 62) / 31 - 1)) + 27;
        // Chromium chooses a fresh 0–15 byte GREASE value for each handshake.
        let mut grease = [0_u8; 16];
        rand_bytes(&mut grease)?;
        let grease_len = usize::from(grease[0] & 0x0f);
        config.set_additional_transport_parameters(vec![
            quiche::UnknownTransportParameter {
                id: reserved,
                value: grease[1..][..grease_len].to_vec(),
            },
            // Requests the optional ORIGIN frame experiment. Unknown H3 frames
            // are safely consumed; advertised origins do not authorize reuse.
            quiche::UnknownTransportParameter {
                id: 0x3128,
                value: b"ORIG".to_vec(),
            },
        ])?;
        // Chromium requests zero-length server-to-client CIDs. The connected
        // UDP socket demultiplexes this connection; observation identity must
        // remain independent of a wire CID that is deliberately empty.
        let mut observation_id = [0_u8; 16];
        rand_bytes(&mut observation_id)?;
        let source_connection_id = quiche::ConnectionId::from_ref(&[]);
        let mut destination_id = [0_u8; 8];
        rand_bytes(&mut destination_id)?;
        let destination_id = quiche::ConnectionId::from_ref(&destination_id);
        let mut connection = quiche::connect_with_dcid(
            None,
            &source_connection_id,
            &destination_id,
            local_addr,
            peer_addr,
            &mut config,
        )?;
        transmog_tls::configure_quic_server_name(connection.as_mut(), &host)?;
        if tls
            .network_profile()
            .is_none_or(|profile| profile.settings.http3_alps)
        {
            transmog_tls::configure_h3_application_settings(connection.as_mut(), &[])?;
        }
        let handshake_ready = Arc::new(tokio::sync::Notify::new());
        connection
            .as_mut()
            .set_task_waker(Some(std::task::Waker::from(Arc::new(HandshakeWake(
                handshake_ready.clone(),
            )))));
        if let Some(offer) = &ech {
            if !offer.config.is_empty() {
                transmog_tls::configure_ech(connection.as_mut(), &offer.config)?;
            }
            transmog_tls::ech::record_ech_service(connection.as_mut(), offer);
        }
        let ticket_generation = tickets
            .as_ref()
            .map_or(0, |tickets| tickets.cache.generation());
        if let Some(tickets) = &tickets
            && let Some(ticket) = tickets.cache.take(&TicketKey {
                partition: tickets.key.clone(),
                peer: peer_addr.ip(),
                ech: ech
                    .as_ref()
                    .filter(|o| !o.config.is_empty())
                    .map(|o| {
                        boring::hash::hash(MessageDigest::sha256(), &o.config)
                            .map(|hash| hash.to_vec())
                    })
                    .transpose()?,
            })
        {
            connection.set_session(&ticket)?;
        }
        Box::pin(
            Self {
                handshake_ready,
                host,
                origin_port,
                authentication,
                capture,
                tls,
                limits,
                socket,
                local_addr,
                peer_addr,
                connection,
                h3_config: crate::config::http3_config()?,
                transport: TransportObservation {
                    leg: "upstream".into(),
                    connection_id: format!("quic-{}", hex_lower(&observation_id)),
                    peer: Some(peer_addr.to_string()),
                    local: Some(local_addr.to_string()),
                    outcome: TransportOutcome::Connected,
                    alpn: Some("h3".into()),
                    tls_version: Some("TLSv1.3".into()),
                    ..TransportObservation::default()
                },
                setup_timings: Vec::new(),
                uses: 0,
                ech,
                tickets,
                ticket_generation,
                last_ticket: None,
            }
            .establish(setup_begin, performance.as_ref()),
        )
        .await
    }

    async fn establish(
        mut self,
        setup_begin: Instant,
        performance: Option<&PerformanceRecorder>,
    ) -> Result<Self, H3OriginError> {
        let authentication = self.authentication.clone();
        let ready = self.handshake_ready.clone();
        let result = drive_authenticated_handshake(
            authentication.as_ref(),
            &ready,
            self.establish_inner(setup_begin),
        )
        .await;
        if let Err(error) = result {
            self.capture.failure(&error.to_string());
            if let Some(error) = self.connection.local_error() {
                self.capture.failure(&format!(
                    "QUIC error {}: {}",
                    error.error_code,
                    String::from_utf8_lossy(&error.reason)
                ));
            }
            self.transport.outcome = TransportOutcome::TlsFailed;
            // These fields describe negotiation only after establishment.
            self.transport.alpn = None;
            self.transport.tls_version = None;
            self.transport.tls = Some(self.capture.snapshot());
            if let Some(performance) = performance {
                performance.transport(quic_observation(&self.connection, &self.transport));
            }
            if authentication
                .as_ref()
                .is_none_or(|a| !a.evidence().details.contains_key("Client certificate"))
                && let Some(recovery) = self
                    .ech
                    .as_ref()
                    .and_then(|offer| self.tls.ech_recovery(&self.capture, offer))
                    .or_else(|| self.tls.trust_anchor_recovery(&self.capture))
            {
                let ech = if self.capture.ech_retry_available() {
                    recovery
                        .ech_offer(&self.host, self.origin_port, vec!["h3".into()])
                        .await
                } else {
                    self.ech.clone()
                };
                return Box::pin(Self::connect_address(
                    self.host.clone(),
                    self.origin_port,
                    self.peer_addr,
                    recovery,
                    self.limits,
                    performance.cloned(),
                    self.tickets.clone(),
                    ech,
                ))
                .await
                .map_err(|error| {
                    if matches!(error, H3OriginError::ClientAuthenticationFailed) {
                        error
                    } else {
                        H3OriginError::HandshakeRecoveryFailed(Box::new(error))
                    }
                });
            }
            return Err(
                if authentication
                    .as_ref()
                    .is_some_and(|a| a.evidence().details.contains_key("Client certificate"))
                {
                    H3OriginError::ClientAuthenticationFailed
                } else {
                    error
                },
            );
        }
        self.transport.tls_resumed = Some(self.connection.is_resumed());
        self.transport.cipher = self
            .connection
            .as_mut()
            .current_cipher()
            .map(|cipher| cipher.name().into());
        self.transport.tls = Some(self.capture.snapshot());
        if let Some(performance) = performance {
            performance.transport(quic_observation(&self.connection, &self.transport));
        }
        self.cache_ticket();
        Ok(self)
    }

    fn cache_ticket(&mut self) {
        let Some(partition) = &self.tickets else {
            return;
        };
        if !self.connection.is_established() {
            return;
        }
        let Some(ticket) = self.connection.session() else {
            return;
        };
        if self.last_ticket.as_deref() == Some(ticket) {
            return;
        }
        let ticket = ticket.to_vec();
        // quiche prefixes its native DER session with an eight-byte length.
        let Some(der) = ticket
            .get(..8)
            .and_then(|length| <[u8; 8]>::try_from(length).ok())
            .and_then(|length| usize::try_from(u64::from_be_bytes(length)).ok())
            .and_then(|length| 8usize.checked_add(length))
            .and_then(|end| ticket.get(8..end))
        else {
            return;
        };
        let Ok(session) = transmog_tls::decode_session_for_context(self.connection.as_mut(), der)
        else {
            return;
        };
        partition.cache.insert(
            self.ticket_generation,
            TicketKey {
                partition: partition.key.clone(),
                peer: self.peer_addr.ip(),
                ech: self
                    .ech
                    .as_ref()
                    .filter(|o| !o.config.is_empty())
                    .and_then(|o| boring::hash::hash(MessageDigest::sha256(), &o.config).ok())
                    .map(|hash| hash.to_vec()),
            },
            ticket.clone(),
            SessionLifetime::from_session(&session),
        );
        self.last_ticket = Some(ticket);
    }

    async fn establish_inner(&mut self, setup_begin: Instant) -> Result<(), H3OriginError> {
        let mut recv_buffer = vec![0_u8; MAX_UDP_PACKET_SIZE];
        let mut send_buffer = vec![0_u8; MAX_DATAGRAM_SIZE];
        flush_packets(&self.socket, &mut self.connection, &mut send_buffer).await?;
        loop {
            if self.connection.is_established() {
                // TLS authenticated these bytes even if HTTP/3 rejects their
                // semantics. Preserve that evidence before parsing ALPS.
                self.capture.completed(self.connection.as_mut(), false);
                if let Some(settings) =
                    transmog_tls::peer_application_settings(self.connection.as_mut())
                {
                    self.h3_config.set_peer_application_settings(settings)?;
                }
                self.connection.as_mut().set_task_waker(None);
                self.setup_timings.push(ConnectionSetupTime {
                    phase: "quic",
                    began: setup_begin,
                    ended: Instant::now(),
                });
                self.transport.tls_micros =
                    Some(u64::try_from(setup_begin.elapsed().as_micros()).unwrap_or(u64::MAX));
                return Ok(());
            }
            if self.connection.is_closed() {
                return Err(H3OriginError::ClosedBeforeResponse);
            }
            let wait = self
                .connection
                .timeout()
                .unwrap_or(self.limits.idle_timeout);
            tokio::select! {
                () = self.handshake_ready.notified() => {},
                packet = self.socket.recv(&mut recv_buffer) => {
                    let read = packet?;
                    let info = quiche::RecvInfo {
                        from: self.peer_addr,
                        to: self.local_addr,
                    };
                    match self.connection.recv(&mut recv_buffer[..read], info) {
                        Ok(_) | Err(quiche::Error::Done) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                () = sleep(wait) => self.connection.on_timeout(),
            }
            flush_packets(&self.socket, &mut self.connection, &mut send_buffer).await?;
        }
    }

    async fn run(mut self, receiver: mpsc::Receiver<DriverCommand>, first: Option<DriverCommand>) {
        let mut pending = first.into_iter().collect();
        let mut active = HashMap::new();
        if let Err(error) = self.drive(receiver, &mut pending, &mut active).await {
            let message = error.to_string();
            for command in pending {
                command
                    .response
                    .fail(H3OriginError::ConnectionFailed(message.clone()));
            }
            for (_, request) in active {
                request
                    .response
                    .fail(H3OriginError::ConnectionFailed(message.clone()));
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn drive(
        &mut self,
        mut receiver: mpsc::Receiver<DriverCommand>,
        pending: &mut VecDeque<DriverCommand>,
        active: &mut HashMap<u64, ActiveRequest>,
    ) -> Result<(), H3OriginError> {
        let mut http3 = None;
        let mut recv_buffer = vec![0_u8; MAX_UDP_PACKET_SIZE];
        let mut send_buffer = vec![0_u8; MAX_DATAGRAM_SIZE];
        flush_packets(&self.socket, &mut self.connection, &mut send_buffer).await?;

        loop {
            while let Ok(command) = receiver.try_recv() {
                if !command.response.is_cancelled() {
                    pending.push_back(command);
                }
            }
            if self.connection.is_closed() {
                return Err(H3OriginError::ClosedBeforeResponse);
            }
            if self.connection.is_established() && http3.is_none() {
                http3 = Some(quiche::h3::Connection::with_transport(
                    &mut self.connection,
                    &self.h3_config,
                )?);
            }

            if let Some(http3) = http3.as_mut() {
                dispatch_pending(
                    http3,
                    &mut self.connection,
                    pending,
                    active,
                    &self.transport,
                    &self.setup_timings,
                    &mut self.uses,
                )?;
                progress_active_requests(http3, &mut self.connection, active);
                flush_streaming_outputs(&mut self.connection, active);
                poll_responses(
                    http3,
                    &mut self.connection,
                    self.peer_addr,
                    &self.tls,
                    &mut recv_buffer,
                    active,
                )?;
                flush_streaming_outputs(&mut self.connection, active);
                // A Data event and its following Finished event can already be
                // queued from the same datagram. Poll once more after handing
                // the frame to its bounded consumer so completion does not
                // depend on another network packet.
                poll_responses(
                    http3,
                    &mut self.connection,
                    self.peer_addr,
                    &self.tls,
                    &mut recv_buffer,
                    active,
                )?;
                flush_streaming_outputs(&mut self.connection, active);
            }
            flush_packets(&self.socket, &mut self.connection, &mut send_buffer).await?;

            self.cache_ticket();

            if receiver.is_closed() && pending.is_empty() && active.is_empty() {
                return Ok(());
            }

            let wait = self
                .connection
                .timeout()
                .unwrap_or(self.limits.idle_timeout);
            let wait = if active
                .values()
                .any(|request| request.body.needs_poll() || request.response.is_output_blocked())
            {
                wait.min(std::time::Duration::from_millis(5))
            } else {
                wait
            };
            tokio::select! {
                command = receiver.recv(), if !receiver.is_closed() => {
                    match command {
                        Some(command) if !command.response.is_cancelled() => {
                            pending.push_back(command);
                        }
                        None if active.is_empty() && pending.is_empty() => return Ok(()),
                        Some(_) | None => {}
                    }
                }
                packet = self.socket.recv(&mut recv_buffer) => {
                    let read = packet?;
                    let info = quiche::RecvInfo {
                        from: self.peer_addr,
                        to: self.local_addr,
                    };
                    match self.connection.recv(&mut recv_buffer[..read], info) {
                        Ok(_) | Err(quiche::Error::Done) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                () = sleep(wait) => self.connection.on_timeout(),
            }
            if receiver.is_closed() && pending.is_empty() && active.is_empty() {
                return Ok(());
            }
        }
    }
}

fn dispatch_pending(
    http3: &mut quiche::h3::Connection,
    connection: &mut quiche::Connection,
    pending: &mut VecDeque<DriverCommand>,
    active: &mut HashMap<u64, ActiveRequest>,
    physical: &TransportObservation,
    setup_timings: &[ConnectionSetupTime],
    uses: &mut u64,
) -> Result<(), H3OriginError> {
    while let Some(command) = pending.pop_front() {
        if command.response.is_cancelled() {
            continue;
        }
        let finished = command.request.body.is_definitely_empty();
        let stream_id = match http3.send_request(connection, &command.request.headers, finished) {
            Ok(stream_id) => stream_id,
            Err(quiche::h3::Error::StreamBlocked) => {
                pending.push_front(command);
                break;
            }
            Err(error) => {
                if let Some(performance) = &command.performance {
                    let mut transport = physical.clone();
                    transport.shared = *uses > 0;
                    performance.project_connection_setup(&mut transport, setup_timings);
                    performance.transport(quic_observation(connection, &transport));
                }
                if error == quiche::h3::Error::ExcessiveLoad {
                    // A peer header limit rejects this request, not other
                    // streams sharing the established connection.
                    command.response.fail(error.into());
                    continue;
                }
                pending.push_front(command);
                return Err(error.into());
            }
        };
        let mut transport = physical.clone();
        transport.shared = *uses > 0;
        *uses = uses.saturating_add(1);
        if let Some(performance) = &command.performance {
            performance.mark(Milestone::UpstreamConnected);
            performance.protocol(ProtocolObservation {
                boundary: "upstream-request".into(),
                version: "HTTP/3".into(),
                reason: None,
            });
            performance.project_connection_setup(&mut transport, setup_timings);
            performance.transport(quic_observation(connection, &transport));
            if finished {
                performance.mark(Milestone::UpstreamRequestConsumed);
            }
        }
        active.insert(
            stream_id,
            ActiveRequest {
                lease: command.lease,
                performance: command.performance,
                transport,
                body: command.request.body.into_active(finished),
                response: command.response,
            },
        );
    }
    Ok(())
}

fn progress_active_requests(
    http3: &mut quiche::h3::Connection,
    connection: &mut quiche::Connection,
    active: &mut HashMap<u64, ActiveRequest>,
) {
    let mut failed = Vec::new();
    for (&stream_id, request) in active.iter_mut() {
        if request.response.is_cancelled() {
            failed.push((stream_id, None));
            continue;
        }
        if let Err(error) = progress_request_body(http3, connection, stream_id, &mut request.body) {
            failed.push((stream_id, Some(error)));
        }
        if let Some(performance) = &request.performance {
            performance.transport(quic_observation(connection, &request.transport));
            if matches!(
                &request.body,
                ActiveRequestBody::Buffered { finished: true, .. }
                    | ActiveRequestBody::Streaming {
                        output_finished: true,
                        ..
                    }
            ) {
                performance.mark(Milestone::UpstreamRequestConsumed);
            }
        }
    }
    for (stream_id, error) in failed {
        if let Some(request) = active.remove(&stream_id) {
            let _ = connection.stream_shutdown(stream_id, quiche::Shutdown::Read, 0);
            let _ = connection.stream_shutdown(stream_id, quiche::Shutdown::Write, 0);
            if let Some(error) = error {
                request.response.fail(error);
            }
        }
    }
}

fn poll_responses(
    http3: &mut quiche::h3::Connection,
    connection: &mut quiche::Connection,
    peer_addr: SocketAddr,
    tls: &UpstreamTlsContextFactory,
    recv_buffer: &mut [u8],
    active: &mut HashMap<u64, ActiveRequest>,
) -> Result<(), H3OriginError> {
    loop {
        match http3.poll(connection) {
            Ok((stream_id, quiche::h3::Event::Headers { list, more_frames })) => {
                if let Some(request) = active.get(&stream_id)
                    && response_head(&list)?.is_some()
                    && let Some(performance) = &request.performance
                {
                    performance.mark(Milestone::ResponseHeaders);
                    performance.protocol(ProtocolObservation {
                        boundary: "upstream-response".into(),
                        version: "HTTP/3".into(),
                        reason: None,
                    });
                    performance.transport(quic_observation(connection, &request.transport));
                }
                let result = active.get_mut(&stream_id).map(|request| {
                    request
                        .response
                        .headers(&list, !more_frames, connection, peer_addr, tls)
                });
                if let Some(Err(error)) = result {
                    fail_stream(connection, active, stream_id, error);
                }
            }
            Ok((stream_id, quiche::h3::Event::Data)) => loop {
                match http3.recv_body(connection, stream_id, recv_buffer) {
                    Ok(read) => {
                        if read > 0
                            && let Some(performance) = active
                                .get(&stream_id)
                                .and_then(|request| request.performance.as_ref())
                        {
                            performance.mark(Milestone::UpstreamResponseFirstBody);
                        }
                        let result = active
                            .get_mut(&stream_id)
                            .map(|request| request.response.data(&recv_buffer[..read]));
                        if let Some(Err(error)) = result {
                            fail_stream(connection, active, stream_id, error);
                            break;
                        }
                    }
                    Err(quiche::h3::Error::Done) => break,
                    Err(error) => return Err(error.into()),
                }
            },
            Ok((stream_id, quiche::h3::Event::Finished)) => {
                if let Some(request) = active.get(&stream_id)
                    && let Some(performance) = &request.performance
                {
                    performance.mark(Milestone::UpstreamResponseDone);
                    performance.transport(quic_observation(connection, &request.transport));
                }
                let is_buffered = active.get(&stream_id).is_some_and(|request| {
                    matches!(&request.response, ResponseTarget::Buffered { .. })
                });
                if is_buffered {
                    if let Some(request) = active.remove(&stream_id) {
                        // Release admission before waking the caller with its
                        // completed exchange, including on multithreaded runtimes.
                        drop(request.lease);
                        request.response.finish_buffered(connection, peer_addr, tls);
                    }
                } else if let Some(request) = active.get_mut(&stream_id) {
                    request.response.mark_finished();
                }
            }
            Ok((stream_id, quiche::h3::Event::Reset(code))) => {
                if let Some(request) = active.remove(&stream_id) {
                    request.response.fail(H3OriginError::StreamReset(code));
                }
            }
            Ok((_, quiche::h3::Event::PriorityUpdate | quiche::h3::Event::GoAway)) => {}
            Err(quiche::h3::Error::Done) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

fn fail_stream(
    connection: &mut quiche::Connection,
    active: &mut HashMap<u64, ActiveRequest>,
    stream_id: u64,
    error: H3OriginError,
) {
    if let Some(request) = active.remove(&stream_id) {
        let _ = connection.stream_shutdown(stream_id, quiche::Shutdown::Read, 0);
        let _ = connection.stream_shutdown(stream_id, quiche::Shutdown::Write, 0);
        request.response.fail(error);
    }
}

fn flush_streaming_outputs(
    connection: &mut quiche::Connection,
    active: &mut HashMap<u64, ActiveRequest>,
) {
    let mut cancelled = Vec::new();
    let mut finished = Vec::new();
    for (&stream_id, request) in active.iter_mut() {
        match request.response.flush_pending() {
            OutputFlush::Open => {}
            OutputFlush::Cancelled => cancelled.push(stream_id),
            OutputFlush::Finished => finished.push(stream_id),
        }
    }
    for stream_id in cancelled {
        if active.remove(&stream_id).is_some() {
            let _ = connection.stream_shutdown(stream_id, quiche::Shutdown::Read, 0);
            let _ = connection.stream_shutdown(stream_id, quiche::Shutdown::Write, 0);
        }
    }
    for stream_id in finished {
        active.remove(&stream_id);
    }
}

enum OutputFlush {
    Open,
    Cancelled,
    Finished,
}

impl ResponseTarget {
    fn headers(
        &mut self,
        headers: &[quiche::h3::Header],
        ended_at_headers: bool,
        connection: &quiche::Connection,
        peer_addr: SocketAddr,
        tls: &UpstreamTlsContextFactory,
    ) -> Result<(), H3OriginError> {
        match self {
            Self::Buffered { accumulator, .. } => accumulator.headers(headers, ended_at_headers),
            Self::Streaming {
                head_completion,
                pending,
                limit,
                ..
            } => {
                if head_completion.is_some() {
                    let Some(head) = response_head(headers)? else {
                        return Ok(());
                    };
                    if transmog_core::stream::is_event_stream(&head.headers) {
                        *limit = usize::MAX;
                    }
                    let completion = head_completion.take().expect("checked above");
                    let _ = completion.send(Ok(StreamingHead {
                        head,
                        telemetry: telemetry(connection, peer_addr, tls)?,
                        ended_at_headers,
                    }));
                } else {
                    pending.push_back(Ok(BodyFrame::Trailers(regular_block(headers)?)));
                }
                Ok(())
            }
        }
    }

    fn data(&mut self, data: &[u8]) -> Result<(), H3OriginError> {
        match self {
            Self::Buffered { accumulator, .. } => accumulator.data(data),
            Self::Streaming {
                head_completion,
                bytes,
                limit,
                pending,
                ..
            } => {
                if head_completion.is_some() {
                    return Err(H3OriginError::DataBeforeFinalHeaders);
                }
                let attempted = bytes
                    .checked_add(data.len())
                    .ok_or(H3OriginError::ResponseBodyTooLarge { limit: *limit })?;
                if attempted > *limit {
                    return Err(H3OriginError::ResponseBodyTooLarge { limit: *limit });
                }
                *bytes = attempted;
                pending.push_back(Ok(BodyFrame::Data(Bytes::copy_from_slice(data))));
                Ok(())
            }
        }
    }

    fn is_output_blocked(&self) -> bool {
        matches!(self, Self::Streaming { pending, .. } if !pending.is_empty())
    }

    fn mark_finished(&mut self) {
        if let Self::Streaming { finished, .. } = self {
            *finished = true;
        }
    }

    fn flush_pending(&mut self) -> OutputFlush {
        let Self::Streaming {
            head_completion,
            body_sender,
            pending,
            finished,
            ..
        } = self
        else {
            return OutputFlush::Open;
        };
        if head_completion
            .as_ref()
            .is_some_and(oneshot::Sender::is_closed)
            || (head_completion.is_none() && body_sender.is_closed())
        {
            return OutputFlush::Cancelled;
        }
        while let Some(item) = pending.pop_front() {
            match body_sender.try_send(item) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(item)) => {
                    pending.push_front(item);
                    return OutputFlush::Open;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return OutputFlush::Cancelled,
            }
        }
        if *finished && pending.is_empty() {
            OutputFlush::Finished
        } else {
            OutputFlush::Open
        }
    }

    fn finish_buffered(
        self,
        connection: &quiche::Connection,
        peer_addr: SocketAddr,
        tls: &UpstreamTlsContextFactory,
    ) {
        if let Self::Buffered {
            accumulator,
            completion,
        } = self
        {
            let result = accumulator
                .finish()
                .and_then(|(response, ended_at_headers)| {
                    Ok((
                        H3OriginResponse {
                            response,
                            telemetry: telemetry(connection, peer_addr, tls)?,
                        },
                        ended_at_headers,
                    ))
                });
            let _ = completion.send(result);
        }
    }
}

struct PreparedRequest {
    headers: Vec<quiche::h3::Header>,
    body: PreparedRequestBody,
}

impl PreparedRequest {
    fn new(request: CanonicalRequest) -> Result<Self, H3OriginError> {
        let headers = prepare_request_headers(request.head)?;

        let mut body = Vec::new();
        let mut trailers = None;
        for frame in request.body {
            match frame {
                BodyFrame::Data(data) if trailers.is_none() => body.extend_from_slice(&data),
                BodyFrame::Trailers(block) if trailers.is_none() => {
                    trailers = Some(h3_regular_headers(&block));
                }
                BodyFrame::Data(_) => return Err(H3OriginError::DataAfterTrailers),
                BodyFrame::Trailers(_) => return Err(H3OriginError::DuplicateTrailers),
            }
        }
        Ok(Self {
            headers,
            body: PreparedRequestBody::Buffered { body, trailers },
        })
    }

    fn streaming(request: StreamingRequest) -> Result<Self, H3OriginError> {
        Ok(Self {
            headers: prepare_request_headers(request.head)?,
            body: PreparedRequestBody::Streaming(request.body),
        })
    }
}

fn prepare_request_headers(
    head: transmog_core::RequestHead,
) -> Result<Vec<quiche::h3::Header>, H3OriginError> {
    let headers = prepare_headers(
        &head.headers,
        TranslationOptions {
            destination: HttpLegVersion::Http3,
            kind: MessageKind::Request,
            body_modified: false,
            force_identity_encoding: false,
        },
    )?;
    let mut path = head.target.path;
    if let Some(query) = head.target.query {
        path.push('?');
        path.push_str(&query);
    }
    let mut h3_headers = vec![
        quiche::h3::Header::new(b":method", head.method.as_bytes()),
        quiche::h3::Header::new(b":authority", head.target.authority.as_bytes()),
        quiche::h3::Header::new(b":scheme", head.target.scheme.as_bytes()),
        quiche::h3::Header::new(b":path", path.as_bytes()),
    ];
    h3_headers.extend(h3_regular_headers(&headers));
    Ok(h3_headers)
}

enum PreparedRequestBody {
    Buffered {
        body: Vec<u8>,
        trailers: Option<Vec<quiche::h3::Header>>,
    },
    Streaming(BodyStream),
}

impl PreparedRequestBody {
    fn is_definitely_empty(&self) -> bool {
        matches!(
            self,
            Self::Buffered {
                body,
                trailers: None
            } if body.is_empty()
        )
    }

    fn into_active(self, finished: bool) -> ActiveRequestBody {
        match self {
            Self::Buffered { body, trailers } => ActiveRequestBody::Buffered {
                body,
                offset: 0,
                trailers,
                finished,
            },
            Self::Streaming(stream) => ActiveRequestBody::Streaming {
                stream,
                pending: None,
                trailers: None,
                input_finished: false,
                output_finished: false,
            },
        }
    }
}

enum ActiveRequestBody {
    Buffered {
        body: Vec<u8>,
        offset: usize,
        trailers: Option<Vec<quiche::h3::Header>>,
        finished: bool,
    },
    Streaming {
        stream: BodyStream,
        pending: Option<(Bytes, usize)>,
        trailers: Option<Vec<quiche::h3::Header>>,
        input_finished: bool,
        output_finished: bool,
    },
}

impl ActiveRequestBody {
    fn needs_poll(&self) -> bool {
        matches!(
            self,
            Self::Streaming {
                input_finished: false,
                output_finished: false,
                ..
            }
        )
    }
}

fn progress_request_body(
    http3: &mut quiche::h3::Connection,
    connection: &mut quiche::Connection,
    stream_id: u64,
    body: &mut ActiveRequestBody,
) -> Result<(), H3OriginError> {
    match body {
        ActiveRequestBody::Buffered {
            body,
            offset,
            trailers,
            finished,
        } => {
            if *offset < body.len() {
                let final_chunk = trailers.is_none();
                match http3.send_body(connection, stream_id, &body[*offset..], final_chunk) {
                    Ok(written) => *offset += written,
                    Err(quiche::h3::Error::Done) => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
            }
            if *offset == body.len() && !*finished {
                if let Some(trailers) = trailers {
                    match http3.send_additional_headers(connection, stream_id, trailers, true, true)
                    {
                        Ok(()) => *finished = true,
                        Err(quiche::h3::Error::Done) => {}
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    *finished = true;
                }
            }
        }
        ActiveRequestBody::Streaming {
            stream,
            pending,
            trailers,
            input_finished,
            output_finished,
        } => loop {
            if *output_finished {
                return Ok(());
            }
            if let Some((data, offset)) = pending {
                match http3.send_body(connection, stream_id, &data[*offset..], false) {
                    Ok(written) => {
                        *offset += written;
                        if *offset == data.len() {
                            *pending = None;
                        }
                    }
                    Err(quiche::h3::Error::Done) => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
                continue;
            }
            if let Some(trailers) = trailers.as_ref() {
                match http3.send_additional_headers(connection, stream_id, trailers, true, true) {
                    Ok(()) => *output_finished = true,
                    Err(quiche::h3::Error::Done) => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
                return Ok(());
            }
            if *input_finished {
                match http3.send_body(connection, stream_id, &[], true) {
                    Ok(_) => *output_finished = true,
                    Err(quiche::h3::Error::Done) => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
                return Ok(());
            }
            match stream.try_recv() {
                Ok(Ok(BodyFrame::Data(data))) => *pending = Some((data, 0)),
                Ok(Ok(BodyFrame::Trailers(block))) => {
                    *trailers = Some(h3_regular_headers(&block));
                    *input_finished = true;
                }
                Ok(Err(error)) => return Err(H3OriginError::BodyStream(error)),
                Err(mpsc::error::TryRecvError::Empty) => return Ok(()),
                Err(mpsc::error::TryRecvError::Disconnected) => *input_finished = true,
            }
        },
    }
    Ok(())
}

async fn flush_packets(
    socket: &UdpSocket,
    connection: &mut quiche::Connection,
    buffer: &mut [u8],
) -> Result<(), H3OriginError> {
    loop {
        match connection.send(buffer) {
            Ok((written, send_info)) => {
                tokio::time::sleep_until(tokio::time::Instant::from_std(send_info.at)).await;
                socket.send(&buffer[..written]).await?;
            }
            Err(quiche::Error::Done) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

struct ResponseAccumulator {
    head: Option<ResponseHead>,
    ended_at_headers: bool,
    body: Vec<BodyFrame>,
    bytes: usize,
    limit: usize,
}

impl ResponseAccumulator {
    fn new(limit: usize) -> Self {
        Self {
            head: None,
            ended_at_headers: false,
            body: Vec::new(),
            bytes: 0,
            limit,
        }
    }

    fn headers(
        &mut self,
        headers: &[quiche::h3::Header],
        ended_at_headers: bool,
    ) -> Result<(), H3OriginError> {
        if self.head.is_some() {
            self.body.push(BodyFrame::Trailers(regular_block(headers)?));
            return Ok(());
        }
        if let Some(head) = response_head(headers)? {
            self.head = Some(head);
            self.ended_at_headers = ended_at_headers;
        }
        Ok(())
    }

    fn data(&mut self, data: &[u8]) -> Result<(), H3OriginError> {
        if self.head.is_none() {
            return Err(H3OriginError::DataBeforeFinalHeaders);
        }
        self.bytes = self
            .bytes
            .checked_add(data.len())
            .ok_or(H3OriginError::ResponseBodyTooLarge { limit: self.limit })?;
        if self.bytes > self.limit {
            return Err(H3OriginError::ResponseBodyTooLarge { limit: self.limit });
        }
        self.body
            .push(BodyFrame::Data(Bytes::copy_from_slice(data)));
        Ok(())
    }

    fn finish(self) -> Result<(CanonicalResponse, bool), H3OriginError> {
        Ok((
            CanonicalResponse {
                head: self.head.ok_or(H3OriginError::MissingStatus)?,
                body: self.body,
            },
            self.ended_at_headers,
        ))
    }
}

fn response_head(headers: &[quiche::h3::Header]) -> Result<Option<ResponseHead>, H3OriginError> {
    let status = pseudo_value(headers, b":status")?.ok_or(H3OriginError::MissingStatus)?;
    let status = std::str::from_utf8(status)
        .map_err(|_| H3OriginError::InvalidStatus)?
        .parse::<u16>()
        .map_err(|_| H3OriginError::InvalidStatus)?;
    if (100..200).contains(&status) {
        return Ok(None);
    }
    Ok(Some(ResponseHead {
        status,
        headers: regular_block(headers)?,
        source_version: HttpLegVersion::Http3,
    }))
}

fn h3_regular_headers(block: &HeaderBlock) -> Vec<quiche::h3::Header> {
    block
        .iter()
        .map(|field| quiche::h3::Header::new(&field.name().to_ascii_lowercase(), field.value()))
        .collect()
}

fn regular_block(headers: &[quiche::h3::Header]) -> Result<HeaderBlock, H3OriginError> {
    headers
        .iter()
        .filter(|header| !header.name().starts_with(b":"))
        .map(|header| HeaderField::try_new(header.name(), header.value()).map_err(Into::into))
        .collect::<Result<Vec<_>, _>>()
        .map(HeaderBlock::from_fields)
}

fn pseudo_value<'a>(
    headers: &'a [quiche::h3::Header],
    name: &[u8],
) -> Result<Option<&'a [u8]>, H3OriginError> {
    let mut matches = headers.iter().filter(|header| header.name() == name);
    let value = matches.next().map(NameValue::value);
    if matches.next().is_some() {
        return Err(H3OriginError::DuplicatePseudoHeader);
    }
    Ok(value)
}

fn telemetry(
    connection: &quiche::Connection,
    peer_addr: SocketAddr,
    tls: &UpstreamTlsContextFactory,
) -> Result<H3Telemetry, H3OriginError> {
    let alpn = String::from_utf8(connection.application_proto().to_vec())
        .map_err(|_| H3OriginError::InvalidAlpn)?;
    if !alpn.starts_with("h3") {
        return Err(H3OriginError::UnexpectedAlpn(alpn));
    }
    let mut peer_chain_sha256 = Vec::new();
    for der in connection.peer_cert_chain().unwrap_or_default() {
        peer_chain_sha256.push(hex_lower(&boring::hash::hash(
            MessageDigest::sha256(),
            der,
        )?));
    }
    Ok(H3Telemetry {
        alpn,
        peer_addr,
        peer_chain_sha256,
        trust_generation: tls.effective_trust_generation(),
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

/// Direct quiche origin-adapter failure.
#[derive(Debug, Error)]
pub enum H3OriginError {
    /// Current certificate trust could not be prepared safely.
    #[error(transparent)]
    Trust(#[from] transmog_tls::TrustError),
    /// Authentication failed or was cancelled; never automatically replay via another protocol.
    #[error("HTTP/3 client authentication failed or was cancelled")]
    ClientAuthenticationFailed,
    /// An authenticated TLS recovery failed; do not restart it on another endpoint.
    #[error(transparent)]
    HandshakeRecoveryFailed(Box<Self>),
    /// HTTP/3 is disabled for new physical connections; existing sessions remain usable.
    #[error("outbound HTTP/3 is disabled for new connections")]
    ProtocolDisabled,
    /// Shared TLS or quiche transport configuration failed.
    #[error(transparent)]
    Config(#[from] H3ConfigError),
    /// UDP or DNS I/O failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// quiche QUIC processing failed.
    #[error(transparent)]
    Quiche(#[from] quiche::Error),
    /// quiche HTTP/3 processing failed.
    #[error(transparent)]
    Http3(#[from] quiche::h3::Error),
    /// `BoringSSL` certificate parsing, hashing, or randomness failed.
    #[error(transparent)]
    Boring(#[from] boring::error::ErrorStack),
    /// Canonical translation rejected unsafe framing.
    #[error(transparent)]
    Translation(#[from] transmog_core::TranslationError),
    /// A canonical regular header was invalid.
    #[error(transparent)]
    Header(#[from] transmog_core::HeaderError),
    /// A streaming request body producer failed.
    #[error(transparent)]
    BodyStream(#[from] BodyStreamError),
    /// DNS resolution returned no address.
    #[error("DNS returned no addresses for {0}")]
    DnsNoAddresses(String),
    /// The bounded authority/trust-generation pool is full.
    #[error("HTTP/3 connection pool reached its configured {limit}-entry limit")]
    PoolCapacityExceeded {
        /// Configured maximum number of live pool entries.
        limit: usize,
    },
    /// A pooled connection task ended before accepting or completing a request.
    #[error("HTTP/3 pooled connection driver stopped")]
    PoolDriverStopped,
    /// A pooled connection failed and terminated its outstanding streams.
    #[error("HTTP/3 pooled connection failed: {0}")]
    ConnectionFailed(String),
    /// Peer closed before a complete response arrived.
    #[error("QUIC connection closed before a complete response")]
    ClosedBeforeResponse,
    /// The request stream was reset by the peer.
    #[error("HTTP/3 request stream reset with code {0}")]
    StreamReset(u64),
    /// Request data appeared after trailers.
    #[error("request body data appeared after trailers")]
    DataAfterTrailers,
    /// Request contained multiple trailer blocks.
    #[error("request contained duplicate trailers")]
    DuplicateTrailers,
    /// Final response omitted `:status`.
    #[error("HTTP/3 response omitted :status")]
    MissingStatus,
    /// Response data arrived before a final non-informational header block.
    #[error("HTTP/3 response data arrived before final headers")]
    DataBeforeFinalHeaders,
    /// Response status was not a three-digit integer.
    #[error("HTTP/3 response contained an invalid :status")]
    InvalidStatus,
    /// A pseudo-header appeared more than once.
    #[error("HTTP/3 response contained a duplicate pseudo-header")]
    DuplicatePseudoHeader,
    /// Negotiated ALPN was not UTF-8.
    #[error("negotiated HTTP/3 ALPN was not UTF-8")]
    InvalidAlpn,
    /// QUIC established without an HTTP/3 ALPN.
    #[error("origin negotiated unexpected ALPN {0:?}")]
    UnexpectedAlpn(String),
    /// Response exceeded the explicit per-exchange byte limit.
    #[error("HTTP/3 response body exceeded configured {limit}-byte limit")]
    ResponseBodyTooLarge {
        /// Configured maximum response bytes.
        limit: usize,
    },
}

impl H3OriginError {
    fn permits_endpoint_fallback(&self) -> bool {
        // Alternate endpoints recover transport failures, not failed certificate
        // verification, credential authorization or authenticated TLS recovery.
        matches!(
            self,
            Self::Io(_) | Self::DnsNoAddresses(_) | Self::ClosedBeforeResponse
        ) || matches!(self, Self::Quiche(error) if *error != quiche::Error::TlsFail)
    }
}

fn quic_observation(
    connection: &quiche::Connection,
    base: &TransportObservation,
) -> TransportObservation {
    let mut observation = base.clone();
    let stats = connection.stats();
    let path = connection.path_stats().find(|path| path.active);
    observation.bytes_read = Some(stats.recv_bytes);
    observation.bytes_written = Some(stats.sent_bytes);
    observation.quic = Some(QuicObservation {
        rtt_micros: path
            .as_ref()
            .map(|path| u64::try_from(path.rtt.as_micros()).unwrap_or(u64::MAX)),
        congestion_window: path.map(|path| path.cwnd as u64),
        packets_sent: stats.sent as u64,
        packets_received: stats.recv as u64,
        packets_lost: stats.lost as u64,
        retransmitted_bytes: stats.stream_retrans_bytes,
    });
    observation
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use boring::ssl::{SslContext, SslMethod};
    use tokio::{task::JoinHandle, time::timeout};
    use transmog_core::{RequestHead, Target};
    use transmog_tls::{
        EndpointIdentity, LoadedTrust, ProxyCa, TrustError, TrustSnapshot, TrustSource,
        UpstreamTlsPolicy,
    };

    use super::*;

    #[tokio::test]
    async fn authentication_cancellation_wakes_quic_before_and_after_parking() {
        use transmog_tls::client_authentication::{
            ClientAuthenticationAttempt, ClientAuthenticationContext, ClientAuthenticationFuture,
            ClientAuthenticationResolver,
        };

        struct Resolver;
        impl ClientAuthenticationResolver for Resolver {
            fn generation(&self) -> u64 {
                1
            }
            fn resolve(
                &self,
                _: ClientAuthenticationContext,
                _: transmog_tls_native::CertificateRequest,
            ) -> ClientAuthenticationFuture {
                unreachable!("this probe only exercises the handshake wake registration")
            }
        }

        for cancel_before_wait in [true, false] {
            let attempt = ClientAuthenticationAttempt::new(
                Arc::new(Resolver),
                ClientAuthenticationContext {
                    host: "localhost".into(),
                    port: 443,
                    caller: "QUIC wake regression".into(),
                    generation: 1,
                },
                transmog_tls::TlsCapture::new(transmog_core::TlsEvidence::default()),
            );
            let owner = attempt.clone();
            let ready = Arc::new(tokio::sync::Notify::new());
            let (parked, parking) = oneshot::channel();
            let task = tokio::spawn(async move {
                drive_authenticated_handshake(Some(&owner), &ready, async {
                    if cancel_before_wait {
                        owner.cancel("cancelled before the QUIC reactor parked");
                    }
                    parked.send(()).unwrap();
                    // No packet or transport timer may rescue a lost wakeup.
                    ready.notified().await;
                })
                .await;
            });
            parking.await.unwrap();
            if !cancel_before_wait {
                attempt.cancel("cancelled while the QUIC reactor was parked");
            }
            timeout(std::time::Duration::from_secs(1), task)
                .await
                .expect("certificate cancellation did not wake the QUIC reactor")
                .unwrap();
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // One live pool lifecycle retains its original capture.
    async fn local_windows_trust_accepts_h3_then_retires_the_old_pool_on_removal() {
        use transmog_tls::local_trust::{LocalCertificates, LocalTrustMonitor};
        let local = ProxyCa::generate("Local H3 root", 2).unwrap();
        let leaf = local
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let (origin, server) =
            spawn_origin_with_requests(leaf, "127.0.0.1".parse().unwrap(), 2).await;
        let inventory = LocalCertificates {
            anchors: vec![local.certificate().to_der().unwrap()],
            ..Default::default()
        };
        let (monitor, publisher) = LocalTrustMonitor::controlled(inventory);
        // Configured OS trust is deliberately unrelated to the selected public store.
        let unrelated = ProxyCa::generate("Unselected OS root", 2).unwrap();
        let trust = Arc::new(
            TrustSnapshot::load(
                &StaticTrust(vec![unrelated.certificate().to_der().unwrap()]),
                1,
            )
            .unwrap(),
        );
        let tls = UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default())
            .with_network_profile(transmog_core::network_profile::NetworkProfileSnapshot::default())
            .unwrap()
            .with_local_trust_monitor(monitor);
        let limits = H3TransportLimits {
            idle_timeout: std::time::Duration::from_millis(700),
            ..Default::default()
        };
        let recorder = PerformanceRecorder::new(std::time::SystemTime::now(), Instant::now());
        let client = H3OriginClient::new(tls, limits).with_performance(Some(recorder.clone()));
        let request = CanonicalRequest {
            head: transmog_core::RequestHead {
                method: "GET".into(),
                target: transmog_core::Target {
                    scheme: "https".into(),
                    authority: format!("localhost:{}", origin.port()),
                    host: "localhost".into(),
                    port: origin.port(),
                    path: "/proof".into(),
                    query: None,
                },
                headers: HeaderBlock::from_fields(vec![
                    HeaderField::try_new("x-h3-proof", "yes").unwrap(),
                ]),
                source_version: HttpLegVersion::Http3,
            },
            body: vec![],
        };
        assert!(
            client
                .execute(request.clone(), origin.port(), 1024)
                .await
                .is_ok()
        );
        let old = recorder.snapshot().transports[0].tls.clone().unwrap();
        assert_eq!(old.details["Local trust generation"], "1");
        publisher.replace(LocalCertificates::default());
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                client.execute(request.clone(), origin.port(), 1024)
            )
            .await
            .unwrap()
            .is_err()
        );
        assert!(
            client
                .pool
                .lock()
                .await
                .keys()
                .all(|key| key.trust_epoch.local == 2)
        );
        assert_eq!(
            recorder.snapshot().transports[0]
                .tls
                .as_ref()
                .unwrap()
                .details["Local trust SHA-256"],
            old.details["Local trust SHA-256"]
        );
        server.abort();
        let leaf = local
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let (fresh, server) = spawn_origin(leaf, "127.0.0.1".parse().unwrap()).await;
        let mut request = request;
        request.head.target.port = fresh.port();
        request.head.target.authority = format!("localhost:{}", fresh.port());
        assert!(client.execute(request, fresh.port(), 1024).await.is_err());
        assert!(
            recorder
                .snapshot()
                .transports
                .iter()
                .filter_map(|t| t.tls.as_ref())
                .any(|tls| tls
                    .details
                    .get("Local trust generation")
                    .is_some_and(|value| value == "2")
                    && matches!(
                        tls.verification,
                        Some(transmog_core::VerificationResult::Rejected { .. })
                    ))
        );
        server.abort();
    }

    #[tokio::test]
    async fn crlset_update_retires_h3_without_changing_the_root_snapshot() {
        use std::time::{Duration, SystemTime};
        use transmog_tls::verification_data::VerificationDataProvider;
        let root = ProxyCa::generate("CRLSet H3 root", 2).unwrap();
        let leaf = root
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let (origin, server) =
            spawn_origin_with_requests(leaf, "127.0.0.1".parse().unwrap(), 2).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![root.certificate().to_der().unwrap()]), 1)
                .unwrap(),
        );
        let directory = std::env::temp_dir().join(format!(
            "transmog-h3-crl-{}-{}",
            std::process::id(),
            origin.port()
        ));
        std::fs::create_dir_all(directory.join("1")).unwrap();
        let data = Arc::new(VerificationDataProvider::new(None, Some(directory.clone())));
        let tls = UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default())
            .with_verification_data(data.clone());
        let epoch = tls.trust_epoch();
        let recorder = PerformanceRecorder::new(SystemTime::now(), Instant::now());
        let client = H3OriginClient::new(
            tls.clone(),
            H3TransportLimits {
                idle_timeout: Duration::from_millis(700),
                ..Default::default()
            },
        )
        .with_performance(Some(recorder.clone()));
        let mut request = h3_request(origin, "/proof");
        request.head.target.host = "localhost".into();
        request.head.target.authority = format!("localhost:{}", origin.port());
        assert!(
            client
                .execute(request.clone(), origin.port(), 1024)
                .await
                .is_ok()
        );
        let hash = boring::base64::encode_block(&boring::sha::sha256(
            &root
                .certificate()
                .public_key()
                .unwrap()
                .public_key_to_der()
                .unwrap(),
        ));
        let header = format!(
            "{{\"ContentType\":\"CRLSet\",\"Version\":0,\"Sequence\":1,\"BlockedSPKIs\":[\"{hash}\"]}}"
        );
        let bytes = [
            u16::try_from(header.len())
                .unwrap()
                .to_le_bytes()
                .as_slice(),
            header.as_bytes(),
        ]
        .concat();
        std::fs::write(directory.join("1/crl-set"), bytes).unwrap();
        data.refresh();
        assert_ne!(tls.trust_epoch().security, epoch.security);
        assert_eq!(tls.trust_epoch().configured, epoch.configured);
        assert!(
            tokio::time::timeout(
                Duration::from_secs(3),
                client.execute(request, origin.port(), 1024)
            )
            .await
            .unwrap()
            .is_err()
        );
        assert!(
            recorder
                .snapshot()
                .transports
                .iter()
                .filter_map(|t| t.tls.as_ref())
                .any(|tls| tls
                    .details
                    .get("CRLSet result")
                    .is_some_and(|value| value == "Revoked"))
        );
        server.abort();
        std::fs::remove_file(directory.join("1/crl-set")).unwrap();
        std::fs::remove_dir(directory.join("1")).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    struct StaticTrust(Vec<Vec<u8>>);

    impl TrustSource for StaticTrust {
        fn load(&self) -> Result<LoadedTrust, TrustError> {
            Ok(LoadedTrust {
                certificates_der: self.0.clone(),
                source_description: "local h3 root".to_owned(),
                source_version: Some("test".to_owned()),
                diagnostics: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn h3_alps_negotiation_and_exact_server_bytes_are_captured() {
        for (enabled, payload) in [
            (true, None),
            (false, Some(vec![4, 2, 6, 1])),
            (true, Some(vec![])),
            (true, Some(vec![4, 2, 7, 0, 0x40, 0x89, 0])),
        ] {
            check_h3_alps(enabled, payload, true).await;
        }
    }

    #[tokio::test]
    async fn h3_alps_rejects_malformed_or_restrictive_settings_before_request() {
        // Duplicate SETTINGS, truncated framing, malformed ACCEPT_CH, and a
        // field-section limit too small for even the first request.
        for payload in [
            vec![4, 0, 4, 0],
            vec![4, 2, 6],
            vec![0x40, 0x89, 1, 1],
            vec![4, 2, 6, 1],
        ] {
            check_h3_alps(true, Some(payload), false).await;
        }
    }

    #[tokio::test]
    async fn h3_alps_header_limit_rejects_one_request_without_retiring_the_pool() {
        let ca = ProxyCa::generate("H3 ALPS request limit", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let (origin, server) = spawn_origin_configured(
            leaf,
            "127.0.0.1".parse().unwrap(),
            1,
            None,
            Some(vec![4, 3, 6, 0x41, 0]), // max field section: 256 bytes
        )
        .await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 1).unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits::default(),
        );
        let mut oversized = h3_request(origin, "/proof");
        oversized.head.headers = HeaderBlock::from_fields(vec![
            HeaderField::try_new("x-h3-proof", "yes").unwrap(),
            HeaderField::try_new("x-large", "a".repeat(500)).unwrap(),
        ]);
        let error = client
            .execute(oversized, origin.port(), 1024)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ExcessiveLoad"), "{error}");
        let before = client
            .pool
            .lock()
            .await
            .values()
            .next()
            .unwrap()
            .sender
            .clone();
        let response = client
            .execute(h3_request(origin, "/proof"), origin.port(), 1024)
            .await
            .unwrap();
        assert_eq!(response.response.head.status, 200);
        let after = client
            .pool
            .lock()
            .await
            .values()
            .next()
            .unwrap()
            .sender
            .clone();
        assert!(before.same_channel(&after));
        server.finish().await;
    }

    async fn check_h3_alps(enabled: bool, payload: Option<Vec<u8>>, succeeds: bool) {
        let ca = ProxyCa::generate("H3 ALPS", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let (origin, server) = spawn_origin_configured(
            leaf,
            "127.0.0.1".parse().unwrap(),
            1,
            (!succeeds).then_some(|_, _| panic!("request preceded ALPS validation")),
            payload.clone(),
        )
        .await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 1).unwrap(),
        );
        let mut profile = transmog_core::network_profile::NetworkProfileSnapshot::default();
        profile.settings.root_store = transmog_core::network_profile::RootStore::Os;
        profile.settings.http3_alps = enabled;
        let tls = UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default())
            .with_network_profile(profile)
            .unwrap();
        let recorder = PerformanceRecorder::new(std::time::SystemTime::now(), Instant::now());
        let client = H3OriginClient::new(tls, H3TransportLimits::default())
            .with_performance(Some(recorder.clone()));
        let result = timeout(
            std::time::Duration::from_secs(5),
            client.execute(h3_request(origin, "/proof"), origin.port(), 1024),
        )
        .await
        .expect("H3 ALPS stalled");
        assert_eq!(result.is_ok(), succeeds, "{result:?}");
        let snapshot = recorder.snapshot();
        let evidence = snapshot
            .transports
            .iter()
            .find_map(|transport| {
                transport
                    .tls
                    .as_ref()
                    .and_then(|tls| tls.http3_alps.as_ref())
            })
            .unwrap_or_else(|| {
                panic!("H3 ALPS evidence missing for {payload:?}: {snapshot:?}; {result:?}")
            });
        assert_eq!(evidence.negotiated, enabled && payload.is_some());
        assert_eq!(
            evidence.peer_settings.as_ref(),
            if enabled {
                payload.as_deref().unwrap_or_default()
            } else {
                &[]
            }
        );
        if succeeds {
            server.finish().await;
        } else {
            server.abort();
        }
    }

    #[tokio::test]
    async fn chromium_h3_headers_and_transport_credit_reach_the_origin() {
        let ca = ProxyCa::generate("Chromium H3 wire policy", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let (origin, server) = spawn_origin_probed(
            leaf,
            "127.0.0.1".parse().unwrap(),
            1,
            Some(|connection, headers| {
                let params = connection.peer_transport_params().unwrap();
                assert_eq!(params.initial_max_data, 15_728_640);
                assert_eq!(params.initial_max_stream_data_bidi_local, 6_291_456);
                assert_eq!(params.initial_max_stream_data_bidi_remote, 6_291_456);
                assert_eq!(params.initial_max_stream_data_uni, 6_291_456);
                assert_eq!(params.initial_max_streams_bidi, 100);
                assert_eq!(params.initial_max_streams_uni, 103);
                assert_eq!(params.max_udp_payload_size, 1_472);
                assert!(!params.disable_active_migration);
                assert_eq!(params.ack_delay_exponent, 3);
                assert_eq!(params.max_ack_delay, 25);
                let (chosen, available) = params.version_information.as_ref().unwrap();
                assert_eq!(*chosen, 1);
                assert!(available.contains(&1));
                assert_eq!(available.len(), 2);
                let reserved = available.iter().find(|&&version| version != 1).unwrap();
                assert_eq!(reserved & 0x0f0f_0f0f, 0x0a0a_0a0a);
                assert_eq!(connection.destination_id().len(), 0);
                let names = headers
                    .iter()
                    .take(4)
                    .map(quiche::h3::NameValue::name)
                    .collect::<Vec<_>>();
                assert_eq!(
                    names,
                    [b":method".as_slice(), b":authority", b":scheme", b":path"]
                );
            }),
        )
        .await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 1).unwrap(),
        );
        let tls = UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default());
        let client = H3OriginClient::new(tls, H3TransportLimits::default());
        let response = client
            .execute(h3_request(origin, "/proof"), origin.port(), 1024)
            .await
            .unwrap();
        assert_eq!(response.response.head.status, 200);
        server.finish().await;
    }

    #[test]
    fn buffered_h3_response_rejects_data_before_final_headers() {
        let mut response = ResponseAccumulator::new(1024);
        assert!(matches!(
            response.data(b"unexpected"),
            Err(H3OriginError::DataBeforeFinalHeaders)
        ));
    }

    #[tokio::test]
    async fn abandoned_producer_releases_an_unstarted_driver_after_pool_drop() {
        let ca = ProxyCa::generate("Unstarted h3 owner", 2).unwrap();
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 1).unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                max_pool_entries: 1,
                ..Default::default()
            },
        );
        let slots = client.connections.clone();
        let key = client.pool_key("localhost".into(), 443, 443);
        let (sender, lease) = client.sender_for(&key).await.unwrap();
        drop(client);
        assert_eq!(slots.available_permits(), 0);
        // No command was enqueued; the driver is still awaiting its first
        // producer. It must release ownership when that producer is abandoned.
        drop(sender);
        drop(lease);
        timeout(std::time::Duration::from_secs(1), async {
            while slots.available_permits() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancelled_retirement_waiter_does_not_strand_other_idle_owners() {
        let slots = Arc::new(tokio::sync::Semaphore::new(2));
        let mut entries = Vec::new();
        let mut owners = Vec::new();
        let mut notifications = Vec::new();
        for _ in 0..2 {
            let permit = slots.clone().acquire_owned().await.unwrap();
            let (sender, receiver) = mpsc::channel(1);
            let (notification, stopped) = watch::channel(false);
            let owner = tokio::spawn(async move {
                let _permit = permit;
                let _receiver = receiver;
                std::future::pending::<()>().await;
            });
            entries.push(PoolEntry {
                sender,
                requests: Arc::new(AtomicUsize::new(0)),
                abort: owner.abort_handle(),
                stopped,
            });
            owners.push(owner);
            // Hold cleanup notification so the admitting caller can be
            // cancelled while it waits for the first retired owner.
            notifications.push(notification);
        }
        let retirement = tokio::spawn(retire_entries(entries));
        timeout(std::time::Duration::from_secs(1), async {
            while !owners[0].is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        retirement.abort();
        let _ = retirement.await;
        for owner in owners {
            assert!(
                timeout(std::time::Duration::from_secs(1), owner)
                    .await
                    .unwrap()
                    .unwrap_err()
                    .is_cancelled()
            );
        }
        assert_eq!(slots.available_permits(), 2);
        drop(notifications);
    }

    #[tokio::test]
    async fn local_h3_origin_uses_shared_verified_context() {
        let ca = ProxyCa::generate("Transmog h3 origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let bind_ip = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .next()
            .unwrap()
            .ip();
        let (origin, server) = spawn_origin(leaf, bind_ip).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 41)
                .unwrap(),
        );
        let performance = PerformanceRecorder::new(std::time::SystemTime::now(), Instant::now());
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(2),
                ..H3TransportLimits::default()
            },
        )
        .with_performance(Some(performance.clone()));
        let request = CanonicalRequest {
            head: RequestHead {
                method: "GET".to_owned(),
                target: Target {
                    scheme: "https".to_owned(),
                    authority: format!("localhost:{}", origin.port()),
                    host: "localhost".to_owned(),
                    port: origin.port(),
                    path: "/proof".to_owned(),
                    query: None,
                },
                headers: HeaderBlock::from_fields(vec![
                    HeaderField::try_new("x-h3-proof", "yes").unwrap(),
                ]),
                source_version: HttpLegVersion::Http1,
            },
            body: Vec::new(),
        };
        let result = client.execute(request, origin.port(), 1024).await.unwrap();
        assert_eq!(result.response.head.status, 200);
        assert_eq!(result.response.head.source_version, HttpLegVersion::Http3);
        assert_eq!(result.telemetry.alpn, "h3");
        assert_eq!(result.telemetry.trust_generation, 41);
        assert_ne!(
            result.telemetry.peer_chain_sha256,
            [] as [std::string::String; 0]
        );
        assert_eq!(
            result.response.body,
            vec![BodyFrame::Data(Bytes::from_static(b"h3-ok"))]
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn h3_happy_eyeballs_uses_a_working_alternate_family() {
        let ca = ProxyCa::generate("Transmog H3 Happy Eyeballs origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let bind_ip = "127.0.0.1".parse().unwrap();
        let (origin, server) = spawn_origin(leaf, bind_ip).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 42)
                .unwrap(),
        );
        let tls = UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default());
        let limits = H3TransportLimits {
            idle_timeout: std::time::Duration::from_secs(2),
            ..H3TransportLimits::default()
        };
        let unreachable_v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, origin.port()));
        let config = HappyEyeballsConfig::new(std::time::Duration::from_millis(10), 4).unwrap();
        let (driver, selected) = timeout(
            std::time::Duration::from_secs(1),
            transmog_network::race_candidates(vec![unreachable_v6, origin], config, |peer_addr| {
                H3ConnectionDriver::connect_address(
                    "localhost".to_owned(),
                    origin.port(),
                    peer_addr,
                    tls.clone(),
                    limits,
                    None,
                    None,
                    None,
                )
            }),
        )
        .await
        .expect("alternate-family QUIC handshake did not win")
        .unwrap();
        assert_eq!(selected, origin);
        assert_eq!(driver.peer_addr, origin);
        assert!(driver.connection.is_established());
        drop(driver);
        server.abort();
    }

    #[tokio::test]
    async fn local_h3_origin_with_unknown_root_fails_closed() {
        let origin_ca = ProxyCa::generate("Transmog untrusted h3 origin", 2).unwrap();
        let leaf = origin_ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let bind_ip = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .next()
            .unwrap()
            .ip();
        let (origin, server) = spawn_origin(leaf, bind_ip).await;
        let unrelated_ca = ProxyCa::generate("unrelated h3 root", 2).unwrap();
        let trust = Arc::new(
            TrustSnapshot::load(
                &StaticTrust(vec![unrelated_ca.certificate().to_der().unwrap()]),
                42,
            )
            .unwrap(),
        );
        let performance = PerformanceRecorder::new(std::time::SystemTime::now(), Instant::now());
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(1),
                ..H3TransportLimits::default()
            },
        )
        .with_performance(Some(performance.clone()));
        let request = CanonicalRequest {
            head: RequestHead {
                method: "GET".to_owned(),
                target: Target {
                    scheme: "https".to_owned(),
                    authority: format!("localhost:{}", origin.port()),
                    host: "localhost".to_owned(),
                    port: origin.port(),
                    path: "/must-fail".to_owned(),
                    query: None,
                },
                headers: HeaderBlock::new(),
                source_version: HttpLegVersion::Http1,
            },
            body: Vec::new(),
        };
        assert!(client.execute(request, origin.port(), 1024).await.is_err());
        let sample = performance.snapshot();
        let tls = sample
            .transports
            .iter()
            .find_map(|transport| transport.tls.as_ref())
            .expect("failed H3 certificate evidence");
        assert_ne!(
            tls.server_chain,
            [] as [transmog_core::PublicCertificate; 0]
        );
        assert!(!tls.server_chain[0].der.is_empty());
        assert!(matches!(
            tls.verification,
            Some(transmog_core::VerificationResult::Rejected { .. })
        ));
        assert!(
            tls.errors
                .iter()
                .any(|error| error.contains("Certificate verification"))
        );
        server.abort();
    }

    #[tokio::test]
    async fn local_h3_origin_with_wrong_hostname_fails_closed() {
        let origin_ca = ProxyCa::generate("Transmog wrong-host h3 origin", 2).unwrap();
        let leaf = origin_ca
            .issue(EndpointIdentity::parse("wrong.example").unwrap(), 1)
            .unwrap();
        let bind_ip = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .next()
            .unwrap()
            .ip();
        let (origin, server) = spawn_origin(leaf, bind_ip).await;
        let trust = Arc::new(
            TrustSnapshot::load(
                &StaticTrust(vec![origin_ca.certificate().to_der().unwrap()]),
                43,
            )
            .unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(1),
                ..H3TransportLimits::default()
            },
        );
        let request = CanonicalRequest {
            head: RequestHead {
                method: "GET".to_owned(),
                target: Target {
                    scheme: "https".to_owned(),
                    authority: format!("localhost:{}", origin.port()),
                    host: "localhost".to_owned(),
                    port: origin.port(),
                    path: "/must-fail".to_owned(),
                    query: None,
                },
                headers: HeaderBlock::new(),
                source_version: HttpLegVersion::Http1,
            },
            body: Vec::new(),
        };
        assert!(client.execute(request, origin.port(), 1024).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn local_h3_origin_accepts_an_exact_ip_san() {
        let ca = ProxyCa::generate("Transmog IP-SAN h3 origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("127.0.0.1").unwrap(), 1)
            .unwrap();
        let bind_ip = "127.0.0.1".parse().unwrap();
        let (origin, server) = spawn_origin(leaf, bind_ip).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 44)
                .unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(2),
                ..H3TransportLimits::default()
            },
        );
        let request = CanonicalRequest {
            head: RequestHead {
                method: "GET".to_owned(),
                target: Target {
                    scheme: "https".to_owned(),
                    authority: format!("127.0.0.1:{}", origin.port()),
                    host: "127.0.0.1".to_owned(),
                    port: origin.port(),
                    path: "/ip-san".to_owned(),
                    query: None,
                },
                headers: HeaderBlock::from_fields(vec![
                    HeaderField::try_new("x-h3-proof", "yes").unwrap(),
                ]),
                source_version: HttpLegVersion::Http1,
            },
            body: Vec::new(),
        };
        let result = client.execute(request, origin.port(), 1024).await.unwrap();
        assert_eq!(result.response.head.status, 200);
        assert_eq!(result.telemetry.trust_generation, 44);
        server.finish().await;
    }

    #[tokio::test]
    async fn final_response_head_preserves_fin_evidence_in_both_h3_apis() {
        let ca = ProxyCa::generate("Transmog H3 final head origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let (origin, server) =
            spawn_origin_with_requests(leaf, "127.0.0.1".parse().unwrap(), 4).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 1).unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits::default(),
        );
        let expected_headers = HeaderBlock::from_fields(vec![
            HeaderField::try_new("content-type", "text/plain").unwrap(),
        ]);
        for (path, fin) in [("/final-head", true), ("/followed-by-body", false)] {
            let (buffered, ended_at_headers) = client
                .execute_with_response_end(h3_request(origin, path), origin.port(), 1024)
                .await
                .unwrap();
            assert_eq!(ended_at_headers, fin);
            assert_eq!(buffered.response.head.headers, expected_headers);
            assert_eq!(buffered.response.body.is_empty(), fin);

            let capacity = NonZeroUsize::MIN;
            let (sender, body) = BodyStream::channel(capacity);
            drop(sender);
            let streamed = client
                .execute_duplex_streaming(
                    StreamingRequest {
                        head: h3_request(origin, path).head,
                        body,
                    },
                    origin.port(),
                    1024,
                    capacity,
                )
                .await
                .unwrap();
            let mut streamed = streamed.response;
            assert_eq!(streamed.body.ended_at_headers(), fin);
            assert_eq!(streamed.head.headers, expected_headers);
            if !fin {
                assert_eq!(
                    streamed.body.recv().await.unwrap().unwrap(),
                    BodyFrame::Data(Bytes::from_static(b"h3-ok"))
                );
            }
            assert!(streamed.body.recv().await.is_none());
        }
        server.finish().await;
    }

    #[tokio::test]
    async fn duplex_streaming_api_returns_backpressured_response_frames() {
        let ca = ProxyCa::generate("Transmog streaming h3 origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let bind_ip = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .next()
            .unwrap()
            .ip();
        let (origin, server) = spawn_origin(leaf, bind_ip).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 44)
                .unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(2),
                ..H3TransportLimits::default()
            },
        );
        let capacity = NonZeroUsize::new(1).unwrap();
        let (request_sender, request_body) = BodyStream::channel(capacity);
        drop(request_sender);
        let request = h3_request(origin, "/stream");
        let mut result = client
            .execute_duplex_streaming(
                StreamingRequest {
                    head: request.head,
                    body: request_body,
                },
                origin.port(),
                1024,
                capacity,
            )
            .await
            .unwrap();
        assert_eq!(result.response.head.status, 200);
        assert_eq!(result.telemetry.trust_generation, 44);
        assert_eq!(
            result.response.body.recv().await.unwrap().unwrap(),
            BodyFrame::Data(Bytes::from_static(b"h3-ok"))
        );
        let terminal = result.response.body.recv().await;
        assert!(
            terminal.is_none(),
            "unexpected terminal frame: {terminal:?}"
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn duplex_response_arrives_before_the_h3_origin_finishes() {
        let ca = ProxyCa::generate("Transmog slow streaming h3 origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let bind_ip = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .next()
            .unwrap()
            .ip();
        let first_sent = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (origin, server) =
            spawn_slow_streaming_origin(leaf, bind_ip, first_sent.clone(), release.clone()).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 45)
                .unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(2),
                ..H3TransportLimits::default()
            },
        );
        let capacity = NonZeroUsize::new(1).unwrap();
        let (request_sender, request_body) = BodyStream::channel(capacity);
        drop(request_sender);
        let request = h3_request(origin, "/slow-stream");
        let mut result = client
            .execute_duplex_streaming(
                StreamingRequest {
                    head: request.head,
                    body: request_body,
                },
                origin.port(),
                1024,
                capacity,
            )
            .await
            .unwrap();
        timeout(std::time::Duration::from_secs(1), first_sent.notified())
            .await
            .expect("H3 fixture never sent its first chunk");
        assert_eq!(
            timeout(
                std::time::Duration::from_millis(500),
                result.response.body.recv()
            )
            .await
            .expect("H3 client buffered until the complete response")
            .unwrap()
            .unwrap(),
            BodyFrame::Data(Bytes::from_static(b"first"))
        );
        assert!(!server.is_finished());
        release.notify_one();
        assert_eq!(
            result.response.body.recv().await.unwrap().unwrap(),
            BodyFrame::Data(Bytes::from_static(b"second"))
        );
        assert!(result.response.body.recv().await.is_none());
        server.finish().await;
    }

    #[tokio::test]
    async fn duplex_request_arrives_before_the_producer_finishes() {
        let ca = ProxyCa::generate("Transmog request streaming h3 origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let bind_ip = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .next()
            .unwrap()
            .ip();
        let first_seen = Arc::new(tokio::sync::Notify::new());
        let (origin, server) =
            spawn_request_streaming_origin(leaf, bind_ip, first_seen.clone()).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 46)
                .unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(2),
                ..H3TransportLimits::default()
            },
        );
        let capacity = NonZeroUsize::new(1).unwrap();
        let (request_sender, request_body) = BodyStream::channel(capacity);
        let request = h3_request(origin, "/request-stream");
        let exchange = tokio::spawn(async move {
            client
                .execute_duplex_streaming(
                    StreamingRequest {
                        head: request.head,
                        body: request_body,
                    },
                    origin.port(),
                    1024,
                    capacity,
                )
                .await
        });
        request_sender
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"first"))))
            .await
            .unwrap();
        timeout(std::time::Duration::from_millis(500), first_seen.notified())
            .await
            .expect("H3 client buffered request data until producer completion");
        request_sender
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"second"))))
            .await
            .unwrap();
        drop(request_sender);

        let mut result = timeout(std::time::Duration::from_secs(1), exchange)
            .await
            .expect("streaming H3 request did not complete")
            .unwrap()
            .unwrap();
        assert_eq!(
            result.response.body.recv().await.unwrap().unwrap(),
            BodyFrame::Data(Bytes::from_static(b"request-ok"))
        );
        assert!(result.response.body.recv().await.is_none());
        server.finish().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // Exercise simultaneous streams and admission changes on the same connection.
    async fn pooled_connection_multiplexes_concurrent_requests() {
        let ca = ProxyCa::generate("Transmog pooled h3 origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let bind_ip = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .next()
            .unwrap()
            .ip();
        let (origin, server) = spawn_multiplex_origin(leaf, bind_ip).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 43)
                .unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(2),
                ..H3TransportLimits::default()
            },
        );

        let first_metrics = PerformanceRecorder::new(std::time::SystemTime::now(), Instant::now());
        let second_metrics = PerformanceRecorder::new(std::time::SystemTime::now(), Instant::now());
        let slow_client = client.clone().with_performance(Some(first_metrics.clone()));
        let slow = tokio::spawn(async move {
            slow_client
                .execute(h3_request(origin, "/slow"), origin.port(), 1024)
                .await
        });
        timeout(std::time::Duration::from_secs(1), async {
            while client.pool.lock().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        client
            .protocols
            .set(transmog_core::connection_policy::AllowedHttpProtocols {
                http1: true,
                http2: true,
                http3: false,
            });
        let fast = timeout(
            std::time::Duration::from_secs(1),
            client
                .clone()
                .with_performance(Some(second_metrics.clone()))
                .execute(h3_request(origin, "/fast"), origin.port(), 1024),
        )
        .await
        .expect("fast H3 stream was blocked by the concurrent slow stream")
        .unwrap();
        assert_eq!(
            fast.response.body,
            vec![BodyFrame::Data(Bytes::from_static(b"fast"))]
        );
        assert_eq!(fast.telemetry.trust_generation, 43);

        let slow = timeout(std::time::Duration::from_secs(1), slow)
            .await
            .expect("slow H3 stream did not finish")
            .unwrap()
            .unwrap();
        assert_eq!(
            slow.response.body,
            vec![BodyFrame::Data(Bytes::from_static(b"slow"))]
        );
        assert_eq!(slow.telemetry.peer_addr, fast.telemetry.peer_addr);
        let first = first_metrics.snapshot();
        let second = second_metrics.snapshot();
        assert_eq!(
            first.transports[0].connection_id,
            second.transports[0].connection_id
        );
        assert_ne!(first.transports[0].shared, second.transports[0].shared);
        for sample in [&first, &second] {
            assert!(sample.valid());
            let connection = &sample.transports[0];
            assert!(connection.tls_micros.is_some());
            assert!(
                connection
                    .setup_timings
                    .iter()
                    .any(|timing| timing.phase == "quic")
            );
            for timing in &connection.setup_timings {
                assert!(
                    timing.request_wait_micros
                        <= timing
                            .ended_offset_micros
                            .saturating_sub(timing.began_offset_micros)
                            .cast_unsigned()
                );
            }
            let quic = connection.quic.as_ref().unwrap();
            assert!(quic.packets_sent > 0);
            assert!(quic.packets_received > 0);
            assert!(quic.rtt_micros.is_some());
            assert!(
                sample
                    .points
                    .iter()
                    .any(|point| point.milestone == Milestone::UpstreamResponseDone)
            );
        }

        client
            .protocols
            .set(transmog_core::connection_policy::AllowedHttpProtocols {
                http1: true,
                http2: true,
                http3: false,
            });
        let isolated = client.clone().with_network_isolation(
            transmog_core::connection_policy::NetworkIsolationKey::new("another caller"),
        );
        assert!(matches!(
            isolated
                .execute(h3_request(origin, "/fast"), origin.port(), 1024)
                .await,
            Err(H3OriginError::ProtocolDisabled)
        ));
        server.finish().await;
    }

    #[tokio::test]
    async fn paused_h3_body_consumer_does_not_block_an_unrelated_stream() {
        let ca = ProxyCa::generate("Transmog backpressured h3 origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let bind_ip = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .next()
            .unwrap()
            .ip();
        let (origin, server) = spawn_multiplex_origin(leaf, bind_ip).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 47)
                .unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(2),
                ..H3TransportLimits::default()
            },
        );
        let capacity = NonZeroUsize::new(1).unwrap();

        let slow_client = client.clone();
        let slow = tokio::spawn(async move {
            let (sender, body) = BodyStream::channel(capacity);
            drop(sender);
            slow_client
                .execute_duplex_streaming(
                    StreamingRequest {
                        head: h3_request(origin, "/slow").head,
                        body,
                    },
                    origin.port(),
                    1024,
                    capacity,
                )
                .await
        });
        let fast_client = client.clone();
        let fast = tokio::spawn(async move {
            let (sender, body) = BodyStream::channel(capacity);
            drop(sender);
            fast_client
                .execute_duplex_streaming(
                    StreamingRequest {
                        head: h3_request(origin, "/fast").head,
                        body,
                    },
                    origin.port(),
                    1024,
                    capacity,
                )
                .await
        });

        let mut slow = timeout(std::time::Duration::from_secs(1), slow)
            .await
            .expect("slow H3 response head was not received")
            .unwrap()
            .unwrap();
        // Deliberately leave the slow response body queued at capacity while
        // the unrelated stream completes on the same QUIC connection.
        let mut fast = timeout(std::time::Duration::from_secs(1), fast)
            .await
            .expect("fast H3 stream was blocked by the paused body consumer")
            .unwrap()
            .unwrap();
        assert_eq!(
            fast.response.body.recv().await.unwrap().unwrap(),
            BodyFrame::Data(Bytes::from_static(b"fast"))
        );
        assert!(fast.response.body.recv().await.is_none());
        assert_eq!(
            slow.response.body.recv().await.unwrap().unwrap(),
            BodyFrame::Data(Bytes::from_static(b"slow"))
        );
        assert!(slow.response.body.recv().await.is_none());
        assert_eq!(slow.telemetry.peer_addr, fast.telemetry.peer_addr);
        server.finish().await;
    }

    #[tokio::test]
    async fn cancelling_one_h3_response_body_does_not_close_an_unrelated_stream() {
        let ca = ProxyCa::generate("Transmog cancelled h3 origin", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let bind_ip = tokio::net::lookup_host(("localhost", 0))
            .await
            .unwrap()
            .next()
            .unwrap()
            .ip();
        let (origin, server) = spawn_multiplex_origin(leaf, bind_ip).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 48)
                .unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits {
                idle_timeout: std::time::Duration::from_secs(2),
                ..H3TransportLimits::default()
            },
        );
        let capacity = NonZeroUsize::new(1).unwrap();

        let slow_client = client.clone();
        let slow = tokio::spawn(async move {
            let (sender, body) = BodyStream::channel(capacity);
            drop(sender);
            slow_client
                .execute_duplex_streaming(
                    StreamingRequest {
                        head: h3_request(origin, "/slow").head,
                        body,
                    },
                    origin.port(),
                    1024,
                    capacity,
                )
                .await
        });
        let fast_client = client.clone();
        let fast = tokio::spawn(async move {
            let (sender, body) = BodyStream::channel(capacity);
            drop(sender);
            fast_client
                .execute_duplex_streaming(
                    StreamingRequest {
                        head: h3_request(origin, "/fast").head,
                        body,
                    },
                    origin.port(),
                    1024,
                    capacity,
                )
                .await
        });

        let slow = timeout(std::time::Duration::from_secs(1), slow)
            .await
            .expect("cancelled H3 response head was not received")
            .unwrap()
            .unwrap();
        drop(slow.response.body);
        let mut fast = timeout(std::time::Duration::from_secs(1), fast)
            .await
            .expect("unrelated H3 response head was not received")
            .unwrap()
            .unwrap();
        assert_eq!(
            fast.response.body.recv().await.unwrap().unwrap(),
            BodyFrame::Data(Bytes::from_static(b"fast"))
        );
        assert!(fast.response.body.recv().await.is_none());
        server.finish().await;
    }

    fn h3_request(origin: SocketAddr, path: &str) -> CanonicalRequest {
        CanonicalRequest {
            head: RequestHead {
                method: "GET".to_owned(),
                target: Target {
                    scheme: "https".to_owned(),
                    authority: format!("localhost:{}", origin.port()),
                    host: "localhost".to_owned(),
                    port: origin.port(),
                    path: path.to_owned(),
                    query: None,
                },
                headers: HeaderBlock::from_fields(vec![
                    HeaderField::try_new("x-h3-proof", "yes").unwrap(),
                ]),
                source_version: HttpLegVersion::Http2,
            },
            body: Vec::new(),
        }
    }

    struct TestOrigin {
        // Retain the bound socket after the fixture task returns so Linux does
        // not deliver an ICMP port-unreachable error before the client has
        // consumed the final QUIC packets.
        socket: Arc<UdpSocket>,
        task: JoinHandle<()>,
    }

    impl TestOrigin {
        fn is_finished(&self) -> bool {
            self.task.is_finished()
        }

        async fn finish(self) {
            let Self { socket, task } = self;
            let result = task.await;
            drop(socket);
            result.unwrap();
        }

        fn abort(self) {
            self.task.abort();
        }
    }

    #[tokio::test]
    async fn disabled_reuse_gives_sequential_and_concurrent_h3_requests_distinct_connections() {
        let ca = ProxyCa::generate("Dedicated H3 connections", 2).unwrap();
        let leaf = ca
            .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
            .unwrap();
        let (origin, server) =
            spawn_origin_with_requests(leaf, "127.0.0.1".parse().unwrap(), 4).await;
        let trust = Arc::new(
            TrustSnapshot::load(&StaticTrust(vec![ca.certificate().to_der().unwrap()]), 41)
                .unwrap(),
        );
        let client = H3OriginClient::new(
            UpstreamTlsContextFactory::new(trust, UpstreamTlsPolicy::default()),
            H3TransportLimits::default(),
        );
        client.protocols.set_reuse_connections(false);
        let samples = (0..4)
            .map(|_| PerformanceRecorder::new(std::time::SystemTime::now(), Instant::now()))
            .collect::<Vec<_>>();
        for sample in &samples[..2] {
            let result = client
                .clone()
                .with_performance(Some(sample.clone()))
                .execute(h3_request(origin, "/proof"), origin.port(), 1024)
                .await
                .unwrap();
            assert_eq!(result.response.head.status, 200);
        }
        let left = client.clone().with_performance(Some(samples[2].clone()));
        let right = client.clone().with_performance(Some(samples[3].clone()));
        let (left, right) = tokio::join!(
            left.execute(h3_request(origin, "/proof"), origin.port(), 1024),
            right.execute(h3_request(origin, "/proof"), origin.port(), 1024)
        );
        assert_eq!(left.unwrap().response.head.status, 200);
        assert_eq!(right.unwrap().response.head.status, 200);
        let connections = samples
            .iter()
            .map(|sample| sample.snapshot().transports[0].connection_id.clone())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(connections.len(), 4);
        assert!(client.pool.lock().await.is_empty());
        server.finish().await;
    }

    async fn spawn_origin(
        leaf: transmog_tls::IssuedLeaf,
        bind_ip: std::net::IpAddr,
    ) -> (SocketAddr, TestOrigin) {
        spawn_origin_with_requests(leaf, bind_ip, 1).await
    }

    async fn spawn_origin_with_requests(
        leaf: transmog_tls::IssuedLeaf,
        bind_ip: std::net::IpAddr,
        requests: usize,
    ) -> (SocketAddr, TestOrigin) {
        spawn_origin_probed(leaf, bind_ip, requests, None).await
    }

    type RequestProbe = fn(&quiche::Connection, &[quiche::h3::Header]);
    async fn spawn_origin_probed(
        leaf: transmog_tls::IssuedLeaf,
        bind_ip: std::net::IpAddr,
        requests: usize,
        probe: Option<RequestProbe>,
    ) -> (SocketAddr, TestOrigin) {
        spawn_origin_configured(leaf, bind_ip, requests, probe, None).await
    }

    async fn spawn_origin_configured(
        leaf: transmog_tls::IssuedLeaf,
        bind_ip: std::net::IpAddr,
        requests: usize,
        probe: Option<RequestProbe>,
        alps: Option<Vec<u8>>,
    ) -> (SocketAddr, TestOrigin) {
        let mut tls = SslContext::builder(SslMethod::tls()).unwrap();
        tls.set_certificate(&leaf.certificate).unwrap();
        tls.set_private_key(&leaf.private_key).unwrap();
        tls.check_private_key().unwrap();
        let mut config =
            quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, tls).unwrap();
        config
            .set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
            .unwrap();
        config.set_max_idle_timeout(2_000);
        config.set_max_recv_udp_payload_size(MAX_DATAGRAM_SIZE);
        config.set_max_send_udp_payload_size(MAX_DATAGRAM_SIZE);
        config.set_initial_max_data(1024 * 1024);
        config.set_initial_max_stream_data_bidi_local(256 * 1024);
        config.set_initial_max_stream_data_bidi_remote(256 * 1024);
        config.set_initial_max_stream_data_uni(256 * 1024);
        config.set_initial_max_streams_bidi(16);
        config.set_initial_max_streams_uni(16);
        config.set_disable_active_migration(true);

        let socket = Arc::new(UdpSocket::bind((bind_ip, 0)).await.unwrap());
        let local = socket.local_addr().unwrap();
        let task_socket = Arc::clone(&socket);
        let task = tokio::spawn(async move {
            run_origin(task_socket, local, config, requests, probe, alps).await;
        });
        (local, TestOrigin { socket, task })
    }

    async fn spawn_multiplex_origin(
        leaf: transmog_tls::IssuedLeaf,
        bind_ip: std::net::IpAddr,
    ) -> (SocketAddr, TestOrigin) {
        let mut tls = SslContext::builder(SslMethod::tls()).unwrap();
        tls.set_certificate(&leaf.certificate).unwrap();
        tls.set_private_key(&leaf.private_key).unwrap();
        tls.check_private_key().unwrap();
        let mut config =
            quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, tls).unwrap();
        config
            .set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
            .unwrap();
        config.set_max_idle_timeout(2_000);
        config.set_max_recv_udp_payload_size(MAX_DATAGRAM_SIZE);
        config.set_max_send_udp_payload_size(MAX_DATAGRAM_SIZE);
        config.set_initial_max_data(1024 * 1024);
        config.set_initial_max_stream_data_bidi_local(256 * 1024);
        config.set_initial_max_stream_data_bidi_remote(256 * 1024);
        config.set_initial_max_stream_data_uni(256 * 1024);
        config.set_initial_max_streams_bidi(16);
        config.set_initial_max_streams_uni(16);
        config.set_disable_active_migration(true);

        let socket = Arc::new(UdpSocket::bind((bind_ip, 0)).await.unwrap());
        let local = socket.local_addr().unwrap();
        let task = tokio::spawn(run_multiplex_origin(Arc::clone(&socket), local, config));
        (local, TestOrigin { socket, task })
    }

    async fn spawn_slow_streaming_origin(
        leaf: transmog_tls::IssuedLeaf,
        bind_ip: std::net::IpAddr,
        first_sent: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) -> (SocketAddr, TestOrigin) {
        let mut tls = SslContext::builder(SslMethod::tls()).unwrap();
        tls.set_certificate(&leaf.certificate).unwrap();
        tls.set_private_key(&leaf.private_key).unwrap();
        tls.check_private_key().unwrap();
        let mut config =
            quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, tls).unwrap();
        config
            .set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
            .unwrap();
        config.set_max_idle_timeout(2_000);
        config.set_max_recv_udp_payload_size(MAX_DATAGRAM_SIZE);
        config.set_max_send_udp_payload_size(MAX_DATAGRAM_SIZE);
        config.set_initial_max_data(1024 * 1024);
        config.set_initial_max_stream_data_bidi_local(256 * 1024);
        config.set_initial_max_stream_data_bidi_remote(256 * 1024);
        config.set_initial_max_stream_data_uni(256 * 1024);
        config.set_initial_max_streams_bidi(16);
        config.set_initial_max_streams_uni(16);
        config.set_disable_active_migration(true);

        let socket = Arc::new(UdpSocket::bind((bind_ip, 0)).await.unwrap());
        let local = socket.local_addr().unwrap();
        let task = tokio::spawn(run_slow_streaming_origin(
            Arc::clone(&socket),
            local,
            config,
            first_sent,
            release,
        ));
        (local, TestOrigin { socket, task })
    }

    async fn spawn_request_streaming_origin(
        leaf: transmog_tls::IssuedLeaf,
        bind_ip: std::net::IpAddr,
        first_seen: Arc<tokio::sync::Notify>,
    ) -> (SocketAddr, TestOrigin) {
        let mut tls = SslContext::builder(SslMethod::tls()).unwrap();
        tls.set_certificate(&leaf.certificate).unwrap();
        tls.set_private_key(&leaf.private_key).unwrap();
        tls.check_private_key().unwrap();
        let mut config =
            quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, tls).unwrap();
        config
            .set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
            .unwrap();
        config.set_max_idle_timeout(2_000);
        config.set_max_recv_udp_payload_size(MAX_DATAGRAM_SIZE);
        config.set_max_send_udp_payload_size(MAX_DATAGRAM_SIZE);
        config.set_initial_max_data(1024 * 1024);
        config.set_initial_max_stream_data_bidi_local(256 * 1024);
        config.set_initial_max_stream_data_bidi_remote(256 * 1024);
        config.set_initial_max_stream_data_uni(256 * 1024);
        config.set_initial_max_streams_bidi(16);
        config.set_initial_max_streams_uni(16);
        config.set_disable_active_migration(true);

        let socket = Arc::new(UdpSocket::bind((bind_ip, 0)).await.unwrap());
        let local = socket.local_addr().unwrap();
        let task = tokio::spawn(run_request_streaming_origin(
            Arc::clone(&socket),
            local,
            config,
            first_seen,
        ));
        (local, TestOrigin { socket, task })
    }

    #[allow(clippy::too_many_lines)]
    async fn run_request_streaming_origin(
        socket: Arc<UdpSocket>,
        local: SocketAddr,
        mut config: quiche::Config,
        first_seen: Arc<tokio::sync::Notify>,
    ) {
        let mut connection = None;
        let h3_config = quiche::h3::Config::new().unwrap();
        let mut http3 = None;
        let mut recv_buffer = vec![0_u8; MAX_UDP_PACKET_SIZE];
        let mut send_buffer = vec![0_u8; MAX_DATAGRAM_SIZE];
        let mut request_body = Vec::new();

        loop {
            let (read, from) = timeout(
                std::time::Duration::from_secs(3),
                socket.recv_from(&mut recv_buffer),
            )
            .await
            .expect("request-streaming H3 client stalled")
            .unwrap();
            if connection.is_none() {
                let header =
                    quiche::Header::from_slice(&mut recv_buffer[..read], quiche::MAX_CONN_ID_LEN)
                        .unwrap();
                assert_eq!(header.ty, quiche::Type::Initial);
                let mut source_id = [0_u8; quiche::MAX_CONN_ID_LEN];
                rand_bytes(&mut source_id).unwrap();
                let source_id = quiche::ConnectionId::from_ref(&source_id);
                connection =
                    Some(quiche::accept(&source_id, None, local, from, &mut config).unwrap());
            }
            let connection = connection.as_mut().unwrap();
            match connection.recv(
                &mut recv_buffer[..read],
                quiche::RecvInfo { from, to: local },
            ) {
                Ok(_) | Err(quiche::Error::Done) => {}
                Err(error) => panic!("request-streaming H3 server recv failed: {error}"),
            }
            if connection.is_established() && http3.is_none() {
                http3 =
                    Some(quiche::h3::Connection::with_transport(connection, &h3_config).unwrap());
            }
            let mut finished_stream = None;
            if let Some(http3) = http3.as_mut() {
                loop {
                    match http3.poll(connection) {
                        Ok((_, quiche::h3::Event::Headers { list, .. })) => {
                            assert!(list.iter().any(|header| {
                                header.name() == b"x-h3-proof" && header.value() == b"yes"
                            }));
                        }
                        Ok((stream_id, quiche::h3::Event::Data)) => loop {
                            match http3.recv_body(connection, stream_id, &mut recv_buffer) {
                                Ok(read) => {
                                    request_body.extend_from_slice(&recv_buffer[..read]);
                                    if request_body == b"first" {
                                        first_seen.notify_one();
                                    }
                                }
                                Err(quiche::h3::Error::Done) => break,
                                Err(error) => {
                                    panic!("request-streaming H3 body failed: {error}")
                                }
                            }
                        },
                        Ok((stream_id, quiche::h3::Event::Finished)) => {
                            finished_stream = Some(stream_id);
                        }
                        Ok((_, _)) => {}
                        Err(quiche::h3::Error::Done) => break,
                        Err(error) => panic!("request-streaming H3 poll failed: {error}"),
                    }
                }
            }
            if let Some(stream_id) = finished_stream {
                assert_eq!(request_body, b"firstsecond");
                let http3 = http3.as_mut().unwrap();
                let headers = [
                    quiche::h3::Header::new(b":status", b"200"),
                    quiche::h3::Header::new(b"content-type", b"text/plain"),
                ];
                http3
                    .send_response(connection, stream_id, &headers, false)
                    .unwrap();
                http3
                    .send_body(connection, stream_id, b"request-ok", true)
                    .unwrap();
            }
            loop {
                match connection.send(&mut send_buffer) {
                    Ok((written, send_info)) => {
                        socket
                            .send_to(&send_buffer[..written], send_info.to)
                            .await
                            .unwrap();
                    }
                    Err(quiche::Error::Done) => break,
                    Err(error) => panic!("request-streaming H3 server send failed: {error}"),
                }
            }
            if finished_stream.is_some() {
                return;
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn run_slow_streaming_origin(
        socket: Arc<UdpSocket>,
        local: SocketAddr,
        mut config: quiche::Config,
        first_sent: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        let mut connection = None;
        let h3_config = quiche::h3::Config::new().unwrap();
        let mut http3 = None;
        let mut recv_buffer = vec![0_u8; MAX_UDP_PACKET_SIZE];
        let mut send_buffer = vec![0_u8; MAX_DATAGRAM_SIZE];
        let mut response_stream = None;

        loop {
            let (read, from) = timeout(
                std::time::Duration::from_secs(3),
                socket.recv_from(&mut recv_buffer),
            )
            .await
            .expect("streaming H3 client stalled")
            .unwrap();
            if connection.is_none() {
                let header =
                    quiche::Header::from_slice(&mut recv_buffer[..read], quiche::MAX_CONN_ID_LEN)
                        .unwrap();
                assert_eq!(header.ty, quiche::Type::Initial);
                let mut source_id = [0_u8; quiche::MAX_CONN_ID_LEN];
                rand_bytes(&mut source_id).unwrap();
                let source_id = quiche::ConnectionId::from_ref(&source_id);
                connection =
                    Some(quiche::accept(&source_id, None, local, from, &mut config).unwrap());
            }
            let connection = connection.as_mut().unwrap();
            match connection.recv(
                &mut recv_buffer[..read],
                quiche::RecvInfo { from, to: local },
            ) {
                Ok(_) | Err(quiche::Error::Done) => {}
                Err(error) => panic!("streaming H3 server recv failed: {error}"),
            }
            if connection.is_established() && http3.is_none() {
                http3 =
                    Some(quiche::h3::Connection::with_transport(connection, &h3_config).unwrap());
            }
            if let Some(http3) = http3.as_mut() {
                loop {
                    match http3.poll(connection) {
                        Ok((stream_id, quiche::h3::Event::Headers { list, .. })) => {
                            assert!(list.iter().any(|header| {
                                header.name() == b"x-h3-proof" && header.value() == b"yes"
                            }));
                            let headers = [
                                quiche::h3::Header::new(b":status", b"200"),
                                quiche::h3::Header::new(b"content-type", b"text/plain"),
                            ];
                            http3
                                .send_response(connection, stream_id, &headers, false)
                                .unwrap();
                            http3
                                .send_body(connection, stream_id, b"first", false)
                                .unwrap();
                            response_stream = Some(stream_id);
                        }
                        Ok((stream_id, quiche::h3::Event::Data)) => loop {
                            match http3.recv_body(connection, stream_id, &mut recv_buffer) {
                                Ok(_) => {}
                                Err(quiche::h3::Error::Done) => break,
                                Err(error) => panic!("streaming H3 request body failed: {error}"),
                            }
                        },
                        Ok((_, _)) => {}
                        Err(quiche::h3::Error::Done) => break,
                        Err(error) => panic!("streaming H3 server poll failed: {error}"),
                    }
                }
            }
            loop {
                match connection.send(&mut send_buffer) {
                    Ok((written, send_info)) => {
                        socket
                            .send_to(&send_buffer[..written], send_info.to)
                            .await
                            .unwrap();
                    }
                    Err(quiche::Error::Done) => break,
                    Err(error) => panic!("streaming H3 server send failed: {error}"),
                }
            }
            if let Some(stream_id) = response_stream {
                first_sent.notify_one();
                release.notified().await;
                let http3 = http3.as_mut().unwrap();
                http3
                    .send_body(connection, stream_id, b"second", true)
                    .unwrap();
                loop {
                    match connection.send(&mut send_buffer) {
                        Ok((written, send_info)) => {
                            socket
                                .send_to(&send_buffer[..written], send_info.to)
                                .await
                                .unwrap();
                        }
                        Err(quiche::Error::Done) => break,
                        Err(error) => panic!("streaming H3 server final send failed: {error}"),
                    }
                }
                return;
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn run_multiplex_origin(
        socket: Arc<UdpSocket>,
        local: SocketAddr,
        mut config: quiche::Config,
    ) {
        let mut connection = None;
        let h3_config = quiche::h3::Config::new().unwrap();
        let mut http3 = None;
        let mut recv_buffer = vec![0_u8; MAX_UDP_PACKET_SIZE];
        let mut send_buffer = vec![0_u8; MAX_DATAGRAM_SIZE];
        let mut slow_stream = None;
        let mut fast_stream = None;
        let mut responses_sent = 0_u8;

        loop {
            let (read, from) = timeout(
                std::time::Duration::from_secs(3),
                socket.recv_from(&mut recv_buffer),
            )
            .await
            .expect("pooled H3 client stalled")
            .unwrap();
            if connection.is_none() {
                let header =
                    quiche::Header::from_slice(&mut recv_buffer[..read], quiche::MAX_CONN_ID_LEN)
                        .unwrap();
                assert_eq!(header.ty, quiche::Type::Initial);
                let mut source_id = [0_u8; quiche::MAX_CONN_ID_LEN];
                rand_bytes(&mut source_id).unwrap();
                let source_id = quiche::ConnectionId::from_ref(&source_id);
                connection =
                    Some(quiche::accept(&source_id, None, local, from, &mut config).unwrap());
            }
            let connection = connection.as_mut().unwrap();
            match connection.recv(
                &mut recv_buffer[..read],
                quiche::RecvInfo { from, to: local },
            ) {
                Ok(_) | Err(quiche::Error::Done) => {}
                Err(error) => panic!("pooled H3 server recv failed: {error}"),
            }
            if connection.is_established() && http3.is_none() {
                http3 =
                    Some(quiche::h3::Connection::with_transport(connection, &h3_config).unwrap());
            }
            if let Some(http3) = http3.as_mut() {
                loop {
                    match http3.poll(connection) {
                        Ok((stream_id, quiche::h3::Event::Headers { list, .. })) => {
                            assert!(list.iter().any(|header| {
                                header.name() == b"x-h3-proof" && header.value() == b"yes"
                            }));
                            let path = pseudo_value(&list, b":path").unwrap().unwrap();
                            if path == b"/slow" {
                                slow_stream = Some(stream_id);
                            } else if path == b"/fast" {
                                fast_stream = Some(stream_id);
                            } else {
                                panic!("unexpected pooled H3 request path");
                            }
                            if fast_stream.is_some() && slow_stream.is_some() {
                                let fast = fast_stream.take().unwrap();
                                let slow = slow_stream.take().unwrap();
                                send_fixture_response(http3, connection, fast, b"fast");
                                send_fixture_response(http3, connection, slow, b"slow");
                                responses_sent = 2;
                            }
                        }
                        Ok((stream_id, quiche::h3::Event::Data)) => loop {
                            match http3.recv_body(connection, stream_id, &mut recv_buffer) {
                                Ok(_) => {}
                                Err(quiche::h3::Error::Done) => break,
                                Err(error) => panic!("pooled H3 request body failed: {error}"),
                            }
                        },
                        Ok((_, _)) => {}
                        Err(quiche::h3::Error::Done) => break,
                        Err(error) => panic!("pooled H3 server poll failed: {error}"),
                    }
                }
            }
            loop {
                match connection.send(&mut send_buffer) {
                    Ok((written, send_info)) => {
                        socket
                            .send_to(&send_buffer[..written], send_info.to)
                            .await
                            .unwrap();
                    }
                    Err(quiche::Error::Done) => break,
                    Err(error) => panic!("pooled H3 server send failed: {error}"),
                }
            }
            if responses_sent == 2 {
                return;
            }
        }
    }

    fn send_fixture_response(
        http3: &mut quiche::h3::Connection,
        connection: &mut quiche::Connection,
        stream_id: u64,
        body: &[u8],
    ) {
        let headers = [
            quiche::h3::Header::new(b":status", b"200"),
            quiche::h3::Header::new(b"content-type", b"text/plain"),
        ];
        http3
            .send_response(connection, stream_id, &headers, body.is_empty())
            .unwrap();
        if !body.is_empty() {
            http3.send_body(connection, stream_id, body, true).unwrap();
        }
    }

    async fn run_origin(
        socket: Arc<UdpSocket>,
        local: SocketAddr,
        mut config: quiche::Config,
        requests: usize,
        probe: Option<RequestProbe>,
        alps: Option<Vec<u8>>,
    ) {
        let mut peers = HashMap::new();
        let h3_config = quiche::h3::Config::new().unwrap();
        let mut recv_buffer = vec![0_u8; MAX_UDP_PACKET_SIZE];
        let mut send_buffer = vec![0_u8; MAX_DATAGRAM_SIZE];
        let mut response_sent = 0;

        loop {
            let (read, from) = timeout(
                std::time::Duration::from_secs(3),
                socket.recv_from(&mut recv_buffer),
            )
            .await
            .expect("H3 client stalled")
            .unwrap();
            let (connection, h3_connection) = peers.entry(from).or_insert_with(|| {
                let header =
                    quiche::Header::from_slice(&mut recv_buffer[..read], quiche::MAX_CONN_ID_LEN)
                        .unwrap();
                assert_eq!(header.ty, quiche::Type::Initial);
                if probe.is_some() {
                    assert_eq!(read, 1_250);
                    assert_eq!(header.dcid.len(), 8);
                    assert_eq!(header.scid.len(), 0);
                }
                let mut source_id = [0_u8; quiche::MAX_CONN_ID_LEN];
                rand_bytes(&mut source_id).unwrap();
                let source_id = quiche::ConnectionId::from_ref(&source_id);
                let mut connection =
                    quiche::accept(&source_id, None, local, from, &mut config).unwrap();
                if let Some(bytes) = &alps {
                    transmog_tls::configure_h3_application_settings(connection.as_mut(), bytes)
                        .unwrap();
                }
                (connection, None)
            });
            let info = quiche::RecvInfo { from, to: local };
            match connection.recv(&mut recv_buffer[..read], info) {
                Ok(_) | Err(quiche::Error::Done) => {}
                Err(error) => panic!("H3 server recv failed: {error}"),
            }
            if connection.is_established() && h3_connection.is_none() {
                *h3_connection =
                    Some(quiche::h3::Connection::with_transport(connection, &h3_config).unwrap());
            }
            if let Some(http3) = h3_connection.as_mut() {
                loop {
                    match http3.poll(connection) {
                        Ok((stream_id, quiche::h3::Event::Headers { list, .. })) => {
                            if let Some(probe) = probe {
                                probe(connection, &list);
                            }
                            assert!(list.iter().any(|header| {
                                header.name() == b"x-h3-proof" && header.value() == b"yes"
                            }));
                            let path = pseudo_value(&list, b":path").unwrap().unwrap();
                            let body: &[u8] = if path == b"/final-head" {
                                &[]
                            } else {
                                b"h3-ok"
                            };
                            send_fixture_response(http3, connection, stream_id, body);
                            response_sent += 1;
                        }
                        Ok((stream_id, quiche::h3::Event::Data)) => loop {
                            match http3.recv_body(connection, stream_id, &mut recv_buffer) {
                                Ok(_) => {}
                                Err(quiche::h3::Error::Done) => break,
                                Err(error) => panic!("H3 request body failed: {error}"),
                            }
                        },
                        Ok((_, _)) => {}
                        Err(quiche::h3::Error::Done) => break,
                        Err(error) => panic!("H3 server poll failed: {error}"),
                    }
                }
            }
            loop {
                match connection.send(&mut send_buffer) {
                    Ok((written, send_info)) => {
                        socket
                            .send_to(&send_buffer[..written], send_info.to)
                            .await
                            .unwrap();
                    }
                    Err(quiche::Error::Done) => break,
                    Err(error) => panic!("H3 server send failed: {error}"),
                }
            }
            if response_sent >= requests {
                return;
            }
        }
    }
}
