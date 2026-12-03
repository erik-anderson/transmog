use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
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
use transmog_session::{BreakpointMode, BreakpointRule};

use super::{BreakpointCorrelation, BreakpointOutcomeKind, BreakpointPhaseInput, PausedSummary};
use crate::{AppConfig, Application, ProxyRoute, ProxyStartRequest};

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
    let message = rule("message", "response", "message");
    let mut headers = rule("headers", "response", "head");

    for (path, encoding, follow, match_head) in [
        ("/unsupported", Some("compress"), false, true),
        ("/invalid", Some("gzip"), false, true),
        ("/complete", None, true, true),
        ("/forced-fallback", Some("gzip"), true, false),
    ] {
        headers.enabled = match_head;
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
            DecisionAction::Continue
        };
        app.decide_desktop_breakpoint(&target, action).unwrap();
        let response = read_response(&mut client).await;
        assert!(response.ends_with("\r\n\r\npayload"), "{response}");
        if let Some(encoding) = encoding {
            assert!(response.contains(&format!("content-encoding: {encoding}\r\n")));
            assert!(response.contains("x-response-note: edited\r\n"));
            wait_encoding_skip(&app, &target, BreakpointPhaseInput::ResponseMessage).await;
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
    assert_eq!(stop.phase, BreakpointPhaseInput::ResponseHead);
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
                && !page.bytes.is_empty()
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
        assert_eq!(response.phase, BreakpointPhaseInput::ResponseHead);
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

        let mut response = Vec::new();
        timeout(Duration::from_secs(3), client.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        let head_end = response
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap()
            + 4;
        let (headers, body) = response.split_at(head_end);
        let headers = std::str::from_utf8(headers).unwrap();
        assert!(headers.contains("content-encoding: gzip\r\n"));
        if edit {
            let mut decoded = Vec::new();
            flate2::read::GzDecoder::new(body)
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
async fn a_rearm_identifies_and_resolves_only_the_new_live_match() {
    let (app, listener) = start_breakpoint_proxy().await;
    let mut next = rule("next", "request", "head");
    next.mode = BreakpointMode::Next;
    let saved = app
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
    assert_eq!(stop.phase, BreakpointPhaseInput::ResponseHead);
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
    app.decide_desktop_breakpoint(&target, DecisionAction::ReplaceResponseHead { head })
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

async fn read_response(client: &mut TcpStream) -> String {
    let mut response = String::new();
    timeout(Duration::from_secs(3), client.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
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
