use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::time::Duration;

use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};
use transmog_control_model::{BreakpointSkipKind, DecisionAction, HeaderField};
use transmog_session::BreakpointRule;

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
async fn a_bodyless_response_drops_hop_by_hop_fields_after_a_head_edit() {
    let (app, listener) = start_breakpoint_proxy().await;
    app.apply_breakpoint_rules_after(&[rule("headers", "response", "head")], 30_000, || Ok(()))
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
    let stop = wait_pause(&app, path).await;
    let target = correlation(&app, &stop);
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
    let app = Application::new(AppConfig::default()).unwrap();
    let listener = app
        .start_https_tunnels(
            ProxyStartRequest {
                route: ProxyRoute::Http1,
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
