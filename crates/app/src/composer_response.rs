//! Replay evidence owns its bytes independently of Traffic retention and later sends.
use crate::{
    AppError, BodyStore, ErrorCategory, SessionDetail, body_store::SavedBodySource, inspector,
};
use bytes::Bytes;
use std::{
    io::{self, Read},
    sync::{Arc, OnceLock},
    time::SystemTime,
};
use transmog_core::{
    ClientIdentity, ConnectionId, RequestHead, ResponseHead, StreamId,
    intercept::{CompletedExchange, ExchangeId, ExchangeMetadata, OriginalTarget},
    observe::ExchangeBoundary,
};
use transmog_session::{
    BodySnapshot, ObservedRequestHead, ObservedResponseHead, ReplayResponse, SessionCatalog,
    SessionSnapshot, SessionTerminal,
};

pub(crate) const COMPOSER_DIRECT_ROUTE: &str = "composer-direct";
pub(crate) const PREPARED_REQUEST_NOTE: &str = "Prepared request with applied body framing. Reconstructed from this send; transport-generated headers and protocol framing were not observed.";

pub(crate) fn mark_prepared_request(snapshot: &mut SessionSnapshot) {
    snapshot.route_selection = Some((COMPOSER_DIRECT_ROUTE.into(), PREPARED_REQUEST_NOTE.into()));
    snapshot
        .performance
        .protocols
        .retain(|head| head.boundary != "client-request");
}

pub(crate) fn is_prepared_request(snapshot: &SessionSnapshot) -> bool {
    is_prepared_route(snapshot.route_selection.as_ref())
}

pub(crate) fn is_prepared_route(route: Option<&(Arc<str>, Arc<str>)>) -> bool {
    route.is_some_and(|(policy, _)| policy.as_ref() == COMPOSER_DIRECT_ROUTE)
}

pub(crate) struct ComposerResponse {
    pub snapshot: SessionSnapshot,
    pub store: BodyStore,
    origin: Option<crate::ComposerOrigin>,
    submitted: Option<crate::ComposerRequest>,
    direct: bool,
    traffic: OnceLock<TrafficPublication>,
}

struct TrafficPublication {
    catalog: SessionCatalog,
    store: BodyStore,
    id: ExchangeId,
}

impl Drop for TrafficPublication {
    fn drop(&mut self) {
        self.store.expire_composer(&self.catalog, self.id);
    }
}

pub(crate) struct PreparedComposerResponse {
    exchange_id: ExchangeId,
    store: BodyStore,
}

#[derive(Debug)]
pub(crate) struct ResponseBytes(pub(crate) Bytes);
impl SavedBodySource for ResponseBytes {
    fn open(&self) -> io::Result<Box<dyn Read + Send>> {
        self.open_at(0)
    }
    fn open_at(&self, offset: u64) -> io::Result<Box<dyn Read + Send>> {
        if offset > self.0.len() as u64 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut cursor = io::Cursor::new(self.0.clone());
        cursor.set_position(offset);
        Ok(Box::new(cursor))
    }
    fn length(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
}

impl ComposerResponse {
    pub(crate) fn prepare(
        service: &transmog_session::ApplicationSessionService,
    ) -> Result<PreparedComposerResponse, AppError> {
        let exchange_id = response_id(service)?;
        let store = BodyStore::replay().map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "Response bytes could not be retained for inspection",
                true,
            )
        })?;
        Ok(PreparedComposerResponse { exchange_id, store })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "One immutable replay envelope combines request, response and attribution."
    )]
    pub(crate) fn retain(
        prepared: PreparedComposerResponse,
        mut request: RequestHead,
        response: &ReplayResponse,
        started_at: SystemTime,
        redact: bool,
        origin: Option<crate::ComposerOrigin>,
        mut performance: transmog_core::performance::PerformanceEvidence,
        request_body: Arc<dyn SavedBodySource>,
        submitted: Option<crate::ComposerRequest>,
    ) -> Result<(Arc<Self>, SessionDetail), AppError> {
        let PreparedComposerResponse { exchange_id, store } = prepared;
        let mut head = ResponseHead {
            status: response.status,
            headers: response.headers.clone(),
            source_version: response.source_version,
        };
        store.register_saved(
            exchange_id,
            ExchangeBoundary::ClientResponse,
            &head.headers,
            Some(head.clone()),
            Arc::new(ResponseBytes(response.body.clone())),
            response.body.len() as u64,
            true,
        );
        let request_bytes = request_body.length().unwrap_or(0);
        store.register_saved(
            exchange_id,
            ExchangeBoundary::ClientRequest,
            &request.headers,
            None,
            request_body,
            request_bytes,
            true,
        );
        if redact {
            request.headers.redact_sensitive();
            head.headers.redact_sensitive();
        }
        let submitted = prepare_submitted(submitted, exchange_id, redact);
        request.source_version = response.source_version;
        let metadata = replay_metadata(exchange_id, &request, started_at);
        let snapshot = SessionSnapshot {
            request_number: 0,
            performance: {
                performance
                    .protocols
                    .push(transmog_core::performance::ProtocolObservation {
                        boundary: "client-response".into(),
                        version: match response.source_version {
                            transmog_core::HttpLegVersion::Http1 => "HTTP/1.1",
                            transmog_core::HttpLegVersion::Http2 => "HTTP/2",
                            transmog_core::HttpLegVersion::Http3 => "HTTP/3",
                        }
                        .into(),
                        reason: None,
                    });
                performance
            },
            imported: false,
            local_evidence: false,
            exchange_id,
            metadata: metadata.clone(),
            last_sequence: 0,
            sequence_loss: 0,
            breakpoint_local_response: None,
            request_heads: vec![ObservedRequestHead {
                boundary: ExchangeBoundary::ClientRequest,
                head: request.clone(),
            }],
            response_heads: vec![ObservedResponseHead {
                boundary: ExchangeBoundary::ClientResponse,
                ended_at_headers: false,
                head: head.clone(),
            }],
            bodies: Vec::new(),
            initialization_diagnostics: Vec::new(),
            hook_effects: Vec::new(),
            route_selection: None,
            route_attempts: Vec::new(),
            terminal: Some(SessionTerminal::Completed(CompletedExchange {
                metadata,
                request_head: request,
                response_head: head,
            })),
            terminal_at: Some(SystemTime::now()),
            websocket: None,
            stream: None,
            stream_history: transmog_core::stream::StreamHistory::default(),
        };
        let retained = Arc::new(Self {
            snapshot,
            store,
            origin,
            submitted,
            direct: true,
            traffic: OnceLock::new(),
        });
        let detail = retained.detail()?;
        Ok((retained, detail))
    }

    pub(crate) fn publish_to_traffic(
        &self,
        service: &transmog_session::ApplicationSessionService,
        store: &BodyStore,
        redact: bool,
    ) -> Result<String, AppError> {
        let catalog = service.catalog();
        let id = response_id(service)?;
        let private_id = self.snapshot.exchange_id;
        let mut snapshot = self.snapshot.clone();
        snapshot.exchange_id = id;
        Arc::make_mut(&mut snapshot.metadata).exchange_id = id;
        mark_prepared_request(&mut snapshot);
        let request = &mut snapshot.request_heads[0];
        let response = &mut snapshot.response_heads[0];
        if redact {
            request.head.headers.redact_sensitive();
            response.head.headers.redact_sensitive();
        }
        snapshot.terminal = Some(SessionTerminal::Completed(CompletedExchange {
            metadata: snapshot.metadata.clone(),
            request_head: request.head.clone(),
            response_head: response.head.clone(),
        }));
        let bodies = [
            (request.boundary, request.head.headers.clone(), None),
            (
                response.boundary,
                response.head.headers.clone(),
                Some(response.head.clone()),
            ),
        ]
        .into_iter()
        .filter_map(|(boundary, headers, head)| {
            let source = self.store.saved_body_source(private_id, boundary)?;
            let bytes = source.length()?;
            Some((boundary, headers, head, source, bytes))
        })
        .collect::<Vec<_>>();
        snapshot.bodies = bodies
            .iter()
            .map(|(boundary, _, _, _, bytes)| BodySnapshot {
                boundary: *boundary,
                observed_bytes: *bytes,
                retained_prefix: Bytes::new(),
                truncated: *bytes != 0,
                trailers: None,
            })
            .collect();
        // Traffic uses a distinct identity so shared inspection commands apply its
        // retention policy without granting access to Composer's private evidence.
        catalog
            .publish_local_session_with(snapshot, || {
                for (boundary, headers, head, source, bytes) in bodies {
                    store.register_composer_body(id, boundary, &headers, head, source, bytes);
                }
            })
            .map_err(|error| AppError::new(ErrorCategory::Unavailable, error.to_string(), false))?;
        let _ = self.traffic.set(TrafficPublication {
            catalog: catalog.clone(),
            store: store.clone(),
            id,
        });
        Ok(format!("{:032x}", id.0))
    }

    pub(crate) fn traffic_entry_id(&self) -> Option<String> {
        self.traffic_exchange().map(|id| format!("{:032x}", id.0))
    }

    pub(crate) fn traffic_exchange(&self) -> Option<ExchangeId> {
        self.traffic.get().map(|traffic| traffic.id)
    }

    pub(crate) fn detail(&self) -> Result<SessionDetail, AppError> {
        let mut detail = inspector::detail_from_snapshot(&self.snapshot, None)?;
        detail.stored_bodies = self.store.metadata(self.snapshot.exchange_id);
        self.append_origin(&mut detail.composer_origin, &mut detail.diagnostics);
        Ok(detail)
    }

    pub(crate) fn append_origin(
        &self,
        origin: &mut Option<crate::ComposerOrigin>,
        diagnostics: &mut Vec<String>,
    ) {
        origin.clone_from(&self.origin);
        if self.direct {
            diagnostics.push(self.sent_request().note.into());
        }
    }
    pub(crate) fn retained_bytes(&self) -> u64 {
        self.store
            .metadata(self.snapshot.exchange_id)
            .iter()
            .map(|body| body.retained_bytes)
            .sum::<u64>()
            .saturating_add(self.submitted.as_ref().map_or(0, |request| {
                (request.body.len() + request.url.len() + request.method.len()) as u64
                    + request
                        .headers
                        .iter()
                        .map(|header| (header.name.len() + header.value.len()) as u64)
                        .sum::<u64>()
            }))
    }
    pub(crate) fn attribution(&self) -> &'static str {
        if self.direct {
            "transmog.app.composer-replay"
        } else {
            "transmog.app.live-rules-replay"
        }
    }

    pub(crate) fn direct_headers(&self) -> Vec<crate::ComposerHeader> {
        if !self.direct {
            return Vec::new();
        }
        self.snapshot.response_heads[0]
            .head
            .headers
            .iter()
            .map(|field| crate::ComposerHeader {
                name: String::from_utf8_lossy(field.name()).into_owned(),
                value: if field.is_redacted() {
                    "[redacted]".into()
                } else {
                    inspector::printable(field.value())
                        .map_or_else(|| inspector::hex_text(field.value()), str::to_owned)
                },
            })
            .collect()
    }

    pub(crate) fn sent_request(&self) -> crate::ComposerSentRequest {
        if self.direct {
            crate::ComposerSentRequest {
                evidence: "reconstructed",
                request_boundary: "client-request",
                note: PREPARED_REQUEST_NOTE,
            }
        } else if self
            .snapshot
            .request_heads
            .iter()
            .any(|head| head.boundary == ExchangeBoundary::UpstreamRequest)
        {
            crate::ComposerSentRequest {
                evidence: "observed",
                request_boundary: "upstream-request",
                note: "Observed upstream request retained from this send, including applied live-rule changes.",
            }
        } else {
            crate::ComposerSentRequest {
                evidence: "observed",
                request_boundary: "client-request",
                note: "Observed client request retained from this send. No upstream request was observed.",
            }
        }
    }
    pub(crate) fn history_request(&self) -> Result<crate::ComposerHistoryRequest, AppError> {
        let request = self.submitted.clone().ok_or_else(|| {
            AppError::new(
                ErrorCategory::Unavailable,
                "This replay has no retained editable submitted request",
                false,
            )
        })?;
        let body_bytes = self
            .store
            .metadata(self.snapshot.exchange_id)
            .iter()
            .find(|body| body.boundary == "client-request")
            .map(|body| body.retained_bytes);
        let notices = if self.snapshot.request_heads.iter().any(|head| {
            head.head
                .headers
                .iter()
                .any(transmog_core::HeaderField::is_redacted)
        }) {
            vec!["Sensitive header values were redacted and omitted from this draft. Supply them again before sending if needed.".into()]
        } else {
            Vec::new()
        };
        Ok(crate::ComposerHistoryRequest {
            request,
            source: self.origin.clone(),
            body_bytes,
            notices,
        })
    }
    pub(crate) fn from_snapshot(
        snapshot: SessionSnapshot,
        store: BodyStore,
        origin: Option<crate::ComposerOrigin>,
        submitted: crate::ComposerRequest,
    ) -> Arc<Self> {
        Arc::new(Self {
            snapshot,
            store,
            origin,
            submitted: Some(submitted),
            direct: false,
            traffic: OnceLock::new(),
        })
    }
}

fn prepare_submitted(
    mut submitted: Option<crate::ComposerRequest>,
    exchange_id: ExchangeId,
    redact: bool,
) -> Option<crate::ComposerRequest> {
    if let Some(input) = &mut submitted {
        if redact {
            input.headers.retain(|field| {
                ![
                    "authorization",
                    "proxy-authorization",
                    "cookie",
                    "set-cookie",
                ]
                .iter()
                .any(|name| field.name.eq_ignore_ascii_case(name))
            });
        }
        if input.body_source.is_some() {
            input.body_source = Some(crate::ComposerBodySource::Captured {
                entry_id: format!("{:032x}", exchange_id.0),
            });
        }
    }
    submitted
}

fn replay_metadata(
    exchange_id: ExchangeId,
    request: &RequestHead,
    started_at: SystemTime,
) -> Arc<ExchangeMetadata> {
    Arc::new(ExchangeMetadata {
        exchange_id,
        downstream_connection_id: ConnectionId(0),
        downstream_stream_id: StreamId(0),
        client_addr: "127.0.0.1:0".parse().expect("loopback address"),
        listener_addr: "127.0.0.1:0".parse().expect("loopback address"),
        client_identity: ClientIdentity::LocalProcess {
            pid: std::process::id(),
            name: Some("Transmog Composer".into()),
        },
        ingress_version: request.source_version,
        client_body_length: None,
        original_target: OriginalTarget::new(request.target.clone()),
        started_at,
        websocket_requested: false,
    })
}

fn response_id(
    service: &transmog_session::ApplicationSessionService,
) -> Result<ExchangeId, AppError> {
    loop {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| {
            AppError::new(
                ErrorCategory::Internal,
                "Response identity could not be created",
                true,
            )
        })?;
        let id = ExchangeId(u128::from_le_bytes(bytes));
        if id.0 != 0 && service.catalog().get(id).is_none() {
            return Ok(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppConfig, Application, BodyRangeRequest, ComposerRequest};
    use std::sync::Mutex;
    use transmog_core::{
        HeaderBlock, HeaderField, HttpLegVersion, intercept::ExchangeCancellation,
    };
    use transmog_session::{
        BoxReplayFuture, ReplayExecutionError, ReplayExecutor, ValidatedReplayRequest,
    };

    struct FixtureExecutor(Mutex<ReplayResponse>);
    impl ReplayExecutor for FixtureExecutor {
        fn execute(
            &self,
            _: ValidatedReplayRequest,
            _: ExchangeCancellation,
        ) -> BoxReplayFuture<'_> {
            let response = self.0.lock().unwrap().clone();
            Box::pin(async move { Ok(response) })
        }
        fn execute_file(
            &self,
            _: ValidatedReplayRequest,
            _: std::fs::File,
            _: u64,
            _: ExchangeCancellation,
        ) -> BoxReplayFuture<'_> {
            Box::pin(async { Err(ReplayExecutionError::new("No fixture file body")) })
        }
    }
    fn input() -> ComposerRequest {
        ComposerRequest {
            method: "GET".into(),
            url: "https://example.test/binary.bin?query=full".into(),
            headers: Vec::new(),
            body: String::new(),
            body_source: None,
            source_entry_id: None,
            body_is_hex: false,
            acknowledge_non_idempotent: false,
            acknowledge_credentials: false,
        }
    }
    fn request(id: &str, offset: u64, length: usize) -> BodyRangeRequest {
        BodyRangeRequest {
            session_id: id.into(),
            boundary: "client-response".into(),
            offset: offset.to_string(),
            max_bytes: Some(length),
        }
    }

    #[test]
    fn observed_replay_request_evidence_selects_a_retained_boundary_after_local_response() {
        let app = Application::new(AppConfig::default()).unwrap();
        let submitted = input();
        let (request, _) =
            crate::composer::build_request(&submitted, crate::composer::ReplayScope::Desktop)
                .unwrap();
        let (response, _) = ComposerResponse::retain(
            ComposerResponse::prepare(&app.service).unwrap(),
            RequestHead {
                method: request.method,
                target: request.target,
                headers: request.headers,
                source_version: HttpLegVersion::Http1,
            },
            &ReplayResponse {
                source_version: HttpLegVersion::Http1,
                status: 403,
                headers: HeaderBlock::new(),
                body: Bytes::from_static(b"Handled locally"),
            },
            SystemTime::now(),
            false,
            None,
            transmog_core::performance::PerformanceRecorder::new(
                SystemTime::now(),
                std::time::Instant::now(),
            )
            .snapshot(),
            Arc::new(ResponseBytes(Bytes::new())),
            Some(submitted.clone()),
        )
        .unwrap();
        let mut snapshot = response.snapshot.clone();
        snapshot.request_number = 1;
        let local = crate::replay_context::freeze_exchange(
            snapshot.clone(),
            &response.store,
            None,
            submitted.clone(),
            false,
        )
        .unwrap();
        let evidence = local.sent_request();
        assert_eq!(evidence.evidence, "observed");
        assert_eq!(evidence.request_boundary, "client-request");
        assert!(evidence.note.contains("No upstream request was observed"));
        let detail = local.detail().unwrap();
        let inspected = detail
            .requests
            .iter()
            .find(|head| head.boundary == evidence.request_boundary)
            .expect("Local responses retain their observed client request for inspection");
        assert_eq!(inspected.method.as_deref(), Some("GET"));
        assert_eq!(inspected.target.as_deref(), Some(submitted.url.as_str()));

        let mut upstream = snapshot.request_heads[0].head.clone();
        upstream.target.path = "/rewritten".into();
        snapshot.request_heads.push(ObservedRequestHead {
            boundary: ExchangeBoundary::UpstreamRequest,
            head: upstream,
        });
        let forwarded = crate::replay_context::freeze_exchange(
            snapshot,
            &response.store,
            None,
            submitted,
            false,
        )
        .unwrap();
        let evidence = forwarded.sent_request();
        assert_eq!(evidence.evidence, "observed");
        assert_eq!(evidence.request_boundary, "upstream-request");
        assert!(!evidence.note.contains("No upstream request was observed"));
        let detail = forwarded.detail().unwrap();
        assert!(
            detail
                .requests
                .iter()
                .find(|head| head.boundary == evidence.request_boundary)
                .unwrap()
                .target
                .as_deref()
                .unwrap()
                .contains("/rewritten")
        );
    }

    #[tokio::test]
    async fn large_response_headers_survive_send_and_history_with_redaction() {
        let text = "a".repeat(65536) + "end";
        let binary = vec![0xff; 65537];
        let executor = FixtureExecutor(Mutex::new(ReplayResponse {
            source_version: HttpLegVersion::Http2,
            status: 200,
            body: Bytes::new(),
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("X-Test", text.clone()).unwrap(),
                HeaderField::try_new("X-Test", binary.clone()).unwrap(),
                HeaderField::try_new("Set-Cookie", "secret=value").unwrap(),
            ]),
        }));
        let app = Application::new(AppConfig {
            replay_executor: Some(Arc::new(executor)),
            ..AppConfig::default()
        })
        .unwrap();
        let mut preferences = app.product_state();
        preferences.privacy.redact_sensitive_headers = true;
        app.save_product_state(preferences).unwrap();
        let sent = app.execute_composer(input()).await.unwrap();
        assert_eq!(sent.headers[0].value, text);
        assert_eq!(sent.headers[1].value, "ff ".repeat(binary.len()).trim_end());
        assert_eq!(sent.headers[2].value, "[redacted]");
        assert_eq!(
            app.composer_history_result(sent.id).unwrap().headers,
            sent.headers
        );
    }

    #[tokio::test]
    async fn shared_inspection_retains_full_binary_bytes_without_traffic_and_leases_survive_replacement()
     {
        let bytes = (0..300_019)
            .map(|index| u8::try_from(index % 256).unwrap())
            .collect::<Vec<_>>();
        let executor = Arc::new(FixtureExecutor(Mutex::new(ReplayResponse {
            source_version: HttpLegVersion::Http2,
            status: 200,
            body: Bytes::from(bytes.clone()),
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("Content-Type", "application/octet-stream").unwrap(),
                HeaderField::try_new("X-Duplicate", "one").unwrap(),
                HeaderField::try_new("X-Duplicate", "two").unwrap(),
                HeaderField::try_new("Set-Cookie", "private=value").unwrap(),
            ]),
        })));
        let app = Application::new(AppConfig {
            replay_executor: Some(executor.clone()),
            ..AppConfig::default()
        })
        .unwrap();
        assert!(app.body_store().is_none());
        let mut preferences = app.product_state();
        preferences.privacy.redact_sensitive_headers = true;
        app.save_product_state(preferences).unwrap();
        let result = app.execute_composer(input()).await.unwrap();
        assert!(
            result.truncated,
            "The legacy inline preview should be bounded"
        );
        let id = &result.detail.id;
        assert_eq!(result.detail.responses[0].protocol, "HTTP/2");
        assert_eq!(
            result
                .detail
                .stored_bodies
                .iter()
                .find(|body| body.boundary == "client-response")
                .unwrap()
                .retained_bytes,
            bytes.len() as u64
        );
        assert_eq!(
            app.query_sessions(crate::SessionQueryInput::default())
                .unwrap()
                .sessions,
            [] as [crate::SessionSummary; 0]
        );
        assert_eq!(
            app.copy_message_url(id, "client-response").unwrap(),
            input().url
        );
        let headers = app.copy_message_headers(id, "client-response").unwrap();
        assert!(headers.contains("X-Duplicate: one\r\nX-Duplicate: two"));
        assert!(headers.contains("Set-Cookie: [redacted]"));
        assert!(!headers.contains("private=value"));
        let page = app
            .inspect_headers(id, "client-response", 0, false)
            .unwrap();
        assert_eq!(page.headers[2].name, "X-Duplicate");
        assert_eq!(
            app.converter_header_value(id, "client-response", 2)
                .unwrap(),
            "two"
        );
        assert!(
            app.copy_header_field(id, "client-response", 3)
                .unwrap()
                .value
                .is_none()
        );
        assert!(
            app.converter_header_input(id, "client-response", 3)
                .is_err()
        );
        let page = app.read_body_range(request(id, 300_010, 9)).await.unwrap();
        assert_eq!(page.total_bytes, bytes.len() as u64);
        assert_eq!(page.bytes, bytes[300_010..]);
        let leased = app.prepare_response_file(id, "client-response").unwrap();
        assert_eq!(leased.suggested_name(), "binary.bin");
        executor.0.lock().unwrap().body = Bytes::from_static(b"replacement");
        let replacement = app.execute_composer(input()).await.unwrap();
        assert_ne!(id, &replacement.detail.id);
        assert!(app.session_detail(id).is_ok());
        assert_eq!(
            app.read_body_range(request(id, 0, 1)).await.unwrap().bytes,
            bytes[..1]
        );
        // Memory pressure can remove the history entry while a reader still
        // owns the selected response. The URL must come from that same selection.
        let (captured, _) = app
            .with_session_snapshot(id, |snapshot| {
                assert!(app.composer.sample_history(u64::MAX, 1));
                assert!(app.composer.response(id).is_none());
                app.captured_request_from_snapshot(snapshot, id, "client-request", false)
            })
            .unwrap();
        assert_eq!(captured.url, input().url);
        drop(app);
        let root = tempfile::tempdir().unwrap();
        let saved = leased.save_to(root.path().join("saved.bin")).await.unwrap();
        assert_eq!(saved.bytes, bytes.len() as u64);
        assert_eq!(std::fs::read(root.path().join("saved.bin")).unwrap(), bytes);
    }

    #[tokio::test]
    async fn desktop_composer_results_are_independently_selectable_in_the_sending_window() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(FixtureExecutor(Mutex::new(ReplayResponse {
            source_version: HttpLegVersion::Http2,
            status: 201,
            body: Bytes::from_static(b"first"),
            headers: HeaderBlock::default(),
        })));
        let app = Application::new(AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                root.path().join("main"),
            )),
            replay_executor: Some(executor.clone()),
            ..AppConfig::default()
        })
        .unwrap();
        let viewer = app
            .create_inspection_session(root.path().join("viewer"))
            .unwrap();
        let first = viewer
            .execute_composer_in_traffic(input(), None)
            .await
            .unwrap();
        executor.0.lock().unwrap().body = Bytes::from_static(b"second");
        let second = viewer
            .execute_composer_in_traffic(input(), None)
            .await
            .unwrap();
        assert_ne!(first.detail.id, second.detail.id);
        let first_traffic = first.traffic_entry_id.unwrap();
        let second_traffic = second.traffic_entry_id.unwrap();
        assert_ne!(first.detail.id, first_traffic);
        assert_ne!(first_traffic, second_traffic);
        assert_eq!(
            viewer
                .session_detail(&first_traffic)
                .unwrap()
                .request_number,
            "1"
        );
        assert_eq!(
            app.query_sessions(crate::SessionQueryInput::default())
                .unwrap()
                .sessions,
            [] as [crate::SessionSummary; 0]
        );
        assert!(
            viewer
                .query_traffic_view(&crate::SessionQueryInput {
                    focus_id: Some(second_traffic.clone()),
                    ..Default::default()
                })
                .is_ok()
        );
        let detail = viewer.session_detail(&second_traffic).unwrap();
        assert_eq!(detail.requests[0].target, Some(input().url));
        let rows = viewer
            .session_summaries(std::slice::from_ref(&second_traffic))
            .unwrap();
        assert_eq!(rows[0].protocol, "Unavailable");
        let command = viewer
            .request_command(&second_traffic, crate::RequestCommandFormat::Curl)
            .unwrap();
        assert!(command.text.contains("--http1.1"));
        assert!(
            command
                .notices
                .iter()
                .any(|notice| notice == crate::request_actions::UNKNOWN_PROTOCOL_NOTICE)
        );
        assert!(
            detail
                .route_selection
                .unwrap()
                .starts_with("composer-direct:")
        );
        let body = viewer
            .read_body_range(request(&second_traffic, 0, 6))
            .await
            .unwrap();
        assert_eq!(body.bytes, b"second");
        assert_prepared_inspection(&viewer, &first_traffic, &second_traffic).await;
        let removed = viewer
            .remove_traffic_entries(std::slice::from_ref(&second_traffic), false)
            .await
            .unwrap();
        assert_eq!(removed, std::slice::from_ref(&second_traffic));
        assert_eq!(
            viewer.composer_history_result(second.id).unwrap().detail.id,
            second.detail.id
        );
        viewer.remove_traffic_entries(&removed, true).await.unwrap();
        assert_eq!(
            viewer
                .session_detail(&second_traffic)
                .unwrap()
                .request_number,
            "2"
        );
    }

    #[tokio::test]
    async fn desktop_composer_traffic_obeys_body_retention_without_changing_history() {
        let root = tempfile::tempdir().unwrap();
        let app = Application::new(AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                root.path().join("bodies"),
            )),
            replay_executor: Some(Arc::new(FixtureExecutor(Mutex::new(ReplayResponse {
                source_version: HttpLegVersion::Http2,
                status: 201,
                body: Bytes::from_static(b"response bytes"),
                headers: HeaderBlock::default(),
            })))),
            ..AppConfig::default()
        })
        .unwrap();
        let mut input = input();
        input.body = "request bytes".into();
        let mut preferences = app.product_state();
        preferences.privacy.retain_request_bodies = false;
        preferences.privacy.retain_response_bodies = false;
        app.save_product_state(preferences.clone()).unwrap();
        let result = app
            .execute_composer_in_traffic(input.clone(), None)
            .await
            .unwrap();
        let detail = app
            .session_detail(result.traffic_entry_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(detail.stored_bodies.len(), 2);
        assert!(detail.stored_bodies.iter().all(|body| {
            body.retained_bytes == 0 && body.availability == crate::BodyAvailability::Disabled
        }));
        assert!(
            app.prepare_response_file(&detail.id, "client-response")
                .is_err()
        );
        assert!(
            app.prepare_response_file(&result.detail.id, "client-response")
                .is_ok()
        );
        assert!(app.prepare_request_file(&result.detail.id).is_ok());

        app.checkpoint_workspace_traffic(root.path()).await.unwrap();
        assert_prepared_export(&app, root.path(), Application::WORKSPACE_TRAFFIC_CHECKPOINT).await;
        assert!(app.prepare_workspace_live_capture().has_traffic());
        let close_capture = app
            .save_workspace_live_capture(root.path().join("saved-on-close.tmcap"))
            .await
            .unwrap();
        assert_eq!(close_capture.entries, 1);
        assert_prepared_export(&app, root.path(), "saved-on-close.tmcap").await;
        assert_live_source_scopes(&app, &detail.id);
        assert_prepared_case(&app, root.path()).await;
        for (file, format) in [
            ("composer.har", crate::TraceSaveFormat::Har),
            ("composer.saz", crate::TraceSaveFormat::SazExtended),
        ] {
            app.save_traffic_trace(
                root.path().join(file),
                crate::TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert_prepared_export(&app, root.path(), file).await;
        }

        preferences.privacy.retain_request_bodies = true;
        app.save_product_state(preferences).unwrap();
        app.body_store().unwrap().set_request_body_limit(Some(3));
        let result = app
            .execute_composer_in_traffic(input.clone(), None)
            .await
            .unwrap();
        let detail = app
            .session_detail(result.traffic_entry_id.as_deref().unwrap())
            .unwrap();
        let request = detail
            .stored_bodies
            .iter()
            .find(|body| body.boundary == "client-request")
            .unwrap();
        assert_eq!(request.retained_bytes, 3);
        assert_eq!(request.observed_bytes, 13);
        assert_eq!(request.wire_body_bytes, None);
        assert_eq!(request.availability, crate::BodyAvailability::Truncated);
        assert!(app.prepare_request_file(&detail.id).is_err());

        app.body_store().unwrap().set_request_body_limit(None);
        let result = app.execute_composer_in_traffic(input, None).await.unwrap();
        let traffic_id = result.traffic_entry_id.unwrap();
        assert_eq!(
            app.prepare_request_file(&traffic_id).unwrap().byte_length(),
            Some(13)
        );
    }

    async fn assert_prepared_inspection(app: &Application, first: &str, second: &str) {
        use crate::comparison::{ComparisonOptions, ComparisonRequest, ComparisonSubject};
        let subject = |id: &str| ComparisonSubject::Exchange {
            id: id.into(),
            request_boundary: "client-request".into(),
            response_boundary: "client-response".into(),
        };
        let comparison = app
            .compare_evidence(
                ComparisonRequest {
                    operation_id: "composer-traffic-comparison".into(),
                    left: subject(first),
                    right: subject(second),
                    options: ComparisonOptions::default(),
                },
                [None, None],
            )
            .await
            .unwrap();
        assert!(
            comparison
                .left
                .notes
                .iter()
                .any(|note| note == PREPARED_REQUEST_NOTE)
        );
        let auth = app
            .inspect_auth(crate::auth::AuthRequest {
                interpretation: "auto".into(),
                slot: "request-auth".into(),
                generation: "1".into(),
                page_id: app.visualizer_page(),
                session_id: first.into(),
                boundary: "client-request".into(),
                scan_body: false,
            })
            .await
            .unwrap();
        let related = app.related_auth(&auth.handle).unwrap();
        assert!(
            related
                .detail
                .contains("Composer retained the prepared request")
        );
        assert_eq!(related.searched, 0);
    }

    fn assert_live_source_scopes(app: &Application, id: &str) {
        use crate::comparison::ComparisonScope;
        let marked = app
            .add_trace_marker(id, "request", "Review Composer request".into())
            .unwrap();
        for scope in [
            ComparisonScope::Source {
                trace_id: Some("live".into()),
            },
            ComparisonScope::Selected {
                ids: vec![id.into()],
            },
        ] {
            let review = app.review_traffic_export(Some(scope)).unwrap();
            assert_eq!(review.entries, 1);
            assert_eq!(review.incident_markers, 1);
        }
        assert_eq!(app.incident_intake("live").unwrap().entries, 1);
        let result = app
            .query_sessions(crate::SessionQueryInput {
                incident_window: Some(crate::incidents::IncidentWindow {
                    trace_id: "live".into(),
                    marker_id: marked.markers[0].id.clone(),
                    before_seconds: 1,
                    after_seconds: 1,
                    relevant_hosts_only: false,
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(result.sessions[0].id, id);
    }

    async fn assert_prepared_case(app: &Application, root: &std::path::Path) {
        let canceled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let case = app
            .prepare_investigation(
                &crate::CaseExportRequest {
                    rules: crate::RuleExportRequest {
                        id: "composer-case".into(),
                        revision: "1".into(),
                        title: "Composer evidence".into(),
                        rule_ids: vec![],
                        selections: vec![],
                    },
                    evidence_review_id: Some(app.review_traffic_export(None).unwrap().id),
                    derived_plaintext: true,
                    notes: vec![],
                    comparison_ids: vec![],
                },
                root,
                &canceled,
            )
            .unwrap();
        let viewer = app
            .create_inspection_session(root.join("case-viewer"))
            .unwrap();
        let sources = &case.manifest().sources;
        assert_eq!(sources.len(), 1);
        assert_eq!(case.manifest().markers.len(), 1);
        let opened = viewer
            .open_investigation_evidence(&case, &sources[0].id, None, canceled)
            .await
            .unwrap();
        assert_eq!(opened.links.len(), 1);
        let detail = viewer.session_detail(&opened.links[0].exchange_id).unwrap();
        assert_eq!(detail.requests[0].protocol, "Unavailable");
        assert!(
            detail
                .stored_bodies
                .iter()
                .filter(|body| body.boundary == "client-request")
                .all(|body| body.wire_body_bytes.is_none())
        );
        assert!(
            detail
                .route_selection
                .unwrap()
                .starts_with("composer-direct:")
        );
    }

    async fn assert_prepared_export(app: &Application, root: &std::path::Path, file: &str) {
        let workspace = app
            .create_inspection_session(root.join(format!("{file}-viewer")))
            .unwrap();
        workspace
            .import_trace(
                crate::TraceImportRequest {
                    operation_id: "restore-composer-traffic".into(),
                    path: root.join(file),
                    password: None,
                    max_file_bytes: u64::MAX,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        let rows = workspace
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions;
        assert_eq!(rows.len(), 1);
        assert!(!workspace.prepare_workspace_live_capture().has_traffic());
        let id = ExchangeId(inspector::parse_session_id(&rows[0].id).unwrap());
        assert!(
            !workspace
                .service
                .catalog()
                .get(id)
                .unwrap()
                .is_current_run()
        );
        let detail = workspace.session_detail(&rows[0].id).unwrap();
        assert!(
            detail
                .route_selection
                .unwrap()
                .starts_with("composer-direct:")
        );
        assert_eq!(detail.requests[0].protocol, "Unavailable");
        assert!(
            detail
                .performance
                .protocols
                .iter()
                .all(|head| head.boundary != "client-request")
        );
        assert!(
            detail
                .stored_bodies
                .iter()
                .all(|body| body.retained_bytes == 0)
        );
    }

    #[tokio::test]
    async fn encoded_composer_response_uses_shared_decoding_and_saves_original_decoded_content() {
        use crate::{BodyInspectionRequest, BodyRepresentation};
        let original=serde_json::to_vec(&serde_json::json!({"received":"complete response","data":(0_u64..10000).map(|index|format!("{:016x}",index.wrapping_mul(0x9e37_79b9_7f4a_7c15))).collect::<Vec<_>>()})).unwrap();
        let encoded = inspector::encode_content(&["gzip".into()], original.clone())
            .await
            .unwrap();
        let app = Application::new(AppConfig {
            replay_executor: Some(Arc::new(FixtureExecutor(Mutex::new(ReplayResponse {
                source_version: HttpLegVersion::Http1,
                status: 200,
                body: Bytes::from(encoded.clone()),
                headers: HeaderBlock::from_fields(vec![
                    HeaderField::try_new("Content-Type", "application/json").unwrap(),
                    HeaderField::try_new("Content-Encoding", "gzip").unwrap(),
                ]),
            })))),
            ..AppConfig::default()
        })
        .unwrap();
        let result = app.execute_composer(input()).await.unwrap();
        let id = result.detail.id;
        let complete = app
            .complete_body_context(&id, "client-response")
            .await
            .unwrap();
        assert_eq!(complete.bytes, original);
        assert_eq!(complete.text_encoding.as_deref(), Some("utf-8"));
        let view = app
            .inspect_body(BodyInspectionRequest {
                session_id: id.clone(),
                boundary: "client-response".into(),
                representation: BodyRepresentation::Auto,
                decode_content: true,
                offset: 0,
                max_bytes: Some(262_144),
            })
            .await
            .unwrap();
        assert_eq!(view.representation, "formatted-json");
        assert!(view.decoded);
        assert!(view.display.contains("complete response"));
        assert_eq!(view.metadata.content_codings, ["gzip"]);
        let raw = app
            .read_body_range(request(&id, 0, encoded.len()))
            .await
            .unwrap();
        assert_eq!(raw.total_bytes, encoded.len() as u64);
        let root = tempfile::tempdir().unwrap();
        app.prepare_response_file(&id, "client-response")
            .unwrap()
            .save_to(root.path().join("decoded.json"))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("decoded.json")).unwrap(),
            original
        );
    }
}
