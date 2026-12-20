use std::sync::Mutex as StdMutex;

use tokio::{io::AsyncWriteExt, sync::oneshot};
use transmog_core::{
    intercept::{
        BodyHookError, BodyPlan, BoxBodyFuture, BoxHookFuture, BufferedBody, BufferedBodyHandler,
        BufferedHead, ExchangeInterceptor, HookInitError, RequestBodyAction, RequestBodyEvent,
        RequestHeadAction, RequestHeadEvent,
    },
    route::BoxRouteFuture,
};
use transmog_tls::SystemTrustSource;

use super::*;

#[derive(Clone, Copy)]
struct MessageHook {
    status: u16,
    fail: bool,
    pass: bool,
}

impl InterceptorFactory for MessageHook {
    fn create(
        &self,
        _: &ExchangeMetadata,
    ) -> Result<Arc<dyn ExchangeInterceptor>, transmog_core::intercept::HookInitError> {
        Ok(Arc::new(*self))
    }
}
impl ExchangeInterceptor for MessageHook {
    fn on_response_body(
        &self,
        _: transmog_core::intercept::ResponseBodyEvent,
    ) -> transmog_core::intercept::BoxHookFuture<'_, transmog_core::intercept::ResponseBodyAction>
    {
        let handler = *self;
        Box::pin(async move {
            transmog_core::intercept::ResponseBodyAction::decoded(
                transmog_core::intercept::BodyPlan::Buffer {
                    limit: NonZeroUsize::new(64).unwrap(),
                    handler: Box::new(handler),
                },
            )
        })
    }
}
impl BufferedBodyHandler for MessageHook {
    fn edits_head(&self) -> bool {
        true
    }
    fn on_body(
        &mut self,
        body: transmog_core::intercept::BufferedBody,
    ) -> BoxBodyFuture<'_, Result<transmog_core::intercept::BufferedBody, BodyHookError>> {
        Box::pin(async move {
            assert_eq!(body.data(), b"complete".as_slice());
            if self.fail {
                return Err(BodyHookError::Failed("test failure".into()));
            }
            if self.pass {
                return Ok(body);
            }
            let Some(BufferedHead::Response(mut head)) = body.head().cloned() else {
                panic!("missing head")
            };
            head.status = self.status;
            head.headers
                .push(HeaderField::try_new("x-body-checked", "yes").unwrap());
            Ok(transmog_core::intercept::BufferedBody::try_new(
                64,
                Bytes::from_static(b"edited"),
                None,
            )
            .unwrap()
            .with_head(BufferedHead::Response(head)))
        })
    }
}

#[tokio::test]
async fn complete_message_hooks_finish_before_headers_are_committed() {
    for (status, fail, pass) in [
        (201, false, false),
        (204, false, false),
        (205, false, false),
        (201, true, false),
        (200, false, true),
    ] {
        let proxy = ProxyServer::bind(
            ProxyConfig::default(),
            ProxyCa::generate("Message test", 1).unwrap(),
            Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).unwrap()),
            Arc::new(MessageHook { status, fail, pass }),
        )
        .await
        .unwrap();
        let request = fixture_request();
        let session = fixture_session(&proxy);
        let mut chain = proxy
            .state
            .hooks
            .create_exchange(ExchangeMetadata::from_session(
                &session,
                request.target.clone(),
            ))
            .unwrap();
        chain
            .context()
            .extensions()
            .insert(ClientRequestMethod(Method::GET));
        chain.request_head(request.clone()).await.unwrap();
        let mut head = ResponseHead {
            status: 200,
            headers: HeaderBlock::new(),
            source_version: HttpLegVersion::Http1,
        };
        let (sender, mut source) = BodyStream::channel(NonZeroUsize::new(2).unwrap());
        sender
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"com"))))
            .await
            .unwrap();
        let mut preparation = Box::pin(proxy.state.prepare_streaming_response_pipeline(
            &chain,
            &request,
            &mut head,
            false,
            HttpLegVersion::Http1,
            &mut source,
        ));
        assert!(
            timeout(Duration::from_millis(20), &mut preparation)
                .await
                .is_err(),
            "headers must wait for the complete source"
        );
        sender
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"plete"))))
            .await
            .unwrap();
        drop(sender);
        let result = preparation.await;
        if fail {
            assert!(result.is_err());
            assert_eq!(head.status, 200);
            assert_eq!(head.headers.values("x-body-checked").count(), 0);
        } else {
            let mut pipeline = result.unwrap();
            assert_eq!(head.status, status);
            if !pass {
                assert_eq!(
                    head.headers.values("x-body-checked").next().unwrap(),
                    b"yes"
                );
            }
            assert!(pipeline.has_buffered_output());
            let frames = pipeline.finish().await.unwrap();
            if matches!(status, 204 | 205) {
                assert_eq!(frames, [] as [BodyFrame; 0]);
                assert_eq!(
                    head.headers.values("content-length").next(),
                    (status == 205).then_some(b"0".as_slice())
                );
            } else if pass {
                assert_eq!(
                    frames,
                    vec![BodyFrame::Data(Bytes::from_static(b"complete"))]
                );
                assert_eq!(head.headers.values("content-length").next().unwrap(), b"8");
            } else {
                assert_eq!(frames, vec![BodyFrame::Data(Bytes::from_static(b"edited"))]);
                assert_eq!(head.headers.values("content-length").next().unwrap(), b"6");
            }
        }
    }
}

#[derive(Clone)]
struct AuthorRequestBody {
    phases: Arc<StdMutex<Vec<&'static str>>>,
}

impl InterceptorFactory for AuthorRequestBody {
    fn create(&self, _: &ExchangeMetadata) -> Result<Arc<dyn ExchangeInterceptor>, HookInitError> {
        Ok(Arc::new(self.clone()))
    }
}

impl ExchangeInterceptor for AuthorRequestBody {
    fn on_request_head(&self, event: RequestHeadEvent) -> BoxHookFuture<'_, RequestHeadAction> {
        Box::pin(async move {
            self.phases.lock().unwrap().push("request-head");
            let mut head = event.head;
            head.target.path = "/head-edited".into();
            RequestHeadAction::Replace(head)
        })
    }

    fn on_request_body(&self, _: RequestBodyEvent) -> BoxHookFuture<'_, RequestBodyAction> {
        Box::pin(async move {
            self.phases.lock().unwrap().push("body-plan");
            RequestBodyAction::decoded_if_supported(BodyPlan::Buffer {
                limit: NonZeroUsize::new(64).unwrap(),
                handler: Box::new(self.clone()),
            })
        })
    }
}

impl BufferedBodyHandler for AuthorRequestBody {
    fn edits_head(&self) -> bool {
        true
    }

    fn edits_request_line(&self) -> bool {
        true
    }

    fn skip_on_overflow(&self) -> bool {
        true
    }

    fn on_body(
        &mut self,
        body: BufferedBody,
    ) -> BoxBodyFuture<'_, Result<BufferedBody, BodyHookError>> {
        Box::pin(async move {
            self.phases.lock().unwrap().push("body-edit");
            assert!(body.data().is_empty());
            let Some(BufferedHead::Request(mut head)) = body.head().cloned() else {
                panic!("missing buffered request head");
            };
            head.target.path = "/message-edited".into();
            let edited = BufferedBody::try_new(64, Bytes::from_static(b"edited"), None)?;
            Ok(edited.with_head(BufferedHead::Request(head)))
        })
    }
}

struct MessageRouteSelector {
    inner: PolicyRouteSelector,
    phases: Arc<StdMutex<Vec<&'static str>>>,
}

impl RouteSelector for MessageRouteSelector {
    fn select(&self, input: RouteInput) -> BoxRouteFuture<'_> {
        assert_eq!(input.original_target.as_target().path, "/edit");
        assert_eq!(input.effective_request.target.path, "/head-edited");
        self.phases.lock().unwrap().push("route");
        self.inner.select(input)
    }
}

#[tokio::test]
async fn http1_get_and_head_forward_complete_message_edits_after_route_selection() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let origin_task = tokio::spawn(async move {
        for expected in [Method::GET, Method::HEAD] {
            let (stream, _) = origin.accept().await.unwrap();
            let service = service_fn(move |request: Request<Incoming>| {
                let expected = expected.clone();
                async move {
                    assert_eq!(*request.method(), expected);
                    assert_eq!(request.uri().path(), "/message-edited");
                    assert_eq!(request.headers()[http::header::CONTENT_LENGTH], "6");
                    let body = request.into_body().collect().await.unwrap().to_bytes();
                    assert_eq!(&body[..], b"edited");
                    let response = Response::builder()
                        .status(StatusCode::NO_CONTENT)
                        .header(http::header::CONNECTION, "close")
                        .body(http_body_util::Empty::<Bytes>::new())
                        .unwrap();
                    Ok::<_, Infallible>(response)
                }
            });
            hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
                .unwrap();
        }
    });
    let config = ProxyConfig {
        route_policy: RoutePolicy::Http1Only,
        ..ProxyConfig::default()
    };
    let phases = Arc::new(StdMutex::new(Vec::new()));
    let hooks = InterceptorChainFactory::new(
        vec![InterceptorRegistration::new(
            "request-message-edit",
            Arc::new(AuthorRequestBody {
                phases: phases.clone(),
            }),
            InterceptorRequirement::Required,
        )],
        config.limits.hooks,
    );
    let certificates = Arc::new(
        CachedMitmCertificateResolver::new(
            ProxyCa::generate("Request body test", 1).unwrap(),
            config.limits.leaf_cache_capacity,
            config.limits.leaf_validity_days,
        )
        .unwrap(),
    );
    let selector = MessageRouteSelector {
        inner: PolicyRouteSelector::new(
            Arc::new(OriginalDestinationOnly),
            RoutePolicy::Http1Only,
            1,
            "system-trust-v1",
            "direct",
            "message-route-test",
        ),
        phases: phases.clone(),
    };
    let proxy = ProxyServer::bind_with_components(
        config,
        Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).unwrap()),
        ProxyComponents::new(hooks, certificates).with_route_selector(Arc::new(selector)),
    )
    .await
    .unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let proxy_task = tokio::spawn(proxy.serve(async move {
        let _ = shutdown_rx.await;
    }));

    for method in ["GET", "HEAD"] {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client
            .write_all(
                format!(
                    "{method} http://{origin_addr}/edit HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        timeout(Duration::from_secs(3), client.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with(b"HTTP/1.1 204"));
    }

    shutdown_tx.send(()).unwrap();
    proxy_task.await.unwrap().unwrap();
    origin_task.await.unwrap();
    assert_eq!(
        phases.lock().unwrap().as_slice(),
        ["request-head", "route", "body-plan", "body-edit"].repeat(2)
    );
}

#[test]
fn known_encoded_length_respects_status_method_and_trailers() {
    for destination in [
        HttpLegVersion::Http1,
        HttpLegVersion::Http2,
        HttpLegVersion::Http3,
    ] {
        for (method, status, trailers, expected) in [
            ("GET", 200, false, Some("7")),
            (
                "GET",
                200,
                true,
                if destination == HttpLegVersion::Http1 {
                    None
                } else {
                    Some("7")
                },
            ),
            ("HEAD", 200, false, Some("123")),
            ("head", 200, false, Some("123")),
            ("GET", 304, false, Some("123")),
            ("GET", 204, false, None),
            ("GET", 205, false, Some("0")),
            ("HEAD", 205, false, Some("0")),
            ("GET", 103, false, None),
            ("CONNECT", 200, false, None),
            ("connect", 200, false, None),
        ] {
            let mut head = ResponseHead {
                status,
                headers: HeaderBlock::new(),
                source_version: destination,
            };
            head.headers
                .push(HeaderField::try_new("content-length", "123").unwrap());
            let mut frames = vec![BodyFrame::Data(Bytes::from_static(b"encoded"))];
            if trailers {
                frames.push(BodyFrame::Trailers(HeaderBlock::new()));
            }
            finalize_response_length(&mut head, &frames, method, destination);
            assert_eq!(
                head.headers.values("content-length").next(),
                expected.map(str::as_bytes)
            );
        }
        let mut head = ResponseHead {
            status: 200,
            headers: HeaderBlock::new(),
            source_version: destination,
        };
        finalize_response_length(&mut head, &[], "GET", destination);
        assert_eq!(head.headers.values("content-length").next().unwrap(), b"0");
    }
}

#[derive(Clone, Copy)]
struct PrefixHook {
    deferred: bool,
    status: u16,
}
impl InterceptorFactory for PrefixHook {
    fn create(
        &self,
        _: &ExchangeMetadata,
    ) -> Result<Arc<dyn ExchangeInterceptor>, transmog_core::intercept::HookInitError> {
        Ok(Arc::new(*self))
    }
}
impl ExchangeInterceptor for PrefixHook {
    fn on_response_body(
        &self,
        _: transmog_core::intercept::ResponseBodyEvent,
    ) -> transmog_core::intercept::BoxHookFuture<'_, transmog_core::intercept::ResponseBodyAction>
    {
        let filter = PrefixFilter {
            deferred: self.deferred,
            status: self.status,
            pending: Vec::new(),
            head: None,
            edit: None,
        };
        Box::pin(async move {
            transmog_core::intercept::ResponseBodyAction::decoded(
                transmog_core::intercept::BodyPlan::Transform(Box::new(filter)),
            )
        })
    }
}
struct PrefixFilter {
    deferred: bool,
    status: u16,
    pending: Vec<u8>,
    head: Option<BufferedHead>,
    edit: Option<BufferedHead>,
}
impl transmog_core::intercept::BodyFilter for PrefixFilter {
    fn head_pending(&self) -> bool {
        self.deferred
    }
    fn set_head(&mut self, head: Option<BufferedHead>) {
        self.head = head;
    }
    fn take_head_edit(&mut self) -> Option<BufferedHead> {
        self.edit.take()
    }
    fn on_frame(
        &mut self,
        frame: BodyFrame,
    ) -> BoxBodyFuture<'_, Result<Vec<BodyFrame>, BodyHookError>> {
        Box::pin(async move {
            let BodyFrame::Data(bytes) = frame else {
                return Ok(vec![frame]);
            };
            self.pending.extend_from_slice(&bytes);
            if self.deferred {
                if self.pending.len() < 4 {
                    return Ok(Vec::new());
                }
                self.deferred = false;
                let Some(BufferedHead::Response(mut head)) = self.head.clone() else {
                    panic!("missing head")
                };
                head.status = self.status;
                head.headers
                    .push(HeaderField::try_new("x-prefix", "checked").unwrap());
                self.edit = Some(BufferedHead::Response(head));
            }
            Ok(vec![BodyFrame::Data(Bytes::from(std::mem::take(
                &mut self.pending,
            )))])
        })
    }
    fn finish(&mut self) -> BoxBodyFuture<'_, Result<Vec<BodyFrame>, BodyHookError>> {
        let forbidden = !self.deferred && matches!(self.status, 204 | 205 | 304);
        Box::pin(async move {
            if forbidden {
                return Err(BodyHookError::Failed(
                    "discarded body reached EOF callback".into(),
                ));
            }
            Ok(Vec::new())
        })
    }
}

async fn prefix_fixture(
    deferred: bool,
    status: u16,
    wait: Duration,
) -> (ProxyServer, ExchangeChain, RequestHead, ResponseHead) {
    let mut config = ProxyConfig::default();
    config.limits.body_idle_timeout = wait;
    let proxy = ProxyServer::bind(
        config,
        ProxyCa::generate("Prefix test", 1).unwrap(),
        Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).unwrap()),
        Arc::new(PrefixHook { deferred, status }),
    )
    .await
    .unwrap();
    let request = fixture_request();
    let session = fixture_session(&proxy);
    let mut chain = proxy
        .state
        .hooks
        .create_exchange(ExchangeMetadata::from_session(
            &session,
            request.target.clone(),
        ))
        .unwrap();
    chain
        .context()
        .extensions()
        .insert(ClientRequestMethod(Method::GET));
    chain.request_head(request.clone()).await.unwrap();
    let mut head = ResponseHead {
        status: 200,
        headers: HeaderBlock::new(),
        source_version: HttpLegVersion::Http1,
    };
    head.headers
        .push(HeaderField::try_new("content-length", "100").unwrap());
    (proxy, chain, request, head)
}

#[tokio::test]
async fn streaming_headers_are_prompt_and_deferred_inspection_releases_before_eof() {
    for deferred in [false, true] {
        let (proxy, chain, request, mut head) =
            prefix_fixture(deferred, 200, Duration::from_secs(2)).await;
        let (sender, mut source) = BodyStream::channel(NonZeroUsize::new(2).unwrap());
        let mut preparation = Box::pin(proxy.state.prepare_streaming_response_pipeline(
            &chain,
            &request,
            &mut head,
            false,
            HttpLegVersion::Http1,
            &mut source,
        ));
        if deferred {
            sender
                .send(Ok(BodyFrame::Data(Bytes::from_static(b"ab"))))
                .await
                .unwrap();
            assert!(
                timeout(Duration::from_millis(20), &mut preparation)
                    .await
                    .is_err()
            );
            sender
                .send(Ok(BodyFrame::Data(Bytes::from_static(b"cd"))))
                .await
                .unwrap();
        }
        let mut pipeline = timeout(Duration::from_secs(1), preparation)
            .await
            .expect("headers must not wait for origin EOF")
            .unwrap();
        assert!(head.headers.values("content-length").next().is_none());
        if deferred {
            assert_eq!(head.headers.values("x-prefix").next().unwrap(), b"checked");
            let (frames, input, trailers) = pipeline.take_initial_output();
            assert_eq!(frames, vec![BodyFrame::Data(Bytes::from_static(b"abcd"))]);
            assert_eq!(input, 4);
            assert!(!trailers);
        }
        sender
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"later"))))
            .await
            .unwrap();
        assert_eq!(
            pipeline
                .process(source.recv().await.unwrap().unwrap())
                .await
                .unwrap(),
            vec![BodyFrame::Data(Bytes::from_static(b"later"))]
        );
    }
}

#[tokio::test]
async fn deferred_status_can_discard_the_unfinished_source_and_waits_are_bounded() {
    for (status, length) in [(204, None), (205, Some(b"0".as_slice()))] {
        let (proxy, chain, request, mut head) =
            prefix_fixture(true, status, Duration::from_secs(1)).await;
        let (sender, mut source) = BodyStream::channel(NonZeroUsize::MIN);
        sender
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"abcd"))))
            .await
            .unwrap();
        let mut pipeline = proxy
            .state
            .prepare_streaming_response_pipeline(
                &chain,
                &request,
                &mut head,
                false,
                HttpLegVersion::Http1,
                &mut source,
            )
            .await
            .unwrap();
        assert_eq!(head.status, status);
        assert_eq!(head.headers.values("content-length").next(), length);
        assert!(
            sender
                .send(Ok(BodyFrame::Data(Bytes::from_static(b"unused"))))
                .await
                .is_err()
        );
        assert_eq!(pipeline.finish().await.unwrap(), [] as [BodyFrame; 0]);
    }
    let (proxy, chain, request, mut head) =
        prefix_fixture(true, 200, Duration::from_millis(20)).await;
    let (_sender, mut source) = BodyStream::channel(NonZeroUsize::MIN);
    assert!(matches!(
        proxy
            .state
            .prepare_streaming_response_pipeline(
                &chain,
                &request,
                &mut head,
                false,
                HttpLegVersion::Http1,
                &mut source
            )
            .await,
        Err(ProxyRuntimeError::BodyIdleTimeout)
    ));
    assert!(head.headers.values("x-prefix").next().is_none());
}

#[tokio::test]
async fn deferred_bodyless_status_skips_eof_callbacks_when_the_source_is_already_closed() {
    for status in [204, 205, 304] {
        let (proxy, chain, request, mut head) =
            prefix_fixture(true, status, Duration::from_secs(1)).await;
        let (sender, mut source) = BodyStream::channel(NonZeroUsize::MIN);
        sender
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"abcd"))))
            .await
            .unwrap();
        drop(sender);
        let mut pipeline = proxy
            .state
            .prepare_streaming_response_pipeline(
                &chain,
                &request,
                &mut head,
                false,
                HttpLegVersion::Http1,
                &mut source,
            )
            .await
            .expect("bodyless status must stop before another body callback");
        assert_eq!(head.status, status);
        assert_eq!(pipeline.finish().await.unwrap(), [] as [BodyFrame; 0]);
    }
}

#[tokio::test]
async fn cancellation_interrupts_deferred_header_inspection() {
    let (proxy, chain, request, mut head) =
        prefix_fixture(true, 200, Duration::from_secs(10)).await;
    let (_sender, mut source) = BodyStream::channel(NonZeroUsize::MIN);
    let mut preparation = Box::pin(proxy.state.prepare_streaming_response_pipeline(
        &chain,
        &request,
        &mut head,
        false,
        HttpLegVersion::Http1,
        &mut source,
    ));
    assert!(
        timeout(Duration::from_millis(20), &mut preparation)
            .await
            .is_err()
    );
    chain.context().cancellation().cancel();
    assert!(matches!(
        timeout(Duration::from_secs(1), preparation).await.unwrap(),
        Err(ProxyRuntimeError::BodyPipeline(
            BodyPipelineError::Execution(HookExecutionError::Cancelled)
        ))
    ));
    assert!(head.headers.values("x-prefix").next().is_none());
}

async fn response_fixture(
    hook: Arc<dyn InterceptorFactory>,
    ingress: HttpLegVersion,
    websocket: bool,
) -> (
    ProxyServer,
    Arc<ExchangeChain>,
    SessionMetadata,
    RequestHead,
) {
    let proxy = ProxyServer::bind(
        ProxyConfig::default(),
        ProxyCa::generate("Response delivery test", 1).unwrap(),
        Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).unwrap()),
        hook,
    )
    .await
    .unwrap();
    let mut session = fixture_session(&proxy);
    session.ingress_version = ingress;
    session.egress_version = Some(HttpLegVersion::Http1);
    let mut request = fixture_request();
    request.source_version = ingress;
    let mut metadata = ExchangeMetadata::from_session(&session, request.target.clone());
    metadata.websocket_requested = websocket;
    let mut chain = proxy.state.hooks.create_exchange(metadata).unwrap();
    if websocket {
        chain.context().extensions().insert(RuntimeWebSocket);
    }
    let method = if websocket && ingress == HttpLegVersion::Http2 {
        request.method = "CONNECT".into();
        Method::CONNECT
    } else {
        Method::GET
    };
    chain
        .context()
        .extensions()
        .insert(ClientRequestMethod(method));
    chain.request_head(request.clone()).await.unwrap();
    (proxy, Arc::new(chain), session, request)
}

#[tokio::test]
async fn buffered_body_edits_cannot_accept_a_rejected_websocket() {
    for (ingress, status) in [(HttpLegVersion::Http2, 200), (HttpLegVersion::Http1, 101)] {
        let (proxy, chain, session, request) = response_fixture(
            Arc::new(MessageHook {
                status,
                fail: false,
                pass: false,
            }),
            ingress,
            true,
        )
        .await;
        let (source, body) = BodyStream::channel(NonZeroUsize::MIN);
        source
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"complete"))))
            .await
            .unwrap();
        drop(source);
        let head = ResponseHead {
            status: 403,
            headers: HeaderBlock::new(),
            source_version: HttpLegVersion::Http1,
        };
        let response = proxy
            .state
            .finish_streaming_upstream(
                StreamingResponse { head, body },
                session,
                request,
                chain,
                StreamingRoute::RejectedWebSocket,
                1,
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "edited"
        );
    }
}

#[tokio::test]
async fn dropping_an_idle_event_stream_releases_its_source() {
    // A client can finish at the advertised byte count or trailers,
    // even when the application still holds its sending half.
    for (declared, trailers) in [(false, false), (true, false), (false, true)] {
        let (proxy, chain, session, request) = response_fixture(
            Arc::new(transmog_core::intercept::NoopInterceptorFactory),
            HttpLegVersion::Http2,
            false,
        )
        .await;
        let (source, body) = BodyStream::channel(NonZeroUsize::MIN);
        let mut head = ResponseHead {
            status: 200,
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("content-type", "text/event-stream").unwrap(),
            ]),
            source_version: HttpLegVersion::Http1,
        };
        if declared {
            head.headers
                .push(HeaderField::try_new("content-length", "13").unwrap());
        }
        let mut evidence = proxy.subscribe_evidence();
        let response = proxy
            .state
            .finish_streaming_upstream(
                StreamingResponse { head, body },
                session,
                request,
                chain,
                StreamingRoute::Application,
                1,
            )
            .await
            .unwrap();
        let mut downstream = response.into_body();
        source
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"data: hello\n\n"))))
            .await
            .unwrap();
        assert!(downstream.frame().await.unwrap().unwrap().is_data());
        if trailers {
            source
                .send(Ok(BodyFrame::Trailers(HeaderBlock::new())))
                .await
                .unwrap();
            assert!(downstream.frame().await.unwrap().unwrap().is_trailers());
        }
        drop(downstream);
        timeout(Duration::from_secs(1), source.closed())
            .await
            .expect("idle stream outlived its client");
        if declared || trailers {
            timeout(Duration::from_secs(1), evidence.recv())
                .await
                .unwrap()
                .unwrap();
        } else {
            assert!(matches!(
                evidence.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
        }
    }
}

#[derive(Clone, Default)]
struct TerminalProbe {
    cancel_on_completion: ExchangeCancellation,
    failures: Arc<StdMutex<Vec<ExchangeFailure>>>,
}

impl InterceptorFactory for TerminalProbe {
    fn create(&self, _: &ExchangeMetadata) -> Result<Arc<dyn ExchangeInterceptor>, HookInitError> {
        Ok(Arc::new(self.clone()))
    }
}

impl ExchangeInterceptor for TerminalProbe {
    fn on_completed(&self, _: CompletedExchange) -> BoxHookFuture<'_, ()> {
        Box::pin(async move {
            self.cancel_on_completion.cancel();
            tokio::task::yield_now().await;
        })
    }

    fn on_failed(&self, failure: ExchangeFailure) -> BoxHookFuture<'_, ()> {
        self.failures.lock().unwrap().push(failure);
        Box::pin(async {})
    }
}

#[tokio::test]
async fn cancellation_during_terminal_cleanup_cannot_reverse_completion() {
    let hook = Arc::new(TerminalProbe::default());
    let (proxy, chain, session, request) =
        response_fixture(hook.clone(), HttpLegVersion::Http1, false).await;
    chain
        .context()
        .extensions()
        .insert(ManualCancellation(hook.cancel_on_completion.clone()));
    let id = chain.context().metadata().exchange_id;
    chain.context().extensions().insert(
        proxy
            .state
            .requests
            .register(id, hook.cancel_on_completion.clone()),
    );
    let mut evidence = proxy.subscribe_evidence();
    let head = ResponseHead {
        status: 200,
        headers: HeaderBlock::new(),
        source_version: HttpLegVersion::Http1,
    };
    let (source, body) = BodyStream::channel(NonZeroUsize::MIN);
    drop(source);
    let response = proxy
        .state
        .finish_streaming_upstream(
            StreamingResponse { head, body },
            session,
            request,
            chain.clone(),
            StreamingRoute::Application,
            1,
        )
        .await
        .unwrap();
    timeout(
        Duration::from_secs(1),
        hook.cancel_on_completion.cancelled(),
    )
    .await
    .unwrap();
    assert_eq!(
        proxy.control().cancel_requests(&[id]).await,
        [] as [transmog_core::intercept::ExchangeId; 0]
    );
    response.into_body().collect().await.unwrap();
    assert!(hook.cancel_on_completion.is_cancelled());
    assert!(evidence.try_recv().is_ok());
}

#[tokio::test]
async fn failing_local_stream_commits_only_the_response() {
    let hook = Arc::new(TerminalProbe::default());
    let (proxy, chain, session, request) =
        response_fixture(hook.clone(), HttpLegVersion::Http1, false).await;
    let (source, body) = BodyStream::channel(NonZeroUsize::MIN);
    let response = proxy
        .state
        .finish_local_streaming_response(
            transmog_core::LocalStreamingResponse {
                head: ResponseHead {
                    status: 200,
                    headers: HeaderBlock::new(),
                    source_version: HttpLegVersion::Http1,
                },
                body,
                body_length: None,
            },
            &session,
            request,
            chain,
        )
        .await
        .unwrap();
    source
        .send(Err(BodyStreamError::IdleTimeout))
        .await
        .unwrap();
    let mut downstream = response.into_body();
    assert_eq!(
        downstream.frame().await.unwrap().unwrap_err(),
        BodyStreamError::IdleTimeout
    );
    assert!(downstream.frame().await.is_none());
    let failures = hook.failures.lock().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].stage, ExchangeStage::ResponseBody);
    assert!(!failures[0].request_committed);
    assert!(failures[0].response_committed);
}

#[tokio::test]
async fn invalid_downstream_status_fails_before_success_is_published() {
    for method in ["HEAD", "GET"] {
        let hook = Arc::new(TerminalProbe::default());
        let (proxy, chain, session, mut request) =
            response_fixture(hook.clone(), HttpLegVersion::Http1, false).await;
        request.method = method.into();
        chain.context().extensions().insert(ClientRequestMethod(
            Method::from_bytes(method.as_bytes()).unwrap(),
        ));
        let mut evidence = proxy.subscribe_evidence();
        let head = ResponseHead {
            status: 42,
            headers: HeaderBlock::new(),
            source_version: HttpLegVersion::Http1,
        };
        let (source, body) = BodyStream::channel(NonZeroUsize::MIN);
        drop(source);
        let result = proxy
            .state
            .finish_streaming_upstream(
                StreamingResponse { head, body },
                session,
                request,
                chain,
                StreamingRoute::Application,
                1,
            )
            .await;
        assert!(result.is_err());
        assert!(!hook.cancel_on_completion.is_cancelled());
        assert!(matches!(
            evidence.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let failures = hook.failures.lock().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].kind, ExchangeFailureKind::ResponseTranslation);
        assert!(!failures[0].response_committed);
    }
}

fn fixture_request() -> RequestHead {
    RequestHead {
        method: "GET".into(),
        target: Target {
            scheme: "http".into(),
            host: "example.test".into(),
            authority: "example.test".into(),
            port: 80,
            path: "/".into(),
            query: None,
        },
        headers: HeaderBlock::new(),
        source_version: HttpLegVersion::Http1,
    }
}
fn fixture_session(proxy: &ProxyServer) -> SessionMetadata {
    SessionMetadata {
        session_id: SessionId(1),
        downstream_connection_id: ConnectionId(1),
        stream_id: StreamId(1),
        client_addr: "127.0.0.1:1".parse().unwrap(),
        proxy_addr: proxy.local_addr().unwrap(),
        ingress_version: HttpLegVersion::Http1,
        egress_version: None,
        client_identity: transmog_core::ClientIdentity::default(),
    }
}
