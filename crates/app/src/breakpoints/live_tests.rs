use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};
use transmog_control_model::{BreakpointSkipKind, DecisionAction, HeaderField};
use transmog_core::intercept::{
    BoxHookFuture, ExchangeInterceptor, ExchangeMetadata, HookInitError, InterceptorFactory,
    RequestHeadAction, RequestHeadEvent,
};
use transmog_session::{BreakpointMode, BreakpointRule};

use super::{BreakpointCorrelation, BreakpointOutcomeKind, BreakpointPhaseInput, PausedSummary};
use crate::{AppConfig, Application, ProxyRoute, ProxyStartRequest};

const ORIGINAL_LAST_MODIFIED: &str = "Mon, 01 Jan 2024 09:00:00 GMT";
const EDITED_LAST_MODIFIED: &str = "Tue, 02 Jan 2024 09:00:00 GMT";

#[tokio::test]
async fn a_closed_client_leaves_the_real_queue_early_and_elapsed_pause_stays_fail_closed() {
    let (app, listener) = start_breakpoint_proxy().await;
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let rule: BreakpointRule = serde_json::from_value(serde_json::json!({
        "id": "observed", "name":"Loopback request", "enabled":true, "mode":"every",
        "direction":"request", "capture":"head", "filter":{"mode":"all"}
    }))
    .unwrap();
    let send = |path: &'static str| async move {
        let mut client = TcpStream::connect(listener).await.unwrap();
        client
            .write_all(
                format!("GET http://{origin_addr}{path} HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n").as_bytes(),
            )
            .await
            .unwrap();
        client
    };

    app.apply_breakpoint_rules_after(std::slice::from_ref(&rule), 30_000, || Ok(()))
        .unwrap();
    let client = send("/disconnect").await;
    let disconnected = wait_pause(&app, "/disconnect").await;
    sleep(Duration::from_millis(30)).await;
    assert_eq!(
        wait_pause(&app, "/disconnect").await.expires_at_unix_ms,
        disconnected.expires_at_unix_ms
    );
    drop(client);
    assert_eq!(
        wait_outcome(&app, disconnected.decision_id).await,
        BreakpointOutcomeKind::ClientDisconnected
    );

    app.apply_breakpoint_rules_after(&[rule], 350, || Ok(()))
        .unwrap();
    let mut client = send("/expires").await;
    let expiring = wait_pause(&app, "/expires").await;
    assert_eq!(
        wait_outcome(&app, expiring.decision_id).await,
        BreakpointOutcomeKind::TimedOut
    );
    assert_eq!(app.breakpoint_queue_status().paused, []);
    let mut bytes = Vec::new();
    timeout(Duration::from_secs(1), client.read_to_end(&mut bytes))
        .await
        .expect("paused request closed")
        .unwrap();
    assert!(
        timeout(Duration::from_millis(100), origin.accept())
            .await
            .is_err()
    );
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn overlapping_stops_keep_headers_when_body_is_unreadable_and_include_available_bodies() {
    let (app, listener) = start_breakpoint_proxy().await;
    let request = rule("request", "request", "head");
    let mut message = rule("message", "response", "message");
    let mut headers = rule("headers", "response", "head");

    for (path, encoding, follow, match_head, match_body) in [
        ("/unsupported", Some("compress"), false, true, true),
        ("/invalid", Some("gzip"), false, true, true),
        ("/complete", None, true, true, true),
        ("/forced-fallback", Some("gzip"), true, false, true),
        (
            "/follow-only-fallback",
            Some("compress"),
            true,
            false,
            false,
        ),
    ] {
        headers.enabled = match_head;
        message.enabled = match_body;
        app.set_breakpoint_rules_after(
            &[request.clone(), headers.clone(), message.clone()],
            30_000,
            Some(true),
            || Ok(()),
        )
        .unwrap();
        let mut client = get_test_exchange(listener, path, encoding, b"payload").await;
        let request_stop = wait_pause(&app, path).await;
        assert_eq!(request_stop.phase, BreakpointPhaseInput::RequestHead);
        if encoding.is_none() {
            assert!(!app.stop_pausing_breakpoints().accepting);
        }
        app.decide_desktop_breakpoint(
            &correlation(&app, &request_stop),
            if follow {
                DecisionAction::ContinueAndPauseResponse
            } else {
                DecisionAction::Continue
            },
        )
        .unwrap();

        let stop = wait_pause(&app, path).await;
        let target = correlation(&app, &stop);
        let detail = app.breakpoint_detail(&target).unwrap();
        let matched: Vec<_> = stop
            .matched_rules
            .iter()
            .map(|rule| rule.id.as_str())
            .collect();
        let action = if let Some(encoding) = encoding {
            assert_eq!(stop.phase, BreakpointPhaseInput::ResponseHead);
            assert_eq!(matched, if match_head { vec!["headers"] } else { vec![] });
            assert!(detail.body_hex.is_none());
            assert_eq!(
                detail.body_unavailable_reason,
                Some(BreakpointSkipKind::UnsupportedBody)
            );
            let mut head = detail.response_head.unwrap();
            assert!(head.headers.iter().any(
                |field| field.name == "content-encoding" && field.value == encoding.as_bytes()
            ));
            head.headers.push(HeaderField {
                name: "x-response-note".into(),
                value: b"edited".to_vec(),
            });
            DecisionAction::ReplaceResponseHead { head }
        } else {
            assert_eq!(stop.phase, BreakpointPhaseInput::ResponseMessage);
            assert_eq!(matched, ["headers", "message"]);
            assert_eq!(detail.body_hex.as_deref(), Some("70 61 79 6c 6f 61 64"));
            assert_eq!(detail.body_unavailable_reason, None);
            DecisionAction::Continue
        };
        app.decide_desktop_breakpoint(&target, action).unwrap();
        let response = read_response(&mut client).await;
        assert!(response.ends_with("\r\n\r\npayload"), "{response}");
        if let Some(encoding) = encoding {
            assert!(response.contains(&format!("content-encoding: {encoding}\r\n")));
            assert!(response.contains("x-response-note: edited\r\n"));
            if match_body {
                wait_encoding_skip(&app, &target, BreakpointPhaseInput::ResponseMessage).await;
            }
        }
    }
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn response_pause_preserves_the_edited_upstream_request() {
    let cache = tempfile::tempdir().unwrap();
    let (app, listener) = start_configured_breakpoint_proxy(
        AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(cache.path().into())),
            ..AppConfig::default()
        },
        ProxyRoute::Http1,
    )
    .await;
    app.apply_breakpoint_rules_after(&[rule("request", "request", "message")], 30_000, || Ok(()))
        .unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = origin.local_addr().unwrap();
    let received = tokio::spawn(async move {
        let (socket, _) = origin.accept().await.unwrap();
        hyper::server::conn::http1::Builder::new()
            .serve_connection(
                TokioIo::new(socket),
                hyper::service::service_fn(expect_edited_request),
            )
            .await
            .unwrap();
    });
    let mut client = TcpStream::connect(listener).await.unwrap();
    client.write_all(format!("POST http://{addr}/before HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: 3\r\nX-Note: original\r\n\r\nold").as_bytes()).await.unwrap();
    let stop = wait_pause(&app, "/before").await;
    assert_eq!(stop.phase, BreakpointPhaseInput::RequestMessage);
    let target = correlation(&app, &stop);
    let request = app.breakpoint_detail(&target).unwrap();
    assert!(request.sent_request.is_none());
    let mut head = request.request_head.unwrap();
    head.method = "PATCH".into();
    head.path_and_query = "/after?edited=yes".into();
    head.headers
        .retain(|field| !field.name.eq_ignore_ascii_case("x-note"));
    head.headers.push(HeaderField {
        name: "x-note".into(),
        value: b"edited".to_vec(),
    });
    app.decide_desktop_breakpoint(
        &target,
        DecisionAction::ReplaceRequestMessageAndPauseResponse {
            head: Some(head),
            body: Some(b"edited".to_vec()),
        },
    )
    .unwrap();

    let stop = wait_pause(&app, "/before").await;
    assert_eq!(stop.phase, BreakpointPhaseInput::ResponseMessage);
    let target = correlation(&app, &stop);
    let detail = app.breakpoint_detail(&target).unwrap();
    assert!(detail.request_head.is_none());
    let sent = detail.sent_request.unwrap();
    assert_eq!(sent.method, "PATCH");
    assert_eq!(sent.path_and_query, "/after?edited=yes");
    let note_values: Vec<_> = sent
        .headers
        .iter()
        .filter(|field| field.name.eq_ignore_ascii_case("x-note"))
        .map(|field| field.value.as_slice())
        .collect();
    assert_eq!(note_values, [b"edited".as_slice()]);
    // Retained bytes are readable while the response pause holds the exchange open.
    let retained = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(page) = app
                .read_body_range(crate::BodyRangeRequest {
                    session_id: stop.exchange_id.clone(),
                    boundary: "upstream-request".into(),
                    offset: "0".into(),
                    max_bytes: Some(64),
                })
                .await
                && page.metadata.wire_body_bytes == Some(6)
            {
                break page.bytes;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(retained, b"edited");
    app.decide_desktop_breakpoint(&target, DecisionAction::Continue)
        .unwrap();
    assert!(read_response(&mut client).await.ends_with("\r\n\r\nOK"));
    timeout(Duration::from_secs(3), received)
        .await
        .unwrap()
        .unwrap();
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn response_pause_preserves_unchanged_request_wire_bytes() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(&[rule("request", "request", "message")], 30_000, || Ok(()))
        .unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = origin.local_addr().unwrap();
    let payload = b"original payload";
    let mut compressor = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    compressor.write_all(payload).unwrap();
    let encoded = compressor.finish().unwrap();
    let expected = Bytes::copy_from_slice(&encoded);
    let received = tokio::spawn(async move {
        let (socket, _) = origin.accept().await.unwrap();
        hyper::server::conn::http1::Builder::new()
            .serve_connection(
                TokioIo::new(socket),
                hyper::service::service_fn(move |request: http::Request<hyper::body::Incoming>| {
                    let expected = expected.clone();
                    async move {
                        assert_eq!(request.method(), http::Method::POST);
                        assert_eq!(request.uri().path(), "/original");
                        assert_eq!(request.headers()[http::header::CONTENT_ENCODING], "gzip");
                        assert_eq!(
                            request.headers()[http::header::CONTENT_LENGTH]
                                .to_str()
                                .unwrap()
                                .parse::<usize>()
                                .unwrap(),
                            expected.len()
                        );
                        assert_eq!(
                            request.into_body().collect().await.unwrap().to_bytes(),
                            expected
                        );
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .header(http::header::CONNECTION, "close")
                                .body(Full::new(Bytes::from_static(b"OK")))
                                .unwrap(),
                        )
                    }
                }),
            )
            .await
            .unwrap();
    });
    let mut client = TcpStream::connect(listener).await.unwrap();
    client.write_all(format!("POST http://{addr}/original HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n", encoded.len()).as_bytes()).await.unwrap();
    client.write_all(&encoded).await.unwrap();
    let stop = wait_pause(&app, "/original").await;
    assert_eq!(stop.phase, BreakpointPhaseInput::RequestMessage);
    let target = correlation(&app, &stop);
    let detail = app.breakpoint_detail(&target).unwrap();
    assert_eq!(detail.body_size, Some(payload.len()));
    assert_eq!(detail.wire_body_size, Some(encoded.len() as u64));
    assert_eq!(detail.body_encodings, ["gzip"]);
    app.decide_desktop_breakpoint(&target, DecisionAction::ContinueAndPauseResponse)
        .unwrap();

    let response = wait_pause(&app, "/original").await;
    assert_eq!(response.phase, BreakpointPhaseInput::ResponseMessage);
    app.decide_desktop_breakpoint(&correlation(&app, &response), DecisionAction::Continue)
        .unwrap();
    assert!(read_response(&mut client).await.ends_with("\r\n\r\nOK"));
    timeout(Duration::from_secs(3), received)
        .await
        .unwrap()
        .unwrap();
    app.shutdown().await.unwrap();
}

async fn expect_edited_request(
    request: http::Request<hyper::body::Incoming>,
) -> Result<http::Response<Full<Bytes>>, std::convert::Infallible> {
    assert_eq!(request.method(), http::Method::PATCH);
    assert_eq!(request.uri().path_and_query().unwrap(), "/after?edited=yes");
    let note_values: Vec<_> = request
        .headers()
        .get_all("x-note")
        .iter()
        .map(http::HeaderValue::as_bytes)
        .collect();
    assert_eq!(note_values, [b"edited".as_slice()]);
    assert_eq!(
        request.into_body().collect().await.unwrap().to_bytes(),
        b"edited".as_slice()
    );
    Ok(http::Response::builder()
        .header(http::header::CONNECTION, "close")
        .body(Full::new(Bytes::from_static(b"OK")))
        .unwrap())
}

#[tokio::test]
async fn response_pause_and_traffic_show_the_host_received_by_the_http1_origin() {
    for (route, buffered) in [
        (ProxyRoute::Http1, false),
        (ProxyRoute::Auto, false),
        (ProxyRoute::Auto, true),
    ] {
        let (app, listener) = start_configured_breakpoint_proxy(AppConfig::default(), route).await;
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = origin.local_addr().unwrap();
        let authority = addr.to_string();
        let received = tokio::spawn(host_evidence_origin(origin, authority.clone(), buffered));
        let request_path = |path| async move {
            let mut client = TcpStream::connect(listener).await.unwrap();
            client.write_all(format!("GET http://{addr}{path} HTTP/1.1\r\nHost: alias.test\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            client
        };
        if buffered {
            let mut warmup = request_path("/offer-h3").await;
            assert!(read_response(&mut warmup).await.ends_with("\r\n\r\nOK"));
        }
        app.apply_breakpoint_rules_after(&[rule("request", "request", "head")], 30_000, || Ok(()))
            .unwrap();
        let mut client = request_path("/sent-host").await;
        let request = wait_pause(&app, "/sent-host").await;
        let target = correlation(&app, &request);
        let draft = app
            .breakpoint_detail(&target)
            .unwrap()
            .request_head
            .unwrap();
        assert!(draft.headers.iter().any(|field| {
            field.name.eq_ignore_ascii_case("host") && field.value == b"alias.test"
        }));
        app.decide_desktop_breakpoint(&target, DecisionAction::ContinueAndPauseResponse)
            .unwrap();

        let response = wait_pause(&app, "/sent-host").await;
        let target = correlation(&app, &response);
        let sent = app
            .breakpoint_detail(&target)
            .unwrap()
            .sent_request
            .unwrap();
        let sent_hosts: Vec<_> = sent
            .headers
            .iter()
            .filter(|field| field.name.eq_ignore_ascii_case("host"))
            .map(|field| field.value.as_slice())
            .collect();
        assert_eq!(sent_hosts, [authority.as_bytes()], "{route:?}, {buffered}");
        let traffic = timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(detail) = app.session_detail(&response.exchange_id)
                    && let Some(head) = detail
                        .requests
                        .into_iter()
                        .find(|head| head.boundary == "upstream-request")
                {
                    break head;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let retained_hosts: Vec<_> = traffic
            .headers
            .iter()
            .filter(|field| field.name.eq_ignore_ascii_case("host"))
            .map(|field| field.value.as_str())
            .collect();
        assert_eq!(retained_hosts, [authority.as_str()], "{route:?}");
        app.decide_desktop_breakpoint(&target, DecisionAction::Continue)
            .unwrap();
        assert!(read_response(&mut client).await.ends_with("\r\n\r\nOK"));
        let attempts = timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(detail) = app.session_detail(&response.exchange_id)
                    && detail.terminal == "completed"
                {
                    break detail.route_attempts;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let expected = if buffered {
            vec!["Http3: failed-before-response", "Http1: success"]
        } else {
            vec!["Http1: success"]
        };
        assert_eq!(attempts, expected, "{route:?}, {buffered}");
        received.await.unwrap();
        app.shutdown().await.unwrap();
    }
}

async fn host_evidence_origin(origin: TcpListener, authority: String, buffered: bool) {
    for _ in 0..=u8::from(buffered) {
        let (socket, _) = origin.accept().await.unwrap();
        let service =
            hyper::service::service_fn(|request: http::Request<hyper::body::Incoming>| {
                assert_eq!(
                    request.headers()[http::header::HOST].as_bytes(),
                    authority.as_bytes()
                );
                let mut response =
                    http::Response::builder().header(http::header::CONNECTION, "close");
                if request.uri().path() == "/offer-h3" {
                    response = response.header(http::header::ALT_SVC, "h3=\":443\"; ma=60");
                }
                async {
                    Ok::<_, std::convert::Infallible>(
                        response.body(Full::new(Bytes::from_static(b"OK"))).unwrap(),
                    )
                }
            });
        hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(socket), service)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn read_only_sent_request_respects_header_redaction() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.service.set_redact_sensitive_headers(true);
    app.apply_breakpoint_rules_after(&[rule("response", "response", "head")], 30_000, || Ok(()))
        .unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = origin.local_addr().unwrap();
    let origin = tokio::spawn(async move {
        let (socket, _) = origin.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let head = read_request_headers(&mut socket).await;
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: basic fixture\r\n")
        );
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    });
    let mut client = TcpStream::connect(listener).await.unwrap();
    client.write_all(format!("GET http://{addr}/redacted HTTP/1.1\r\nHost: {addr}\r\nAuthorization: basic fixture\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let stop = wait_pause(&app, "/redacted").await;
    assert_eq!(stop.phase, BreakpointPhaseInput::ResponseHead);
    let target = correlation(&app, &stop);
    // Changing preferences while a pause is open cannot restore stripped evidence.
    app.service.set_redact_sensitive_headers(false);
    let detail = app.breakpoint_detail(&target).unwrap();
    let sent = detail.sent_request.unwrap();
    let (index, field) = sent
        .headers
        .iter()
        .enumerate()
        .find(|(_, field)| field.name.eq_ignore_ascii_case("authorization"))
        .unwrap();
    assert_eq!(field.value, Vec::<u8>::new());
    assert_eq!(
        detail.sent_request_redactions,
        [(index, Some(b"basic fixture".len()))]
    );
    app.decide_desktop_breakpoint(&target, DecisionAction::Continue)
        .unwrap();
    assert!(read_response(&mut client).await.starts_with("HTTP/1.1 204"));
    origin.await.unwrap();
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn editing_and_submitting_capture_their_own_header_redaction_policy() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(&[rule("request", "request", "head")], 30_000, || Ok(()))
        .unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = origin.local_addr().unwrap();
    let origin = tokio::spawn(async move {
        for _ in 0..3 {
            let (socket, _) = origin.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let head = read_request_headers(&mut socket).await;
            assert!(
                head.to_ascii_lowercase()
                    .contains("authorization: basic fixture\r\n")
            );
            socket
                .write_all(b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        }
    });
    let names = transmog_core::SENSITIVE_HEADER_NAMES;
    for (index, (at_pause, at_release)) in [(true, false), (false, true), (false, false)]
        .into_iter()
        .enumerate()
    {
        app.service.set_redact_sensitive_headers(at_pause);
        let path = format!("/header-policy-{index}");
        let mut client = TcpStream::connect(listener).await.unwrap();
        let request = format!(
            "GET http://{addr}{path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: basic fixture\r\nConnection: close\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let stop = wait_pause(&app, &path).await;
        assert_eq!(stop.phase, BreakpointPhaseInput::RequestHead);
        let target = correlation(&app, &stop);
        app.service.set_redact_sensitive_headers(at_release);
        let detail = app.breakpoint_detail(&target).unwrap();
        assert_eq!(
            detail.draft_redacted_header_names,
            if at_pause { names } else { &[] }
        );
        let displayed = detail.request_head.unwrap();
        assert!(displayed.headers.iter().any(|field| {
            field.name.eq_ignore_ascii_case("authorization")
                && field.value.as_slice() == b"basic fixture"
        }));
        let released = app
            .decide_desktop_breakpoint(&target, DecisionAction::ContinueAndPauseResponse)
            .unwrap();
        assert_eq!(
            released.submitted_request_redacted_header_names,
            at_release.then_some(names)
        );
        let response = wait_pause(&app, &path).await;
        assert_eq!(response.phase, BreakpointPhaseInput::ResponseMessage);
        app.decide_desktop_breakpoint(&correlation(&app, &response), DecisionAction::Continue)
            .unwrap();
        assert!(read_response(&mut client).await.starts_with("HTTP/1.1 304"));
    }
    origin.await.unwrap();
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn complete_response_rules_match_wire_headers_and_decoded_body() {
    let (app, listener) = start_breakpoint_proxy().await;
    let rules = serde_json::from_value::<Vec<BreakpointRule>>(serde_json::json!([
        {"id": "wire", "name": "Wire headers", "enabled": true, "mode": "every",
            "direction": "response", "capture": "head", "filter": {"mode": "all", "conditions": [
                {"field": "response-header", "name": "content-encoding", "op": "is", "value": "gzip"}
            ]}},
        {"id": "decoded", "name": "Decoded response", "enabled": true, "mode": "every",
            "direction": "response", "capture": "message", "filter": {"mode": "all", "conditions": [
                {"field": "response-header", "name": "content-encoding", "op": "is", "value": "gzip"},
                {"field": "body-text", "op": "contains", "value": "payload"}
            ]}}
    ]))
    .unwrap();
    app.apply_breakpoint_rules_after(&rules, 30_000, || Ok(()))
        .unwrap();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(b"payload").unwrap();
    let gzip_body = encoder.finish().unwrap();

    for (path, edit) in [("/gzip-original", false), ("/gzip-edit", true)] {
        let mut client = get_test_exchange(listener, path, Some("gzip"), &gzip_body).await;
        let stop = wait_pause(&app, path).await;
        assert_eq!(stop.phase, BreakpointPhaseInput::ResponseMessage);
        let matched: Vec<_> = stop
            .matched_rules
            .iter()
            .map(|rule| rule.id.as_str())
            .collect();
        assert_eq!(matched, ["wire", "decoded"]);
        let target = correlation(&app, &stop);
        let detail = app.breakpoint_detail(&target).unwrap();
        assert_eq!(detail.body_hex.as_deref(), Some("70 61 79 6c 6f 61 64"));
        let mut head = detail.response_head.unwrap();
        assert!(!head.headers.iter().any(|field| field.name == "etag"));
        let action = if edit {
            head.headers.push(HeaderField {
                name: "etag".into(),
                value: b"\"edited\"".to_vec(),
            });
            DecisionAction::ReplaceResponseMessage {
                head: Some(head),
                body: Some(b"updated payload".to_vec()),
            }
        } else {
            DecisionAction::Continue
        };
        app.decide_desktop_breakpoint(&target, action).unwrap();

        let (headers, body) = read_binary_response(&mut client).await;
        assert!(headers.contains("content-encoding: gzip\r\n"));
        assert!(headers.contains(&format!("content-length: {}\r\n", body.len())));
        if edit {
            let mut decoded = Vec::new();
            flate2::read::GzDecoder::new(body.as_slice())
                .read_to_end(&mut decoded)
                .unwrap();
            assert_eq!(decoded, b"updated payload");
            assert!(headers.contains("etag: \"edited\"\r\n"));
            assert!(!headers.contains("etag: \"original\"\r\n"));
            assert!(!headers.contains("content-digest:"));
        } else {
            assert_eq!(body, gzip_body);
            assert!(headers.contains("etag: \"original\"\r\n"));
            assert!(headers.contains("content-digest: sha-256=:b2xk:\r\n"));
        }
    }
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn followed_response_keeps_header_editing_alongside_the_decoded_body() {
    enum Edit {
        Continue,
        RemoveTag,
        ReplaceBody,
        ReplaceBodyAndTag,
    }

    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(&[rule("request", "request", "head")], 30_000, || Ok(()))
        .unwrap();
    let payload = b"payload";
    let replacement = b"updated payload";
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(payload).unwrap();
    let gzip_body = encoder.finish().unwrap();

    for (path, encoding, edit, expected_tag) in [
        (
            "/gzip-unchanged",
            Some("gzip"),
            Edit::Continue,
            Some("\"original\""),
        ),
        ("/gzip-remove-tag", Some("gzip"), Edit::RemoveTag, None),
        ("/gzip-edit-body", Some("gzip"), Edit::ReplaceBody, None),
        (
            "/gzip-edit-both",
            Some("gzip"),
            Edit::ReplaceBodyAndTag,
            Some("\"edited\""),
        ),
        ("/identity-remove-tag", None, Edit::RemoveTag, None),
    ] {
        let original_body = encoding.map_or(payload.as_slice(), |_| gzip_body.as_slice());
        let (mut client, stop) =
            follow_response_with_validators(&app, listener, path, encoding, original_body).await;
        let target = correlation(&app, &stop);
        let detail = app.breakpoint_detail(&target).unwrap();
        assert_eq!(detail.body_hex.as_deref(), Some("70 61 79 6c 6f 61 64"));
        let mut head = detail.response_head.unwrap();
        assert!(head.headers.iter().any(|field| field.name == "etag"));

        let body_edited = matches!(edit, Edit::ReplaceBody | Edit::ReplaceBodyAndTag);
        let action = if matches!(edit, Edit::Continue) {
            DecisionAction::Continue
        } else {
            if matches!(edit, Edit::RemoveTag) {
                head.headers.retain(|field| field.name != "etag");
            }
            if matches!(edit, Edit::ReplaceBodyAndTag) {
                for field in &mut head.headers {
                    match field.name.as_str() {
                        "etag" => field.value = b"\"edited\"".to_vec(),
                        "last-modified" => field.value = EDITED_LAST_MODIFIED.as_bytes().to_vec(),
                        _ => {}
                    }
                }
            }
            head.headers.push(HeaderField {
                name: "x-reviewed".into(),
                value: b"yes".to_vec(),
            });
            DecisionAction::ReplaceResponseMessage {
                head: Some(head),
                body: body_edited.then(|| replacement.to_vec()),
            }
        };
        app.decide_desktop_breakpoint(&target, action).unwrap();

        let (headers, body) = read_binary_response(&mut client).await;
        let field = |prefix: &str| headers.lines().find_map(|line| line.strip_prefix(prefix));
        assert_eq!(
            field("x-reviewed: "),
            (!matches!(edit, Edit::Continue)).then_some("yes")
        );
        assert_eq!(field("content-encoding: "), encoding);
        assert_eq!(field("content-length: ").unwrap().parse(), Ok(body.len()));
        assert_eq!(field("etag: "), expected_tag);
        assert_eq!(field("content-digest: ").is_some(), !body_edited);
        assert_eq!(
            field("last-modified: "),
            match edit {
                Edit::ReplaceBodyAndTag => Some(EDITED_LAST_MODIFIED),
                Edit::ReplaceBody => None,
                _ => Some(ORIGINAL_LAST_MODIFIED),
            }
        );
        if body_edited {
            let mut decoded = Vec::new();
            flate2::read::GzDecoder::new(body.as_slice())
                .read_to_end(&mut decoded)
                .unwrap();
            assert_eq!(decoded, replacement);
        } else {
            assert_eq!(body, original_body);
        }
        if matches!(edit, Edit::RemoveTag) {
            assert_followed_etag_removal(&app, &stop.exchange_id).await;
        }
    }
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn followed_response_invalidates_inherited_validators_before_literal_automation() {
    use transmog_automation::{
        LiteralTransform, Occurrences, RequestActions, ResponseActions, Rule, RuleMatcher,
    };

    let (app, listener) = start_breakpoint_proxy().await;
    let candidate = app
        .validate_automation(crate::AutomationRuleSet {
            rules: vec![Rule {
                id: "edit-response-text".into(),
                display_name: None,
                enabled: true,
                revision: 1,
                priority: 0,
                matcher: RuleMatcher {
                    path_prefix: Some("/followed-literal/".into()),
                    ..RuleMatcher::default()
                },
                request: RequestActions::default(),
                response: ResponseActions {
                    text_transform: Some(LiteralTransform {
                        find: "edited".into(),
                        replacement: "final".into(),
                        occurrences: Occurrences::First,
                        expected_matches: Some(1),
                        media_type: "text/plain".into(),
                        encoding: "utf-8".into(),
                        max_bytes: 128,
                    }),
                    ..ResponseActions::default()
                },
            }],
            ..crate::AutomationRuleSet::default()
        })
        .unwrap();
    app.activate_automation(&candidate.candidate_id).unwrap();
    app.apply_breakpoint_rules_after(&[rule("request", "request", "head")], 30_000, || Ok(()))
        .unwrap();

    for (path, authored_timestamp) in [
        ("/followed-literal/inherited", None),
        ("/followed-literal/authored", Some(EDITED_LAST_MODIFIED)),
    ] {
        let mut client = get_test_exchange_with_head(
            listener,
            path,
            "200 OK",
            format!("Content-Type: text/plain\r\nLast-Modified: {ORIGINAL_LAST_MODIFIED}\r\n"),
            b"original payload",
        )
        .await;
        let pause = follow_test_response(&app, path).await;
        assert_eq!(pause.phase, BreakpointPhaseInput::ResponseMessage);
        let target = correlation(&app, &pause);
        let mut response = app
            .breakpoint_detail(&target)
            .unwrap()
            .response_head
            .unwrap();
        let timestamp = response
            .headers
            .iter_mut()
            .find(|field| field.name == "last-modified")
            .unwrap();
        assert_eq!(timestamp.value, ORIGINAL_LAST_MODIFIED.as_bytes());
        let head = if let Some(value) = authored_timestamp {
            timestamp.value = value.as_bytes().to_vec();
            Some(response)
        } else {
            None
        };
        app.decide_desktop_breakpoint(
            &target,
            DecisionAction::ReplaceResponseMessage {
                head,
                body: Some(b"edited payload".to_vec()),
            },
        )
        .unwrap();

        let (headers, body) = read_binary_response(&mut client).await;
        assert_eq!(body, b"final payload");
        assert!(!headers.contains("etag:"));
        assert_eq!(
            headers
                .lines()
                .find_map(|line| line.strip_prefix("last-modified: ")),
            authored_timestamp
        );
    }
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn followed_identity_partial_response_keeps_its_range_on_a_body_only_edit() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(&[rule("request", "request", "head")], 30_000, || Ok(()))
        .unwrap();
    let path = "/followed-range";
    let mut client = get_test_exchange_with_head(
        listener,
        path,
        "206 Partial Content",
        format!("Content-Range: bytes 0-2/10\r\nLast-Modified: {ORIGINAL_LAST_MODIFIED}\r\n"),
        b"old",
    )
    .await;
    let response = follow_test_response(&app, path).await;
    assert_eq!(response.phase, BreakpointPhaseInput::ResponseMessage);
    app.decide_desktop_breakpoint(
        &correlation(&app, &response),
        DecisionAction::ReplaceResponseMessage {
            head: None,
            body: Some(b"new".to_vec()),
        },
    )
    .unwrap();

    let (headers, body) = read_binary_response(&mut client).await;
    assert!(headers.starts_with("HTTP/1.1 206"));
    assert!(headers.contains("content-range: bytes 0-2/10\r\n"));
    assert!(headers.contains("content-length: 3\r\n"));
    assert!(!headers.contains("etag:"));
    assert!(!headers.contains("last-modified:"));
    assert_eq!(body, b"new");
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn followed_response_falls_back_when_stacked_decoding_exceeds_the_budget() {
    use transmog_automation::{RequestActions, ResponseActions, Rule, RuleMatcher};

    let (app, listener) = start_breakpoint_proxy().await;
    let path = "/stacked-automation";
    let replacement = b"automated response";
    let candidate = app
        .validate_automation(crate::AutomationRuleSet {
            rules: vec![Rule {
                id: "replace-response".into(),
                display_name: None,
                enabled: true,
                revision: 1,
                priority: 0,
                matcher: RuleMatcher {
                    path_prefix: Some(path.into()),
                    ..RuleMatcher::default()
                },
                request: RequestActions::default(),
                response: ResponseActions {
                    replace_body: Some(replacement.to_vec()),
                    ..ResponseActions::default()
                },
            }],
            ..crate::AutomationRuleSet::default()
        })
        .unwrap();
    app.activate_automation(&candidate.candidate_id).unwrap();
    app.apply_breakpoint_rules_after(&[rule("request", "request", "head")], 30_000, || Ok(()))
        .unwrap();

    // Each layer stays below its own expansion limit. Together they expand
    // past the overall limit, even though the encoded response is small.
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&[b'a'; 1024]).unwrap();
    let member = encoder.finish().unwrap();
    let mut outer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    outer.write_all(&member.repeat(128)).unwrap();
    let wire_payload = outer.finish().unwrap();

    let origin = start_test_response_origin(
        "200 OK",
        "Content-Encoding: gzip, gzip\r\n".into(),
        &wire_payload,
    )
    .await;
    let socket = TcpStream::connect(listener).await.unwrap();
    let (mut client, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .unwrap();
    tokio::spawn(connection);
    let outbound = http::Request::get(format!("http://{origin}{path}"))
        .header(http::header::HOST, origin.to_string())
        .header(http::header::CONNECTION, "close")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = tokio::spawn(async move { client.send_request(outbound).await.unwrap() });
    let pause = follow_test_response(&app, path).await;
    assert_eq!(pause.phase, BreakpointPhaseInput::ResponseHead);
    let target = correlation(&app, &pause);
    let mut head = app
        .breakpoint_detail(&target)
        .unwrap()
        .response_head
        .unwrap();
    head.headers.push(HeaderField {
        name: "x-reviewed".into(),
        value: b"yes".to_vec(),
    });
    app.decide_desktop_breakpoint(&target, DecisionAction::ReplaceResponseHead { head })
        .unwrap();

    let response = timeout(Duration::from_secs(3), response)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    assert_eq!(
        response.headers()[http::header::CONTENT_ENCODING],
        "gzip, gzip"
    );
    assert_eq!(response.headers()["x-reviewed"], "yes");
    let body = timeout(Duration::from_secs(3), response.into_body().collect())
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(flate2::read::GzDecoder::new(body.as_ref()))
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, replacement);
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn single_part_partial_response_edits_keep_valid_identity_ranges() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(&[rule("partial", "response", "message")], 30_000, || Ok(()))
        .unwrap();

    for (path, source_status, edit) in [
        ("/range-original", 206, false),
        ("/range-edit", 206, true),
        ("/range-created", 200, true),
    ] {
        let (status, headers) = if source_status == 206 {
            (
                "206 Partial Content",
                "Content-Range: bytes 3-9/100\r\n".into(),
            )
        } else {
            ("200 OK", String::new())
        };
        let mut client =
            get_test_exchange_with_head(listener, path, status, headers, b"payload").await;
        let stop = wait_pause(&app, path).await;
        let target = correlation(&app, &stop);
        let mut head = app
            .breakpoint_detail(&target)
            .unwrap()
            .response_head
            .unwrap();
        assert_eq!(stop.phase, BreakpointPhaseInput::ResponseMessage);
        let action = if edit {
            head.status = 206;
            let replace = |head| DecisionAction::ReplaceResponseMessage {
                head: Some(head),
                body: Some(b"new".to_vec()),
            };
            let error = app
                .decide_desktop_breakpoint(&target, replace(head.clone()))
                .unwrap_err();
            assert!(error.message.contains("Content-Range"));
            assert_eq!(
                app.breakpoint_detail(&target).unwrap().summary.decision_id,
                stop.decision_id
            );

            head.headers.push(HeaderField {
                name: "content-range".into(),
                value: b"bytes 3-9/100".to_vec(),
            });
            assert!(
                app.decide_desktop_breakpoint(&target, replace(head.clone()))
                    .is_err()
            );
            head.headers.last_mut().unwrap().value = b"bytes 3-5/100".to_vec();
            replace(head)
        } else {
            DecisionAction::Continue
        };
        app.decide_desktop_breakpoint(&target, action).unwrap();

        let received = read_response(&mut client).await;
        let (headers, body) = received.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 206"));
        let range = if edit {
            "bytes 3-5/100"
        } else {
            "bytes 3-9/100"
        };
        assert_eq!(
            headers
                .lines()
                .find_map(|line| line.strip_prefix("content-range: ")),
            Some(range)
        );
        assert_eq!(
            headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: ")),
            Some(if edit { "3" } else { "7" })
        );
        assert_eq!(body, if edit { "new" } else { "payload" });
    }
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_response_head_stop_exposes_wire_headers_after_a_decoded_body_rule_misses() {
    let (app, listener) = start_breakpoint_proxy().await;
    let mut body_rule = rule("body", "response", "message");
    body_rule.filter.conditions = serde_json::from_value(serde_json::json!([
        {"field":"body-text","op":"is","value":"different"}
    ]))
    .unwrap();
    app.apply_breakpoint_rules_after(
        &[rule("headers", "response", "head"), body_rule],
        30_000,
        || Ok(()),
    )
    .unwrap();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(b"payload").unwrap();
    let gzip_body = encoder.finish().unwrap();
    let mut client = get_test_exchange(listener, "/gzip-head", Some("gzip"), &gzip_body).await;
    let stop = wait_pause(&app, "/gzip-head").await;
    assert_eq!(stop.phase, BreakpointPhaseInput::ResponseHead);
    let target = correlation(&app, &stop);
    let detail = app.breakpoint_detail(&target).unwrap();
    assert!(detail.body_hex.is_none());
    assert_eq!(detail.body_unavailable_reason, None);
    let sent = detail.sent_request.unwrap();
    assert_eq!(sent.method, "GET");
    assert_eq!(sent.path_and_query, "/gzip-head");
    let mut head = detail.response_head.unwrap();
    assert!(
        head.headers
            .iter()
            .any(|field| field.name == "etag" && field.value == b"\"original\"")
    );
    assert!(
        head.headers
            .iter()
            .any(|field| field.name == "content-encoding" && field.value == b"gzip")
    );
    head.headers.retain(|field| field.name != "etag");
    app.decide_desktop_breakpoint(&target, DecisionAction::ReplaceResponseHead { head })
        .unwrap();
    let mut received = Vec::new();
    timeout(Duration::from_secs(3), client.read_to_end(&mut received))
        .await
        .unwrap()
        .unwrap();
    let head_end = received
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap()
        + 4;
    let (headers, body) = received.split_at(head_end);
    let headers = std::str::from_utf8(headers).unwrap();
    assert!(!headers.contains("etag:"));
    assert_eq!(headers.matches("content-encoding: gzip\r\n").count(), 1);
    assert_eq!(
        headers
            .matches("content-digest: sha-256=:b2xk:\r\n")
            .count(),
        1
    );
    assert_eq!(body, gzip_body);
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn stopping_the_proxy_immediately_keeps_the_rule_controller_and_spent_matches() {
    let (app, listener) = start_breakpoint_proxy().await;
    let mut once = rule("once", "request", "head");
    once.mode = BreakpointMode::Next;
    app.save_breakpoint_rules(0, vec![once], 30_000).unwrap();
    let _client = get_test_exchange(listener, "/once", None, b"").await;
    wait_pause(&app, "/once").await;
    let active = app.breakpoint_queue_status();
    assert_eq!(active.spent_rule_ids, ["once"]);
    app.stop_proxy_now().await.unwrap();
    let stopped = app.breakpoint_queue_status();
    assert_eq!(stopped.controller_id, active.controller_id);
    assert_eq!(stopped.spent_rule_ids, ["once"]);
    assert!(stopped.accepting);
    assert_eq!(stopped.paused, Vec::<PausedSummary>::new());
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn stopping_the_proxy_immediately_releases_a_plain_control_attachment() {
    let (app, _) = start_breakpoint_proxy().await;
    assert!(
        app.enable_breakpoints(&crate::BreakpointSettings::default())
            .unwrap()
            .enabled
    );
    app.stop_proxy_now().await.unwrap();
    assert!(!app.paused_exchanges().enabled);
}

#[tokio::test]
async fn a_rearm_identifies_and_resolves_only_the_new_live_match() {
    let (app, listener) = start_breakpoint_proxy().await;
    let mut next = rule("next", "request", "head");
    next.mode = BreakpointMode::Next;
    let (saved, _) = app
        .save_breakpoint_rules(
            app.saved_breakpoint_rules().unwrap().revision,
            vec![next],
            30_000,
        )
        .unwrap();

    let mut earlier = get_test_exchange(listener, "/earlier", None, b"").await;
    let earlier_pause = wait_pause(&app, "/earlier").await;
    let queue = app.rearm_live_breakpoint_rule("next").unwrap();
    assert_eq!(
        queue.paused.as_slice(),
        std::slice::from_ref(&earlier_pause)
    );
    assert_eq!(queue.spent_rule_ids, Vec::<String>::new());
    let book = app
        .rearm_saved_breakpoint_rule("next", saved.revision)
        .unwrap();
    assert_eq!(book.revision, saved.revision);
    assert_eq!(book.timeout_ms, saved.timeout_ms);
    assert_eq!(book.rules, saved.rules);
    assert!(
        app.rearm_saved_desktop_breakpoint_rule("next", saved.revision - 1)
            .is_err()
    );
    let ticket = app
        .rearm_saved_desktop_breakpoint_rule("next", saved.revision)
        .unwrap();
    assert_ne!(
        earlier_pause.matched_rules[0].revision,
        ticket.rule_revision
    );
    assert_eq!(
        app.breakpoint_queue_status()
            .armed_rule_revisions
            .get("next"),
        Some(&ticket.rule_revision)
    );

    let mut current = get_test_exchange(listener, "/current", None, b"").await;
    let current_pause = wait_pause(&app, "/current").await;
    assert_eq!(
        current_pause.matched_rules[0].revision,
        ticket.rule_revision
    );
    assert_eq!(
        correlation(&app, &current_pause).controller_id,
        ticket.controller_id
    );
    assert!(
        app.breakpoint_queue_status()
            .resolved_rule_revisions
            .is_empty()
    );

    app.decide_desktop_breakpoint(&correlation(&app, &earlier_pause), DecisionAction::Continue)
        .unwrap();
    assert!(
        app.breakpoint_queue_status()
            .resolved_rule_revisions
            .is_empty()
    );
    app.decide_desktop_breakpoint(&correlation(&app, &current_pause), DecisionAction::Continue)
        .unwrap();
    assert_eq!(
        app.breakpoint_queue_status()
            .resolved_rule_revisions
            .get("next"),
        Some(&ticket.rule_revision)
    );
    read_response(&mut earlier).await;
    read_response(&mut current).await;
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_bodyless_response_drops_hop_by_hop_fields_after_a_head_edit() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(&[rule("headers", "request", "head")], 30_000, || Ok(()))
        .unwrap();

    let path = "/not-modified";
    let mut client = get_test_exchange_with_head(
        listener,
        path,
        "304 Not Modified",
        "Content-Encoding: gzip\r\n".into(),
        b"",
    )
    .await;
    let request = wait_pause(&app, path).await;
    assert_eq!(request.phase, BreakpointPhaseInput::RequestHead);
    app.decide_desktop_breakpoint(
        &correlation(&app, &request),
        DecisionAction::ContinueAndPauseResponse,
    )
    .unwrap();
    let stop = wait_pause(&app, path).await;
    assert_eq!(stop.phase, BreakpointPhaseInput::ResponseMessage);
    assert_eq!(stop.exchange_id, request.exchange_id);
    let target = correlation(&app, &stop);
    assert_eq!(
        app.breakpoint_queue_status().ended_response_follows,
        Vec::<String>::new()
    );
    let mut head = app
        .breakpoint_detail(&target)
        .unwrap()
        .response_head
        .unwrap();
    head.headers.extend([
        HeaderField {
            name: "connection".into(),
            value: b"x-hop-only".to_vec(),
        },
        HeaderField {
            name: "x-hop-only".into(),
            value: b"proxy hop".to_vec(),
        },
        HeaderField {
            name: "x-end-to-end".into(),
            value: b"visible".to_vec(),
        },
    ]);
    app.decide_desktop_breakpoint(
        &target,
        DecisionAction::ReplaceResponseMessage {
            head: Some(head),
            body: None,
        },
    )
    .unwrap();

    let response = read_response(&mut client).await;
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 304\r\n") || headers.starts_with("HTTP/1.1 304 "));
    assert!(!headers.contains("x-hop-only"));
    assert!(headers.contains("x-end-to-end: visible"));
    assert!(headers.contains("etag: \"original\""));
    assert!(headers.contains("content-encoding: gzip"));
    assert_eq!(body, "");
    timeout(Duration::from_secs(3), async {
        while !app
            .breakpoint_queue_status()
            .ended_response_follows
            .contains(&request.exchange_id)
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the controller observed the followed exchange end");
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_test_response_sends_body_bytes_and_closes_the_http1_connection() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(&[rule("test", "response", "message")], 30_000, || Ok(()))
        .unwrap();
    for (method, path, origin_status, edited_status, original) in [
        (
            "GET",
            "/test-not-modified",
            "304 Not Modified",
            304,
            b"".as_slice(),
        ),
        (
            "GET",
            "/test-no-content",
            "200 OK",
            204,
            b"original".as_slice(),
        ),
        (
            "GET",
            "/test-unchanged",
            "200 OK",
            304,
            b"original".as_slice(),
        ),
        (
            "GET",
            "/test-reset-content",
            "205 Reset Content",
            205,
            b"".as_slice(),
        ),
        ("HEAD", "/test-head", "200 OK", 200, b"".as_slice()),
    ] {
        let coding = ["gzip".to_owned()];
        let compressed = origin_status == "200 OK" && method == "GET";
        let unchanged_body = path == "/test-unchanged";
        let (origin_headers, wire_body) = if compressed {
            (
                format!(
                    "Content-Encoding: gzip\r\nETag: \"cached\"\r\nLast-Modified: {ORIGINAL_LAST_MODIFIED}\r\n"
                ),
                crate::inspector::encode_content(&coding, original.to_vec())
                    .await
                    .unwrap(),
            )
        } else {
            (String::new(), original.to_vec())
        };
        let addr = start_test_response_origin(origin_status, origin_headers, &wire_body).await;
        let mut client = TcpStream::connect(listener).await.unwrap();
        client.write_all(format!("{method} http://{addr}{path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let target = correlation(&app, &wait_pause(&app, path).await);
        let detail = app.breakpoint_detail(&target).unwrap();
        assert!(detail.allow_test_response_body);
        if compressed {
            assert_eq!(detail.body_hex.as_deref(), Some("6f 72 69 67 69 6e 61 6c"));
        }
        let mut head = detail.response_head.unwrap();
        head.status = edited_status;
        let edited = if unchanged_body {
            original
        } else {
            b"body for client testing"
        };
        app.decide_desktop_breakpoint(
            &target,
            DecisionAction::SendTestResponse {
                head,
                body: edited.to_vec(),
            },
        )
        .unwrap();
        let (headers, body) = read_binary_response(&mut client).await;
        assert!(headers.starts_with(&format!("HTTP/1.1 {edited_status} ")));
        let headers = headers.to_ascii_lowercase();
        assert!(headers.contains("connection: close"));
        assert!(!headers.contains("etag:"));
        assert!(!headers.contains("last-modified:"));
        if !unchanged_body {
            wait_for_response_body_edit(&app, &target).await;
        }
        let body = if compressed {
            assert!(headers.contains("content-encoding: gzip"));
            crate::inspector::decode_content(&coding, body)
                .await
                .unwrap()
        } else {
            body
        };
        assert_eq!(body, edited);
    }
    app.shutdown().await.unwrap();
}

async fn wait_for_response_body_edit(app: &Application, target: &BreakpointCorrelation) {
    let exchange = transmog_core::intercept::ExchangeId(
        u128::from_str_radix(&target.exchange_id, 16).unwrap(),
    );
    let catalog = app.session_service().catalog();
    timeout(Duration::from_secs(3), async {
        loop {
            if catalog.get_metadata(exchange).is_some_and(|snapshot| {
                !snapshot.route_attempts.is_empty()
                    && snapshot.hook_effects.iter().any(|effect| {
                        transmog_capture::BreakpointPreviewEffects::from_effect(effect)
                            .breakpoint_response_body_changed
                    })
            }) {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the exchange must retain its upstream route and authored body edit");
}

#[tokio::test]
async fn aborting_a_bodyless_response_retains_the_committed_upstream_route() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(
        &[rule("bodyless", "response", "message")],
        30_000,
        || Ok(()),
    )
    .unwrap();
    let origin = start_test_response_origin("304 Not Modified", String::new(), b"").await;
    let mut client = TcpStream::connect(listener).await.unwrap();
    client.write_all(format!("GET http://{origin}/abort304 HTTP/1.1\r\nHost: {origin}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let pause = wait_pause(&app, "/abort304").await;
    assert_eq!(pause.phase, BreakpointPhaseInput::ResponseMessage);
    app.decide_desktop_breakpoint(
        &correlation(&app, &pause),
        DecisionAction::Abort {
            reason: "test abort".into(),
        },
    )
    .unwrap();
    let exchange =
        transmog_core::intercept::ExchangeId(u128::from_str_radix(&pause.exchange_id, 16).unwrap());
    let catalog = app.session_service().catalog();
    let (snapshot, failure) = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(snapshot) = catalog.get_metadata(exchange)
                && let Some(transmog_session::SessionTerminal::Failed(failure)) =
                    snapshot.terminal.clone()
            {
                return (snapshot, failure);
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(failure.request_committed);
    assert!(!failure.response_committed);
    assert_eq!(snapshot.route_attempts.len(), 1);
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn request_head_fallback_can_reply_locally_after_body_decoding_fails() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(
        &[
            rule("headers", "request", "head"),
            rule("message", "request", "message"),
        ],
        30_000,
        || Ok(()),
    )
    .unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = origin.local_addr().unwrap();
    let mut client = TcpStream::connect(listener).await.unwrap();
    client.write_all(format!("POST http://{addr}/local HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: 7\r\nContent-Encoding: gzip\r\n\r\npayload").as_bytes()).await.unwrap();
    let stop = wait_pause(&app, "/local").await;
    assert_eq!(stop.phase, BreakpointPhaseInput::RequestHead);
    assert_eq!(stop.matched_rules.len(), 1);
    assert_eq!(stop.matched_rules[0].id, "headers");
    let target = correlation(&app, &stop);
    app.decide_desktop_breakpoint(
        &target,
        DecisionAction::RespondLocally {
            head: transmog_control_model::ResponseHead {
                status: 200,
                headers: Vec::new(),
            },
            body: b"local response".to_vec(),
        },
    )
    .unwrap();
    let response = read_response(&mut client).await;
    assert!(response.ends_with("\r\n\r\nlocal response"), "{response}");
    assert!(
        timeout(Duration::from_millis(100), origin.accept())
            .await
            .is_err()
    );
    wait_encoding_skip(&app, &target, BreakpointPhaseInput::RequestMessage).await;
    app.shutdown().await.unwrap();
}

struct RewriteToHead;

impl InterceptorFactory for RewriteToHead {
    fn create(
        &self,
        _metadata: &ExchangeMetadata,
    ) -> Result<Arc<dyn ExchangeInterceptor>, HookInitError> {
        Ok(Arc::new(Self))
    }
}

impl ExchangeInterceptor for RewriteToHead {
    fn on_request_head(&self, event: RequestHeadEvent) -> BoxHookFuture<'_, RequestHeadAction> {
        Box::pin(async move {
            let mut head = event.head;
            head.method = "HEAD".into();
            RequestHeadAction::Replace(head)
        })
    }
}

#[tokio::test]
async fn local_response_breakpoint_sends_an_edited_body_when_client_get_was_rewritten_to_head() {
    use transmog_core::{
        RoutePolicy,
        intercept::{InterceptorChainFactory, InterceptorRegistration, InterceptorRequirement},
    };
    use transmog_runtime::{ProxyComponents, ProxyConfig, ProxyServer};
    use transmog_tls::{CachedMitmCertificateResolver, ProxyCa, SystemTrustSource, TrustSnapshot};

    let app = Application::new(AppConfig::default()).unwrap();
    let config = ProxyConfig {
        decrypt_https: false,
        route_policy: RoutePolicy::Http1Only,
        ..ProxyConfig::default()
    };
    let hooks = InterceptorChainFactory::new(
        vec![InterceptorRegistration::named(
            "rewrite-method",
            "Rewrite method",
            Arc::new(RewriteToHead),
            InterceptorRequirement::Required,
        )],
        config.limits.hooks,
    );
    let certificates = Arc::new(
        CachedMitmCertificateResolver::new(
            ProxyCa::generate("Transmog breakpoint test", 2).unwrap(),
            config.limits.leaf_cache_capacity,
            config.limits.leaf_validity_days,
        )
        .unwrap(),
    );
    let components = app
        .service
        .prepare_components(ProxyComponents::new(hooks, certificates));
    let trust = Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).unwrap());
    let server = ProxyServer::bind_with_components(config, trust, components)
        .await
        .unwrap();
    let listener = app.service.start(server).await.unwrap();
    app.apply_breakpoint_rules_after(
        &[
            rule("request", "request", "head"),
            rule("response", "response", "message"),
        ],
        30_000,
        || Ok(()),
    )
    .unwrap();

    let mut client = TcpStream::connect(listener).await.unwrap();
    client
        .write_all(b"GET http://127.0.0.1:9/local HTTP/1.1\r\nHost: 127.0.0.1:9\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let request = wait_pause(&app, "/local").await;
    assert_eq!(request.phase, BreakpointPhaseInput::RequestHead);
    let target = correlation(&app, &request);
    let detail = app.breakpoint_detail(&target).unwrap();
    assert_eq!(detail.request_head.unwrap().method, "HEAD");
    app.decide_desktop_breakpoint(
        &target,
        DecisionAction::RespondLocally {
            head: transmog_control_model::ResponseHead {
                status: 200,
                headers: Vec::new(),
            },
            body: b"original local reply".to_vec(),
        },
    )
    .unwrap();

    let response = wait_pause(&app, "/local").await;
    assert_eq!(response.phase, BreakpointPhaseInput::ResponseMessage);
    let target = correlation(&app, &response);
    let detail = app.breakpoint_detail(&target).unwrap();
    assert_eq!(detail.response_body_method.as_deref(), Some("GET"));
    assert_eq!(detail.body_size, Some(b"original local reply".len()));
    app.decide_desktop_breakpoint(
        &target,
        DecisionAction::ReplaceResponseMessage {
            head: None,
            body: Some(b"edited local reply".to_vec()),
        },
    )
    .unwrap();

    let (headers, body) = read_binary_response(&mut client).await;
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert_eq!(body, b"edited local reply");
    check_rewritten_head_origin_response(&app, listener).await;
    app.shutdown().await.unwrap();
}

async fn check_rewritten_head_origin_response(app: &Application, listener: SocketAddr) {
    let origin = start_test_response_origin("304 Not Modified", String::new(), b"").await;
    let mut client = TcpStream::connect(listener).await.unwrap();
    client
        .write_all(
            format!(
                "GET http://{origin}/origin HTTP/1.1\r\nHost: {origin}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let request = correlation(app, &wait_pause(app, "/origin").await);
    assert_eq!(
        app.breakpoint_detail(&request)
            .unwrap()
            .request_head
            .unwrap()
            .method,
        "HEAD"
    );
    app.decide_desktop_breakpoint(&request, DecisionAction::Continue)
        .unwrap();
    let response = correlation(app, &wait_pause(app, "/origin").await);
    assert_eq!(response.phase, BreakpointPhaseInput::ResponseMessage);
    let detail = app.breakpoint_detail(&response).unwrap();
    assert_eq!(detail.response_body_method.as_deref(), Some("GET"));
    let mut head = detail.response_head.unwrap();
    head.status = 200;
    app.decide_desktop_breakpoint(
        &response,
        DecisionAction::ReplaceResponseMessage {
            head: Some(head),
            body: Some(b"edited upstream reply".to_vec()),
        },
    )
    .unwrap();
    let (headers, body) = read_binary_response(&mut client).await;
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert_eq!(body, b"edited upstream reply");
}

async fn start_breakpoint_proxy() -> (Application, SocketAddr) {
    start_configured_breakpoint_proxy(AppConfig::default(), ProxyRoute::Http1).await
}

async fn start_configured_breakpoint_proxy(
    config: AppConfig,
    route: ProxyRoute,
) -> (Application, SocketAddr) {
    let app = Application::new(config).unwrap();
    let listener = app
        .start_https_tunnels(
            ProxyStartRequest {
                route,
                ..ProxyStartRequest::default()
            },
            None,
        )
        .await
        .unwrap()
        .listener
        .unwrap()
        .parse()
        .unwrap();
    (app, listener)
}

fn rule(id: &str, direction: &str, capture: &str) -> BreakpointRule {
    serde_json::from_value(serde_json::json!({
        "id": id, "name": id, "enabled": true, "mode": "every", "direction": direction,
        "capture": capture, "filter": { "mode": "all" }
    }))
    .unwrap()
}

async fn get_test_exchange(
    listener: SocketAddr,
    path: &str,
    encoding: Option<&str>,
    payload: &[u8],
) -> TcpStream {
    let coding_header = encoding.map_or_else(String::new, |coding| {
        format!("Content-Encoding: {coding}\r\n")
    });
    get_test_exchange_with_head(listener, path, "200 OK", coding_header, payload).await
}

async fn get_test_exchange_with_head(
    listener: SocketAddr,
    path: &str,
    status: &'static str,
    extra_headers: String,
    payload: &[u8],
) -> TcpStream {
    let addr = start_test_response_origin(status, extra_headers, payload).await;
    let mut client = TcpStream::connect(listener).await.unwrap();
    client
        .write_all(
            format!(
                "GET http://{addr}{path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    client
}

async fn start_test_response_origin(
    status: &'static str,
    extra_headers: String,
    payload: &[u8],
) -> SocketAddr {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = origin.local_addr().unwrap();
    let payload = payload.to_vec();
    tokio::spawn(async move {
        let (socket, _) = origin.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = Vec::new();
        loop {
            line.clear();
            let received = socket.read_until(b'\n', &mut line).await.unwrap();
            assert_ne!(received, 0);
            if line == b"\r\n" {
                break;
            }
        }
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\nETag: \"original\"\r\nContent-Digest: sha-256=:b2xk:\r\n{extra_headers}\r\n",
                    payload.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        socket.write_all(&payload).await.unwrap();
    });
    addr
}

async fn read_response(client: &mut TcpStream) -> String {
    let mut response = String::new();
    timeout(Duration::from_secs(3), client.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

async fn read_binary_response(client: &mut TcpStream) -> (String, Vec<u8>) {
    let mut headers = Vec::new();
    timeout(Duration::from_secs(3), client.read_to_end(&mut headers))
        .await
        .unwrap()
        .unwrap();
    let head_end = headers
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap()
        + 4;
    let body = headers.split_off(head_end);
    (String::from_utf8(headers).unwrap(), body)
}

async fn follow_test_response(app: &Application, path: &str) -> PausedSummary {
    let request = wait_pause(app, path).await;
    assert_eq!(request.phase, BreakpointPhaseInput::RequestHead);
    app.decide_desktop_breakpoint(
        &correlation(app, &request),
        DecisionAction::ContinueAndPauseResponse,
    )
    .unwrap();
    wait_pause(app, path).await
}

async fn follow_response_with_validators(
    app: &Application,
    listener: SocketAddr,
    path: &str,
    encoding: Option<&str>,
    body: &[u8],
) -> (TcpStream, PausedSummary) {
    let coding = encoding.map_or_else(String::new, |coding| {
        format!("Content-Encoding: {coding}\r\n")
    });
    let headers = format!("Last-Modified: {ORIGINAL_LAST_MODIFIED}\r\n{coding}");
    let client = get_test_exchange_with_head(listener, path, "200 OK", headers, body).await;
    let response = follow_test_response(app, path).await;
    assert_eq!(response.phase, BreakpointPhaseInput::ResponseMessage);
    assert_eq!(response.matched_rules, []);
    (client, response)
}

async fn assert_followed_etag_removal(app: &Application, exchange_id: &str) {
    let effects = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(detail) = app.session_detail(exchange_id)
                && detail.terminal == "completed"
            {
                break detail.header_effects;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let [effect] = effects.as_slice() else {
        panic!("expected one header edit, got {effects:?}");
    };
    assert_eq!(effect.headers.removed, ["etag"]);
    assert_eq!(effect.headers.added, ["x-reviewed"]);
    assert_eq!(effect.headers.changed, Vec::<String>::new());
}

async fn read_request_headers(socket: &mut BufReader<TcpStream>) -> String {
    let mut head = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            return head;
        }
        head.push_str(&line);
    }
}

fn correlation(app: &Application, stop: &PausedSummary) -> BreakpointCorrelation {
    BreakpointCorrelation {
        controller_id: app.breakpoint_queue_status().controller_id.unwrap(),
        decision_id: stop.decision_id,
        exchange_id: stop.exchange_id.clone(),
        phase: stop.phase,
    }
}

async fn wait_encoding_skip(
    app: &Application,
    target: &BreakpointCorrelation,
    phase: BreakpointPhaseInput,
) {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(skip) = app
                .breakpoint_queue_status()
                .skips
                .into_iter()
                .find(|skip| skip.exchange_id == target.exchange_id)
            {
                assert_eq!(skip.phase, phase);
                assert_eq!(skip.kind, BreakpointSkipKind::UnsupportedBody);
                assert_eq!(skip.matched_rules.len(), 1);
                assert_eq!(skip.matched_rules[0].id, "message");
                return;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

async fn wait_pause(app: &Application, path: &str) -> PausedSummary {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(paused) = app
                .breakpoint_queue_status()
                .paused
                .into_iter()
                .find(|paused| paused.path_and_query == path)
            {
                return paused;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("request paused")
}

async fn wait_outcome(app: &Application, decision_id: u64) -> BreakpointOutcomeKind {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(outcome) = app
                .breakpoint_queue_status()
                .outcomes
                .into_iter()
                .find(|outcome| outcome.decision_id == decision_id)
            {
                return outcome.kind;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("decision reached a terminal outcome")
}
