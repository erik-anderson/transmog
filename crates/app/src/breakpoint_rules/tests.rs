use std::{convert::Infallible, io::Write as _, net::SocketAddr, time::Duration};

use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt as _, Full};
use hyper::{body::Incoming, client::conn::http1::SendRequest};
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use transmog_control_model::HeaderField;
use transmog_core::intercept::HeaderChanges;

use super::*;
use crate::{
    AppConfig, BreakpointAction, BreakpointCorrelation, BreakpointPhaseInput, ProxyRoute,
    ProxyStartRequest,
};

fn rule(filter: &serde_json::Value) -> BreakpointRule {
    serde_json::from_value(serde_json::json!({
        "id": "checkout", "name": "Checkout", "enabled": true, "mode": "every",
        "direction": "both", "capture": "message", "filter": {"mode": "all", "conditions":filter}
    }))
    .unwrap()
}

async fn reopen_trace(
    app: &Application,
    folder: &std::path::Path,
    name: &str,
    format: crate::TraceSaveFormat,
) -> Application {
    let path = folder.join(name);
    app.save_traffic_trace(
        path.clone(),
        crate::TraceSaveOptions {
            format,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let reopened = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.join(format!("{name}-bodies")),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    reopened
        .import_trace(
            crate::TraceImportRequest {
                path,
                operation_id: "reopen".into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    reopened
}

#[tokio::test]
async fn saved_rules_keep_revision_and_activation_after_failed_or_stopped_edits() {
    let folder = tempfile::tempdir().unwrap();
    let prefix = folder.path().join("workspace");
    let config = || AppConfig {
        script_workspace_path: Some(prefix.clone()),
        ..AppConfig::default()
    };
    let app = Application::new(config()).unwrap();
    let original = rule(&serde_json::json!([{"field":"path","op":"is","value":"/checkout"}]));
    let (applied, accepting) = app
        .save_breakpoint_rules(0, vec![original.clone()], 120_000)
        .unwrap();
    assert!(accepting.accepting);
    assert!(app.breakpoint_queue_status().accepting);
    assert!(app.save_breakpoint_rules(0, Vec::new(), 120_000).is_err());
    assert!(app.save_breakpoint_rules(1, Vec::new(), 0).is_err());
    let lock = prefix.with_extension("breakpoints.lock");
    {
        let held = File::options().read(true).write(true).open(&lock).unwrap();
        held.try_lock().unwrap();
        let error = app.set_saved_breakpoint_pausing(false).unwrap_err();
        assert_eq!(error.category, ErrorCategory::Conflict);
        assert!(error.retryable);
        assert!(app.breakpoint_queue_status().accepting);
    }
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    assert!(app.save_breakpoint_rules(1, Vec::new(), 120_000).is_err());
    assert!(app.breakpoint_queue_status().accepting);
    assert_eq!(app.saved_breakpoint_rules().unwrap().revision, 1);
    fs::remove_dir(&lock).unwrap();
    assert_eq!(app.saved_breakpoint_rules().unwrap().rules, applied.rules);
    let (stopped, accepting) = app.set_saved_breakpoint_pausing(false).unwrap();
    assert!(!accepting.accepting);
    let mut edited = original;
    edited.name = "New checkout".into();
    edited.enabled = false;
    let (disabled, accepting) = app
        .save_breakpoint_rules(stopped.revision, vec![edited.clone()], 90_000)
        .unwrap();
    assert!(!accepting.accepting);
    edited.enabled = true;
    let (current, accepting) = app
        .save_breakpoint_rules(disabled.revision, vec![edited], 90_000)
        .unwrap();
    assert!(!accepting.accepting);
    assert!(!app.breakpoint_queue_status().accepting);
    let reopened = Application::new(config()).unwrap();
    reopened.restore_saved_breakpoint_rules().unwrap();
    assert_eq!(
        reopened.saved_breakpoint_rules().unwrap().rules,
        current.rules
    );
    assert!(!reopened.breakpoint_queue_status().enabled);
    assert!(
        reopened
            .set_saved_breakpoint_pausing(true)
            .unwrap()
            .1
            .accepting
    );
    let resumed = Application::new(config()).unwrap();
    resumed.restore_saved_breakpoint_rules().unwrap();
    let active = resumed.breakpoint_queue_status();
    assert!(active.accepting);
    resumed.restore_saved_breakpoint_rules().unwrap();
    assert_eq!(
        resumed.breakpoint_queue_status().controller_id,
        active.controller_id
    );
    resumed.shutdown().await.unwrap();
    assert!(!resumed.breakpoint_queue_status().enabled);
    resumed.restore_saved_breakpoint_rules().unwrap();
    assert!(resumed.breakpoint_queue_status().accepting);
}

#[tokio::test]
async fn rules_can_be_saved_while_another_controller_owns_breakpoints() {
    let app = Application::new(AppConfig::default()).unwrap();
    let mut rule = rule(&serde_json::json!([]));
    let (first, _) = app
        .save_breakpoint_rules(0, vec![rule.clone()], 120_000)
        .unwrap();
    app.disable_breakpoints().await;
    let external = app
        .enable_breakpoints(&crate::BreakpointSettings::default())
        .unwrap();
    rule.name = "Updated rule".into();
    let (saved, accepting) = app
        .save_breakpoint_rules(first.revision, vec![rule.clone()], 90_000)
        .unwrap();
    assert!(!accepting.accepting);
    assert!(accepting.external_controller_active);
    assert_eq!(saved.rules, [rule]);
    assert!(app.breakpoint_queue_status().external_controller_active);
    assert!(app.set_saved_breakpoint_pausing(true).is_err());
    assert_eq!(app.paused_exchanges().controller_id, external.controller_id);
    app.disable_breakpoints().await;
    let (saved, accepting) = app
        .save_breakpoint_rules(saved.revision, saved.rules, 80_000)
        .unwrap();
    assert!(!accepting.accepting);
    assert!(!accepting.external_controller_active);
    assert!(app.set_saved_breakpoint_pausing(true).unwrap().1.accepting);
    app.stop_pausing_breakpoints();
    let (saved, accepting) = app
        .save_breakpoint_rules(saved.revision, saved.rules, 70_000)
        .unwrap();
    assert!(!accepting.accepting);
    assert_eq!(
        app.saved_breakpoint_rules().unwrap().revision,
        saved.revision
    );
}

async fn origin_reply(request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let marker = request.headers().get("x-checkout").cloned().unwrap();
    let status = request.headers().get("x-status").map_or(200, |status| {
        status.to_str().unwrap().parse::<u16>().unwrap()
    });
    let coded = request.headers().contains_key("content-encoding");
    let body = request.into_body().collect().await.unwrap().to_bytes();
    if marker == "bodyless-origin" {
        let mut response = Response::builder().status(status);
        if status == 304 {
            response = response
                .header("content-encoding", "gzip")
                .header("content-type", "text/plain")
                .header("content-length", "42")
                .header("etag", "\"cached\"")
                .header("last-modified", "Wed, 21 Oct 2015 07:28:00 GMT")
                .header("content-digest", "sha-256=:b2xk:");
        }
        return Ok(response.body(Full::new(Bytes::new())).unwrap());
    }
    if marker == "preview-chunked" {
        return Ok(Response::builder()
            .header("transfer-encoding", "chunked")
            .body(Full::new(Bytes::from_static(b"confirmation")))
            .unwrap());
    }
    if coded {
        return Ok(Response::new(Full::new(body)));
    }
    let body = if marker == "preview-paired" {
        b"confirmation".to_vec()
    } else {
        body.to_vec()
    };
    let encoded = crate::inspector::encode_content(&["gzip".to_owned()], body)
        .await
        .unwrap();
    Ok(Response::builder()
        .status(status)
        .header("x-received", marker)
        .header("content-type", "application/json")
        .header("content-encoding", "gzip")
        .header("content-length", encoded.len())
        .body(Full::new(Bytes::from(encoded)))
        .unwrap())
}

async fn echo_origin() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(
                TokioIo::new(socket),
                hyper::service::service_fn(origin_reply),
            ));
        }
    });
    (addr, task)
}

async fn start_proxy(app: &Application) -> String {
    app.start_https_tunnels(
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
}

async fn client(proxy: &str) -> SendRequest<Full<Bytes>> {
    let socket = TcpStream::connect(proxy).await.unwrap();
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .unwrap();
    tokio::spawn(connection);
    sender
}

fn post(origin: SocketAddr, body: Bytes) -> Request<Full<Bytes>> {
    Request::post(format!("http://{origin}/checkout"))
        .header("host", origin.to_string())
        .header("content-type", "application/json")
        .header("x-checkout", "original")
        .header("content-length", body.len())
        .body(Full::new(body))
        .unwrap()
}

async fn wait_for_pause(app: &Application, phase: BreakpointPhaseInput) -> BreakpointCorrelation {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = app.breakpoint_queue_status();
            if let Some(row) = status.paused.iter().find(|row| row.phase == phase) {
                return BreakpointCorrelation {
                    controller_id: status.controller_id.unwrap(),
                    decision_id: row.decision_id,
                    exchange_id: row.exchange_id.clone(),
                    phase,
                };
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "Missing {phase:?} pause: {:?}",
            app.breakpoint_queue_status()
        )
    })
}

#[tokio::test]
async fn reopened_rules_pause_bodyless_responses_and_forward_new_bytes() {
    let folder = tempfile::tempdir().unwrap();
    let prefix = folder.path().join("workspace");
    let config = || AppConfig {
        script_workspace_path: Some(prefix.clone()),
        ..AppConfig::default()
    };
    let saved = Application::new(config()).unwrap();
    let mut selected = rule(&serde_json::json!([
        {"field":"path","op":"is","value":"/checkout"}
    ]));
    selected.direction = BreakpointDirection::Response;
    saved
        .save_breakpoint_rules(0, vec![selected.clone()], 120_000)
        .unwrap();
    drop(saved);

    // Books written before the pausing preference was saved already contain
    // the user's enabled selections.
    let path = prefix.with_extension("breakpoints.json");
    let mut book: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    book.as_object_mut().unwrap().remove("pauseNewMatches");
    fs::write(path, serde_json::to_vec(&book).unwrap()).unwrap();

    let app = Application::new(config()).unwrap();
    app.restore_saved_breakpoint_rules().unwrap();
    assert!(app.breakpoint_queue_status().accepting);
    assert!(app.status().listener.is_none());
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    for (status, edit) in [(304, false), (304, true), (204, true), (205, true)] {
        let mut sender = client(&proxy).await;
        let mut request = post(origin, Bytes::new());
        request
            .headers_mut()
            .insert("x-checkout", "bodyless-origin".parse().unwrap());
        request
            .headers_mut()
            .insert("x-status", http::HeaderValue::from(status));
        let forwarding = tokio::spawn(async move { sender.send_request(request).await });
        let paused = wait_for_pause(&app, BreakpointPhaseInput::ResponseMessage).await;
        let detail = app.breakpoint_detail(&paused).unwrap();
        assert!(detail.empty_response_at_headers);
        assert_eq!(detail.body_size, Some(0));
        assert_eq!(detail.wire_body_size, Some(0));
        assert_eq!(detail.body_encodings, Vec::<String>::new());
        let mut head = detail.response_head.unwrap();
        assert_eq!(head.status, status);
        if edit {
            let body = Some(b"new representation".to_vec());
            assert!(!detail.allow_test_response_body);
            assert!(
                app.decide_desktop_breakpoint(
                    &paused,
                    BreakpointAction::ReplaceResponseMessage {
                        head: None,
                        body: body.clone(),
                    }
                )
                .is_err()
            );
            head.status = 200;
            app.decide_desktop_breakpoint(
                &paused,
                BreakpointAction::ReplaceResponseMessage {
                    head: Some(head),
                    body,
                },
            )
            .unwrap();
        } else {
            app.decide_desktop_breakpoint(&paused, BreakpointAction::Continue)
                .unwrap();
        }
        let reply = tokio::time::timeout(Duration::from_secs(5), forwarding)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        check_bodyless_response_reply(reply, status, edit).await;
    }
    app.shutdown().await.unwrap();
    server.abort();
}

async fn check_bodyless_response_reply(
    reply: Response<Incoming>,
    original_status: u16,
    edited: bool,
) {
    let (head, body) = reply.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    if edited {
        assert_eq!(head.status, 200);
        assert_eq!(head.headers["content-length"], "18");
        for field in [
            "content-encoding",
            "etag",
            "last-modified",
            "content-digest",
        ] {
            assert!(!head.headers.contains_key(field), "{field}");
        }
        assert_eq!(body, "new representation");
    } else {
        assert_eq!(head.status, original_status);
        assert_eq!(head.headers["content-encoding"], "gzip");
        assert_eq!(head.headers["etag"], "\"cached\"");
        assert_eq!(body, Bytes::new());
    }
}

#[tokio::test]
async fn preview_checks_message_admission_and_counts_paired_rules_from_the_request() {
    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let mut sender = client(&proxy).await;
    for marker in ["preview-chunked", "preview-paired"] {
        let mut request = post(origin, Bytes::from_static(b"checkout"));
        request
            .headers_mut()
            .insert("x-checkout", marker.parse().unwrap());
        let reply = sender.send_request(request).await.unwrap();
        assert_eq!(
            reply.headers().contains_key("content-length"),
            marker == "preview-paired"
        );
        reply.into_body().collect().await.unwrap();
    }
    drop(sender);
    app.shutdown().await.unwrap();
    server.abort();

    let chunked_filter = serde_json::json!([
        {"field":"request-header","op":"is","name":"x-checkout","value":"preview-chunked"},
        {"field":"status","op":"is","value":"200"}
    ]);
    let mut chunked = rule(&chunked_filter);
    chunked.direction = BreakpointDirection::Response;
    let preview = app.preview_breakpoint_rule(chunked.clone()).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (0, 1));
    chunked.capture = BreakpointCapture::Head;
    let preview = app.preview_breakpoint_rule(chunked).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (1, 0));

    let mut paired = rule(&serde_json::json!([
        {"field":"request-header","op":"is","name":"x-checkout","value":"preview-paired"},
        {"field":"body-text","op":"contains","value":"confirmation"}
    ]));
    paired.mode = BreakpointMode::Next;
    let preview = app.preview_breakpoint_rule(paired.clone()).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (0, 0));
    paired.direction = BreakpointDirection::Response;
    let preview = app.preview_breakpoint_rule(paired).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (1, 0));
}

#[tokio::test]
async fn preview_distinguishes_automation_changes_that_affect_request_message_admission() {
    use transmog_automation::{
        HeaderCondition, HeaderOperation, HeaderPredicate, RequestActions, Rule, RuleMatcher,
    };

    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    let candidate = app
        .validate_automation(crate::AutomationRuleSet {
            rules: [
                ("streaming", "content-type", "text/event-stream"),
                ("unrelated", "x-preview", "changed"),
            ]
            .into_iter()
            .map(|(marker, name, value)| Rule {
                id: marker.into(),
                display_name: None,
                enabled: true,
                revision: 1,
                priority: 0,
                matcher: RuleMatcher {
                    request_headers: vec![HeaderPredicate {
                        name: "x-checkout".into(),
                        condition: HeaderCondition::Exact(marker.as_bytes().to_vec()),
                    }],
                    ..Default::default()
                },
                request: RequestActions {
                    headers: vec![HeaderOperation::set(name, value).unwrap()],
                    ..Default::default()
                },
                response: transmog_automation::ResponseActions::default(),
            })
            .collect(),
            ..Default::default()
        })
        .unwrap();
    app.activate_automation(&candidate.candidate_id).unwrap();
    let mut selected = rule(&serde_json::json!([
        {"field":"request-content-type","op":"is","value":"application/json"}
    ]));
    selected.direction = BreakpointDirection::Request;
    app.save_breakpoint_rules(0, vec![selected.clone()], 120_000)
        .unwrap();

    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let mut sender = client(&proxy).await;
    let request = move |marker: &'static str| {
        let mut request = post(origin, Bytes::from_static(b"checkout"));
        request
            .headers_mut()
            .insert("x-checkout", http::HeaderValue::from_static(marker));
        request
    };
    let forwarded = tokio::time::timeout(
        Duration::from_secs(5),
        sender.send_request(request("streaming")),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(forwarded.status(), 200);
    forwarded.into_body().collect().await.unwrap();
    let awaiting_pause =
        tokio::spawn(async move { sender.send_request(request("unrelated")).await });
    let paused = wait_for_pause(&app, BreakpointPhaseInput::RequestMessage).await;
    app.decide_desktop_breakpoint(&paused, BreakpointAction::Continue)
        .unwrap();
    let continued = awaiting_pause.await.unwrap().unwrap();
    assert_eq!(continued.status(), 200);
    continued.into_body().collect().await.unwrap();
    app.shutdown().await.unwrap();
    server.abort();

    let reopened = reopen_trace(
        &app,
        folder.path(),
        "eligibility.saz",
        crate::TraceSaveFormat::SazExtended,
    )
    .await;
    for workspace in [&app, &reopened] {
        let preview = workspace
            .preview_breakpoint_rule(selected.clone())
            .await
            .unwrap();
        assert_eq!((preview.matched, preview.unavailable), (1, 1));
        let mut head = selected.clone();
        head.capture = BreakpointCapture::Head;
        let preview = workspace.preview_breakpoint_rule(head).await.unwrap();
        assert_eq!((preview.matched, preview.unavailable), (2, 0));
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn saved_preview_does_not_use_request_bytes_from_before_a_body_edit() {
    use crate::TraceSaveFormat::{Native, SazExtended, SazStrict};
    use transmog_automation::{RequestActions, Rule, RuleMatcher};

    let folder = tempfile::tempdir().unwrap();
    let config = |name| AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join(name),
        )),
        ..Default::default()
    };
    let app = Application::new(config("live")).unwrap();
    let candidate = app
        .validate_automation(crate::AutomationRuleSet {
            rules: vec![Rule {
                id: "request-body-editor".into(),
                display_name: None,
                enabled: true,
                revision: 1,
                priority: 0,
                matcher: RuleMatcher {
                    path_prefix: Some("/checkout".into()),
                    ..Default::default()
                },
                request: RequestActions {
                    replace_body: Some(b"replaced".to_vec()),
                    allow_non_idempotent_body_replacement: true,
                    ..Default::default()
                },
                response: transmog_automation::ResponseActions::default(),
            }],
            ..Default::default()
        })
        .unwrap();
    app.activate_automation(&candidate.candidate_id).unwrap();
    let recording_path = folder.path().join("recording.tmcap");
    app.start_capture(crate::CaptureStartRequest {
        path: recording_path.clone(),
        password: None,
        include_network_context: false,
        max_file_bytes: u64::MAX,
        retain_body_samples: true,
        redact_sensitive_headers: false,
    })
    .await
    .unwrap();
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let mut sender = client(&proxy).await;
    for (path, expected) in [("/checkout", b"replaced"), ("/control", b"original")] {
        let mut request = post(origin, Bytes::from_static(b"original"));
        *request.uri_mut() = format!("http://{origin}{path}").parse().unwrap();
        let response = sender.send_request(request).await.unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            crate::inspector::decode_content_with_limit(&["gzip".into()], bytes.to_vec(), 1024)
                .await
                .unwrap(),
            expected.as_slice()
        );
    }
    drop(sender);
    app.stop_capture().await.unwrap();
    app.shutdown().await.unwrap();
    server.abort();

    let mut selected = rule(&serde_json::json!([
        {"field":"body-text","op":"contains","value":"original"}
    ]));
    selected.direction = BreakpointDirection::Request;
    let check = async |workspace: &Application| {
        let preview = workspace
            .preview_breakpoint_rule(selected.clone())
            .await
            .unwrap();
        assert_eq!((preview.matched, preview.unavailable), (1, 1));
        assert!(preview.examples[0].url.ends_with("/control"));
    };
    check(&app).await;
    let direct = Application::new(config("direct")).unwrap();
    direct
        .import_trace(
            crate::TraceImportRequest {
                path: recording_path,
                operation_id: "recorded".into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    check(&direct).await;
    for (name, format) in [
        ("copy.tmcap", Native),
        ("strict.saz", SazStrict),
        ("extended.saz", SazExtended),
    ] {
        let reopened = reopen_trace(&app, folder.path(), name, format).await;
        check(&reopened).await;
    }
}

#[tokio::test]
async fn preview_excludes_automation_short_circuits_in_live_and_saved_traffic() {
    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        response_asset_root: Some(folder.path().join("responses")),
        ..AppConfig::default()
    })
    .unwrap();
    let asset = app
        .create_response_asset(crate::AuthoredResponseAsset {
            id: "automatic-checkout".into(),
            revision: 1,
            status: 202,
            headers: transmog_core::HeaderBlock::new(),
            body: b"returned by automation".to_vec(),
            media_type: Some("text/plain".into()),
        })
        .unwrap();
    let candidate = app
        .validate_automation(crate::AutomationRuleSet {
            rules: vec![transmog_automation::Rule {
                id: "automatic-checkout".into(),
                display_name: None,
                enabled: true,
                revision: 1,
                priority: 0,
                matcher: transmog_automation::RuleMatcher {
                    path_prefix: Some("/checkout".into()),
                    ..Default::default()
                },
                request: transmog_automation::RequestActions {
                    response_asset: Some(asset.asset_ref()),
                    ..Default::default()
                },
                response: transmog_automation::ResponseActions::default(),
            }],
            ..Default::default()
        })
        .unwrap();
    app.activate_automation(&candidate.candidate_id).unwrap();

    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = start_proxy(&app).await;
    let mut sender = client(&proxy).await;
    let request = post(origin.local_addr().unwrap(), Bytes::from_static(b"cart"));
    let reply = tokio::time::timeout(Duration::from_secs(5), sender.send_request(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.status(), 202);
    reply.into_body().collect().await.unwrap();
    drop(sender);
    app.shutdown().await.unwrap();

    let mut selected = rule(&serde_json::json!([{"field":"path","op":"is","value":"/checkout"}]));
    selected.capture = BreakpointCapture::Head;
    let preview = app.preview_breakpoint_rule(selected.clone()).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (0, 0));
    selected.direction = BreakpointDirection::Response;
    let preview = app.preview_breakpoint_rule(selected.clone()).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (0, 0));

    // The saved capture retains the automation decision that ended admission.
    let path = folder.path().join("copy.tmcap");
    app.save_traffic_trace(path.clone(), crate::TraceSaveOptions::default())
        .await
        .unwrap();
    let reopened = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("reopened"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    reopened
        .import_trace(
            crate::TraceImportRequest {
                path,
                operation_id: "reopen".into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    let preview = reopened
        .preview_breakpoint_rule(selected.clone())
        .await
        .unwrap();
    assert_eq!((preview.matched, preview.unavailable), (0, 0));
    selected.direction = BreakpointDirection::Request;
    let preview = reopened.preview_breakpoint_rule(selected).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (0, 0));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn preview_distinguishes_known_empty_http2_requests_from_unknown_streams() {
    use crate::TraceSaveFormat::{Native, SazExtended, SazStrict};
    use transmog_core::{
        ClientIdentity, ConnectionId, HeaderBlock, HttpLegVersion, RequestHead, ResponseHead,
        SessionId, SessionMetadata, StreamId, Target,
        intercept::{CompletedExchange, ExchangeMetadata},
        observe::{ObserverEvent, ObserverEventKind},
        performance::{PerformanceEvidence, ProtocolObservation},
    };

    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("bodies"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    let head = RequestHead {
        method: "GET".into(),
        target: Target {
            scheme: "https".into(),
            authority: "example.test".into(),
            host: "example.test".into(),
            port: 443,
            path: "/".into(),
            query: None,
        },
        headers: HeaderBlock::default(),
        source_version: HttpLegVersion::Http2,
    };
    let mut metadata = ExchangeMetadata::from_session(
        &SessionMetadata {
            session_id: SessionId(1),
            downstream_connection_id: ConnectionId(1),
            stream_id: StreamId(1),
            client_addr: "127.0.0.1:1000".parse().unwrap(),
            client_identity: ClientIdentity::default(),
            proxy_addr: "127.0.0.1:2000".parse().unwrap(),
            ingress_version: head.source_version,
            egress_version: None,
        },
        head.target.clone(),
    );
    metadata.client_body_length = Some(0);
    let metadata = Arc::new(metadata);
    let catalog = app.service.catalog();
    let recording_path = folder.path().join("recorded.tmcap");
    app.start_capture(crate::CaptureStartRequest {
        password: None,
        include_network_context: false,
        path: recording_path.clone(),
        max_file_bytes: u64::MAX,
        retain_body_samples: false,
        redact_sensitive_headers: false,
    })
    .await
    .unwrap();
    let response = ResponseHead {
        status: 200,
        headers: HeaderBlock::default(),
        source_version: HttpLegVersion::Http2,
    };
    let events = [
        ObserverEventKind::ExchangeStarted {
            metadata: Arc::clone(&metadata),
        },
        ObserverEventKind::RequestHeadObserved {
            boundary: ExchangeBoundary::ClientRequest,
            head: head.clone(),
        },
        ObserverEventKind::ResponseHeadObserved {
            boundary: ExchangeBoundary::UpstreamResponse,
            head: response.clone(),
            ended_at_headers: true,
        },
        ObserverEventKind::Performance(PerformanceEvidence {
            protocols: ["client-request", "upstream-response"]
                .map(|boundary| ProtocolObservation {
                    boundary: boundary.into(),
                    version: "HTTP/2".into(),
                    reason: None,
                })
                .to_vec(),
            ..Default::default()
        }),
        ObserverEventKind::Completed(CompletedExchange {
            metadata: Arc::clone(&metadata),
            request_head: head,
            response_head: response,
        }),
    ];
    for (sequence, kind) in (1..).zip(events) {
        let event = ObserverEvent {
            exchange_id: metadata.exchange_id,
            sequence,
            kind,
        };
        catalog.apply(event.clone());
        app.service.capture().record(event).await;
    }
    app.stop_capture().await.unwrap();

    let mut selected = rule(&serde_json::json!([{"field":"body-size","op":"is","value":"0"}]));
    selected.direction = BreakpointDirection::Request;
    let compiled = selected.compile().unwrap();
    let mut snapshot = catalog.get_metadata(metadata.exchange_id).unwrap();
    let (matched, _) = preview_snapshot(&app, &snapshot, &selected, &compiled, None).await;
    assert_eq!(matched, BreakpointMatch::Match);
    let mut prepared = snapshot.clone();
    crate::composer_response::mark_prepared_request(&mut prepared);
    let (prepared_match, _) = preview_snapshot(&app, &prepared, &selected, &compiled, None).await;
    assert_eq!(prepared_match, BreakpointMatch::NoMatch);

    snapshot.imported = true;
    Arc::make_mut(&mut snapshot.metadata).client_body_length = None;
    let (imported, _) = preview_snapshot(&app, &snapshot, &selected, &compiled, None).await;
    assert_eq!(imported, BreakpointMatch::Unknown);

    snapshot.imported = false;
    let (streamed, _) = preview_snapshot(&app, &snapshot, &selected, &compiled, None).await;
    assert_eq!(streamed, BreakpointMatch::Unknown);

    Arc::make_mut(&mut snapshot.metadata).client_body_length = Some(0);
    snapshot.terminal = None;
    let (incomplete, _) = preview_snapshot(&app, &snapshot, &selected, &compiled, None).await;
    assert_eq!(incomplete, BreakpointMatch::Unknown);

    let mut head_snapshot = catalog.get_metadata(metadata.exchange_id).unwrap();
    let request_head = &mut head_snapshot.request_heads[0].head;
    request_head.method = "HEAD".into();
    request_head
        .headers
        .push(transmog_core::HeaderField::try_new("Connection", "close").unwrap());
    let mut response_rule = selected.clone();
    response_rule.direction = BreakpointDirection::Response;
    let response_filter = response_rule.compile().unwrap();
    let result =
        preview_snapshot(&app, &head_snapshot, &response_rule, &response_filter, None).await;
    assert_eq!(result.0, BreakpointMatch::Match);
    Arc::make_mut(&mut head_snapshot.metadata).ingress_version = HttpLegVersion::Http1;
    let result =
        preview_snapshot(&app, &head_snapshot, &response_rule, &response_filter, None).await;
    assert_eq!(result.0, BreakpointMatch::Unknown);
    head_snapshot
        .performance
        .transports
        .push(transmog_core::performance::TransportObservation {
            leg: "client".into(),
            shared: false,
            ..Default::default()
        });
    let result =
        preview_snapshot(&app, &head_snapshot, &response_rule, &response_filter, None).await;
    assert_eq!(result.0, BreakpointMatch::Match);

    for (name, format) in [
        ("roundtrip.tmcap", Native),
        ("strict.saz", SazStrict),
        ("extended.saz", SazExtended),
    ] {
        let reopened = reopen_trace(&app, folder.path(), name, format).await;
        let preview = reopened
            .preview_breakpoint_rule(selected.clone())
            .await
            .unwrap();
        assert_eq!((preview.matched, preview.unavailable), (1, 0), "{name}");
        let catalog = reopened.service.catalog();
        let (_, id) = catalog.ordered_ids(None, None, false, 1)[0];
        assert_eq!(
            catalog
                .get_metadata(id)
                .unwrap()
                .metadata
                .client_body_length,
            Some(0)
        );
    }

    let recorded = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("recorded"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    recorded
        .import_trace(
            crate::TraceImportRequest {
                path: recording_path,
                operation_id: "recorded".into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    for direction in [BreakpointDirection::Request, BreakpointDirection::Response] {
        selected.direction = direction;
        let preview = recorded
            .preview_breakpoint_rule(selected.clone())
            .await
            .unwrap();
        assert_eq!(
            (preview.matched, preview.unavailable),
            (1, 0),
            "{direction:?}"
        );
    }
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "tests both hook directions with the same captured exchange"
)]
async fn preview_checks_body_changes_between_the_capture_and_the_pause() {
    use transmog_core::intercept::BodyEditReport;
    use transmog_session::BreakpointFilterMode;

    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let mut sender = client(&proxy).await;
    let response = sender
        .send_request(post(origin, Bytes::from_static(b"checkout")))
        .await
        .unwrap();
    response.into_body().collect().await.unwrap();
    drop(sender);
    let catalog = app.service.catalog();
    let mut snapshot = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, id)) = catalog.ordered_ids(None, None, true, 1).pop()
                && let Some(snapshot) = catalog.get_metadata(id)
                && matches!(snapshot.terminal, Some(SessionTerminal::Completed(_)))
                && retained_body(&app, id, ExchangeBoundary::ClientRequest)
                    .await
                    .is_some()
                && retained_body(&app, id, ExchangeBoundary::UpstreamResponse)
                    .await
                    .is_some()
            {
                break snapshot;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the fixture should retain both complete bodies");
    app.shutdown().await.unwrap();
    server.abort();

    let mut selected = rule(&serde_json::json!([{"field":"body-size","op":"is","value":"8"}]));
    let mut head_selected = rule(&serde_json::json!([
        {"field":"path","op":"is","value":"/checkout"},
        {"field":"body-size","op":"is","value":"8"}
    ]));
    head_selected.filter.mode = BreakpointFilterMode::Any;
    let result = async |rule: &BreakpointRule, snapshot: &SessionSnapshot| {
        let compiled = rule.compile().unwrap();
        preview_snapshot(&app, snapshot, rule, &compiled, None)
            .await
            .0
    };
    for (direction, phase, before, after) in [
        (BreakpointDirection::Request, HookPhase::RequestBody, 0, 2),
        (BreakpointDirection::Response, HookPhase::ResponseBody, 2, 0),
    ] {
        selected.direction = direction;
        head_selected.direction = direction;
        let plan = |id, position, kind| preview_body_plan(id, position, phase, kind);
        let control = plan(
            transmog_session::INTERACTIVE_CONTROL_HOOK_ID,
            1,
            BodyPlanKind::Buffer,
        );
        snapshot.hook_effects = vec![
            control.clone(),
            plan("body-editor", after, BodyPlanKind::Replace),
        ];
        assert_eq!(result(&selected, &snapshot).await, BreakpointMatch::Match);
        snapshot.hook_effects = vec![
            control.clone(),
            plan("body-editor", before, BodyPlanKind::Replace),
        ];
        assert_eq!(result(&selected, &snapshot).await, BreakpointMatch::Unknown);
        assert_eq!(
            result(&head_selected, &snapshot).await,
            BreakpointMatch::Match
        );

        let buffer = plan("body-editor", before, BodyPlanKind::Buffer);
        let report = BodyEditReport {
            outcome: "unchanged".into(),
            matches: Some(0),
            replacements: 0,
            before_bytes: Some(8),
            after_bytes: Some(8),
            before_sha256: Some("0".repeat(64)),
            after_sha256: Some("0".repeat(64)),
        };
        let unchanged = HookEffect {
            sequence: 2,
            action: HookEffectAction::BodyEdit(report.clone()),
            changed: false,
            ..buffer.clone()
        };
        snapshot.hook_effects = vec![control.clone(), buffer, unchanged.clone()];
        assert_eq!(result(&selected, &snapshot).await, BreakpointMatch::Match);
        snapshot.hook_effects = vec![
            control,
            HookEffect {
                action: HookEffectAction::BodyEdit(BodyEditReport {
                    outcome: "applied".into(),
                    replacements: 1,
                    after_sha256: Some("1".repeat(64)),
                    ..report
                }),
                changed: true,
                ..unchanged
            },
        ];
        assert_eq!(result(&selected, &snapshot).await, BreakpointMatch::Unknown);
    }
}

fn preview_body_plan(
    id: &str,
    position: usize,
    phase: HookPhase,
    kind: BodyPlanKind,
) -> HookEffect {
    use transmog_core::intercept::{BodyRepresentation, InterceptorId, InterceptorIdentity};

    HookEffect {
        sequence: 1,
        interceptor: InterceptorIdentity {
            id: InterceptorId::new(id),
            name: Arc::from(id),
            chain_position: position,
        },
        phase,
        action: HookEffectAction::BodyPlan {
            kind,
            representation: BodyRepresentation::Neutral,
            buffer_limit: None,
            replacement_bytes: None,
        },
        changed: true,
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // The wire exchange, decision, and saved preview share this fixture.
async fn empty_http2_response_can_pause_without_a_content_length_header() {
    use std::{
        future::Future as _,
        pin::Pin,
        task::{Context, Poll},
    };

    use http_body_util::{Either, Empty};
    use hyper::body::{Body, Frame};
    use hyper_util::rt::TokioExecutor;

    use crate::TraceSaveFormat::{Native, SazExtended};

    struct DelayedEmpty(tokio::sync::oneshot::Receiver<()>);

    impl Body for DelayedEmpty {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            Pin::new(&mut self.0).poll(cx).map(|_| None)
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    let (release, delayed_end) = tokio::sync::oneshot::channel();
    let delayed_end = Mutex::new(Some(delayed_end));
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let service = hyper::service::service_fn(move |request: Request<Incoming>| {
            let body = if request.uri().path() == "/delayed" {
                Either::Right(DelayedEmpty(delayed_end.lock().unwrap().take().unwrap()))
            } else {
                Either::Left(Empty::<Bytes>::new())
            };
            async move { Ok::<_, Infallible>(Response::new(body)) }
        });
        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(socket), service)
            .await;
    });
    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("bodies"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    let proxy = app
        .start_https_tunnels(
            ProxyStartRequest {
                route: ProxyRoute::Http2,
                ..ProxyStartRequest::default()
            },
            None,
        )
        .await
        .unwrap()
        .listener
        .unwrap();
    let mut selected = rule(&serde_json::json!([
        {"field":"status","op":"is","value":"200"},
        {"field":"body-size","op":"is","value":"0"}
    ]));
    selected.direction = BreakpointDirection::Response;
    app.save_breakpoint_rules(0, vec![selected.clone()], 120_000)
        .unwrap();

    let mut sender = client(&proxy).await;
    let request = |path| {
        Request::get(format!("http://{origin}/{path}"))
            .header("host", origin.to_string())
            .body(Full::new(Bytes::new()))
            .unwrap()
    };
    let pending = tokio::spawn(sender.send_request(request("empty")));
    let pause = wait_for_pause(&app, BreakpointPhaseInput::ResponseMessage).await;
    let detail = app.breakpoint_detail(&pause).unwrap();
    assert_eq!(detail.body_hex.as_deref(), Some(""));
    let mut head = detail.response_head.unwrap();
    assert!(
        head.headers
            .iter()
            .all(|field| !field.name.eq_ignore_ascii_case("content-length"))
    );
    head.status = 202;
    app.decide_desktop_breakpoint(
        &pause,
        BreakpointAction::ReplaceResponseMessage {
            head: Some(head),
            body: Some(b"added".to_vec()),
        },
    )
    .unwrap();
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        "added"
    );

    let response = tokio::time::timeout(
        Duration::from_secs(5),
        sender.send_request(request("delayed")),
    )
    .await
    .expect("an open response stream should forward its headers without a pause")
    .unwrap();
    assert_eq!(app.breakpoint_queue_status().paused, []);
    release.send(()).unwrap();
    assert!(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty()
    );
    drop(sender);
    app.shutdown().await.unwrap();
    server.abort();

    let preview = app.preview_breakpoint_rule(selected.clone()).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (1, 1));

    for (name, format) in [("roundtrip.tmcap", Native), ("extended.saz", SazExtended)] {
        let reopened = reopen_trace(&app, folder.path(), name, format).await;
        let preview = reopened
            .preview_breakpoint_rule(selected.clone())
            .await
            .unwrap();
        assert_eq!((preview.matched, preview.unavailable), (1, 1), "{name}");
    }

    assert_response_message_eligibility_after_edit(&app, &selected, &pause.exchange_id).await;
}

#[tokio::test]
async fn saz_preview_keeps_the_original_body_bearing_response_head() {
    use crate::TraceSaveFormat::{Native, SazExtended, SazStrict};

    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let mut sender = client(&proxy).await;
    let mut original = rule(&serde_json::json!([{"field":"status","op":"is","value":"200"}]));
    original.direction = BreakpointDirection::Response;
    app.save_breakpoint_rules(0, vec![original.clone()], 120_000)
        .unwrap();
    let pending = tokio::spawn(sender.send_request(post(origin, Bytes::from_static(b"original"))));
    let pause = wait_for_pause(&app, BreakpointPhaseInput::ResponseMessage).await;
    let mut head = app
        .breakpoint_detail(&pause)
        .unwrap()
        .response_head
        .unwrap();
    head.status = 503;
    app.decide_desktop_breakpoint(
        &pause,
        BreakpointAction::ReplaceResponseMessage {
            head: Some(head),
            body: Some(b"edited".to_vec()),
        },
    )
    .unwrap();
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.status(), 503);
    response.into_body().collect().await.unwrap();
    drop(sender);
    app.shutdown().await.unwrap();
    server.abort();

    original.capture = BreakpointCapture::Head;
    let mut edited = rule(&serde_json::json!([{"field":"status","op":"is","value":"503"}]));
    edited.direction = BreakpointDirection::Response;
    edited.capture = BreakpointCapture::Head;
    let mut body = rule(&serde_json::json!([{"field":"body-text","op":"is","value":"edited"}]));
    body.direction = BreakpointDirection::Response;
    for (name, format, expectations) in [
        ("native.tmcap", Native, [(1, 0), (0, 0), (0, 0)]),
        ("extended.saz", SazExtended, [(1, 0), (0, 0), (0, 1)]),
        ("strict.saz", SazStrict, [(0, 1), (0, 1), (0, 1)]),
    ] {
        let reopened = reopen_trace(&app, folder.path(), name, format).await;
        for (rule, expected) in [&original, &edited, &body].into_iter().zip(expectations) {
            let result = reopened
                .preview_breakpoint_rule(rule.clone())
                .await
                .unwrap();
            assert_eq!(
                (result.matched, result.unavailable),
                expected,
                "{name}: {rule:?}"
            );
        }
        if format == SazStrict {
            let reopened =
                reopen_trace(&reopened, folder.path(), "strict-copy.tmcap", Native).await;
            let result = reopened
                .preview_breakpoint_rule(edited.clone())
                .await
                .unwrap();
            assert_eq!((result.matched, result.unavailable), (0, 1));
        }
    }
}

#[tokio::test]
async fn extended_saz_preview_keeps_an_imported_flat_response_head() {
    use crate::TraceSaveFormat::{SazExtended, SazStrict};

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("response.har");
    fs::write(
        &path,
        br#"{"log":{"version":"1.2","entries":[{
            "startedDateTime":"2026-01-01T00:00:00Z","time":1,
            "request":{"method":"GET","url":"https://example.test/response",
                       "httpVersion":"HTTP/1.1","headers":[]},
            "response":{"status":200,"httpVersion":"HTTP/1.1",
                        "headers":[{"name":"Content-Length","value":"005"}],
                        "content":{"size":5,"mimeType":"text/plain","text":"hello"}}
        }]}}"#,
    )
    .unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    app.import_trace(
        crate::TraceImportRequest {
            path,
            operation_id: "flat-response".into(),
            password: None,
            max_file_bytes: u64::MAX,
        },
        Arc::new(|_| {}),
    )
    .await
    .unwrap();

    let mut selected = rule(&serde_json::json!([
        {"field":"status","op":"is","value":"200"},
        {"field":"response-header","name":"content-length","op":"is","value":"005"}
    ]));
    selected.direction = BreakpointDirection::Response;
    selected.capture = BreakpointCapture::Head;
    let preview_counts = async |app: &Application| {
        let preview = app.preview_breakpoint_rule(selected.clone()).await.unwrap();
        (preview.matched, preview.unavailable)
    };
    assert_eq!(preview_counts(&app).await, (1, 0));

    let extended = reopen_trace(&app, folder.path(), "extended.saz", SazExtended).await;
    assert_eq!(preview_counts(&extended).await, (1, 0));

    let strict = reopen_trace(&app, folder.path(), "strict.saz", SazStrict).await;
    assert_eq!(preview_counts(&strict).await, (0, 1));
    let promoted = reopen_trace(&strict, folder.path(), "promoted.saz", SazExtended).await;
    assert_eq!(preview_counts(&promoted).await, (0, 1));
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "checks the same exact and normalized bodies across archive formats"
)]
async fn preview_uses_the_retained_charset_without_assuming_the_original_body_size() {
    use crate::TraceSaveFormat::{Har, Native, SazExtended};
    const UTF16: &str = "text/plain; charset=utf-16le";
    const XML_UTF16: &str = "text/xml; charset=utf-16le";
    const MARKDOWN_UTF16: &str = "text/markdown; charset=utf-16le";
    const QUOTED_PARAMETER: &str =
        r#"text/plain; name="draft; charset=utf-8; name"; charset=utf-16le"#;
    const UTF8: &str = "text/plain; charset=utf-8";

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("response.har");
    fs::write(
        &path,
        r#"{"log":{"version":"1.2","entries":[{
            "startedDateTime":"2026-01-01T00:00:00Z","time":1,
            "request":{"method":"POST","url":"https://example.test/response",
                       "httpVersion":"HTTP/1.1","bodySize":6,
                       "headers":[{"name":"Content-Length","value":"6"},
                                  {"name":"Content-Type","value":"text/plain; charset=utf-16le"}],
                       "postData":{"mimeType":"text/html; charset=utf-16le","text":"abé"}},
            "response":{"status":200,"httpVersion":"HTTP/1.1","bodySize":6,
                        "headers":[{"name":"Content-Length","value":"6"},
                                   {"name":"Content-Type","value":"text/plain; charset=utf-16le"}],
                        "content":{"mimeType":"text/plain; charset=utf-16le","text":"abé"}}
        },{
            "startedDateTime":"2026-01-01T00:00:01Z","time":1,
            "request":{"method":"POST","url":"https://example.test/binary",
                       "httpVersion":"HTTP/1.1","bodySize":6,
                       "headers":[{"name":"Content-Length","value":"6"},
                                  {"name":"Content-Type","value":"text/plain; charset=utf-16le"}],
                       "_transmogBodyBase64":"YQBiAOkA",
                       "postData":{"mimeType":"application/json","text":"ignored text"}},
            "response":{"status":200,"httpVersion":"HTTP/1.1","bodySize":6,
                        "headers":[{"name":"Content-Length","value":"6"},
                                   {"name":"Content-Type","value":"text/plain; name=\"draft; charset=utf-8; name\"; charset=utf-16le"}],
                        "content":{"mimeType":"text/plain; name=\"draft; charset=utf-8; name\"; charset=utf-16le",
                                   "encoding":"base64","size":6,"text":"YQBiAOkA"}}
        },{
            "startedDateTime":"2026-01-01T00:00:02Z","time":1,
            "request":{"method":"GET","url":"https://example.test/utf8",
                       "httpVersion":"HTTP/1.1","bodySize":0,"headers":[]},
            "response":{"status":200,"httpVersion":"HTTP/1.1","bodySize":7,
                        "headers":[{"name":"Content-Length","value":"7"},
                                   {"name":"Content-Type","value":"text/plain; charset=utf-8"}],
                        "content":{"mimeType":"text/plain; charset=utf-8","size":7,"text":"abé"}}
        },{
            "startedDateTime":"2026-01-01T00:00:03Z","time":1,
            "request":{"method":"POST","url":"https://example.test/empty",
                       "httpVersion":"HTTP/1.1","bodySize":2,
                       "headers":[{"name":"Content-Length","value":"2"}],
                       "postData":{"mimeType":"application/json; charset=utf-16le","text":""}},
            "response":{"status":200,"httpVersion":"HTTP/1.1","bodySize":2,
                        "headers":[{"name":"Content-Length","value":"2"},
                                   {"name":"Content-Type","value":"text/plain; charset=utf-16le"}],
                        "content":{"mimeType":"application/xml; charset=utf-16le","size":0,"text":""}}
        },{
            "startedDateTime":"2026-01-01T00:00:04Z","time":1,
            "request":{"method":"POST","url":"https://example.test/malformed-type",
                       "httpVersion":"HTTP/1.1","bodySize":6,
                       "headers":[{"name":"Content-Length","value":"6"},
                                  {"name":"Content-Type","value":"text/xml; charset=utf-16le"}],
                       "postData":{"mimeType":"text/\u0000plain","text":"abé"}},
            "response":{"status":200,"httpVersion":"HTTP/1.1","bodySize":6,
                        "headers":[{"name":"Content-Length","value":"6"},
                                   {"name":"Content-Type","value":"text/markdown; charset=utf-16le"}],
                        "content":{"mimeType":"text/\u0000plain","text":"abé"}}
        },{
            "startedDateTime":"2026-01-01T00:00:05Z","time":1,
            "request":{"method":"POST","url":"https://example.test/malformed-type-grammar",
                       "httpVersion":"HTTP/1.1","bodySize":6,
                       "headers":[{"name":"Content-Length","value":"6"},
                                  {"name":"Content-Type","value":"text/xml; charset=utf-16le"}],
                       "postData":{"mimeType":"garbage","text":"abé"}},
            "response":{"status":200,"httpVersion":"HTTP/1.1","bodySize":6,
                        "headers":[{"name":"Content-Length","value":"6"},
                                   {"name":"Content-Type","value":"text/markdown; charset=utf-16le"}],
                        "content":{"mimeType":"text/plain/extra","text":"abé"}}
        }]}}"#,
    )
    .unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("transcoded-bodies"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    app.import_trace(
        crate::TraceImportRequest {
            path,
            operation_id: "transcoded-response".into(),
            password: None,
            max_file_bytes: u64::MAX,
        },
        Arc::new(|_| {}),
    )
    .await
    .unwrap();

    let check = async |workspace: &Application| {
        for (condition, expected) in [
            (
                serde_json::json!({"field":"body-text","op":"is","value":"abé"}),
                (1, 0),
            ),
            (
                serde_json::json!({"field":"body-size","op":"is","value":"6"}),
                (0, 1),
            ),
            (
                serde_json::json!({"field":"body-size","op":"is","value":"4","negate":true}),
                (0, 1),
            ),
        ] {
            for (path, content_type, response_expected) in [
                ("/response", UTF16, expected),
                ("/binary", QUOTED_PARAMETER, (1, 0)),
                ("/utf8", UTF8, expected),
                ("/malformed-type", MARKDOWN_UTF16, expected),
            ] {
                let mut selected = rule(&serde_json::json!([
                    {"field":"path","op":"is","value":path},
                    {"field":"response-header","name":"content-type","op":"is","value":content_type},
                    condition,
                ]));
                selected.direction = BreakpointDirection::Response;
                let result = workspace.preview_breakpoint_rule(selected).await.unwrap();
                assert_eq!(
                    (result.matched, result.unavailable),
                    response_expected,
                    "{path} response: {condition}"
                );
            }
            for (path, content_type, request_expected) in [
                ("/response", UTF16, expected),
                ("/binary", UTF16, (1, 0)),
                ("/malformed-type", XML_UTF16, expected),
            ] {
                let mut selected = rule(&serde_json::json!([
                    {"field":"path","op":"is","value":path},
                    {"field":"request-header","name":"content-type","op":"is","value":content_type},
                    condition,
                ]));
                selected.direction = BreakpointDirection::Request;
                let result = workspace.preview_breakpoint_rule(selected).await.unwrap();
                assert_eq!(
                    (result.matched, result.unavailable),
                    request_expected,
                    "{path}: {condition}"
                );
            }
        }
        for (condition, expected) in [
            (
                serde_json::json!({"field":"body-text","op":"is","value":""}),
                (1, 0),
            ),
            (
                serde_json::json!({"field":"body-size","op":"is","value":"0"}),
                (0, 1),
            ),
        ] {
            let mut selected = rule(&serde_json::json!([
                {"field":"path","op":"is","value":"/empty"},
                condition,
            ]));
            for direction in [BreakpointDirection::Request, BreakpointDirection::Response] {
                selected.direction = direction;
                let result = workspace
                    .preview_breakpoint_rule(selected.clone())
                    .await
                    .unwrap();
                assert_eq!(
                    (result.matched, result.unavailable),
                    expected,
                    "{direction:?}: {condition}"
                );
            }
        }
        let snapshots = workspace.service.catalog().project_retained(Clone::clone);
        let snapshot = |path: &str| {
            snapshots
                .iter()
                .find(|snapshot| snapshot.metadata.original_target.as_target().path == path)
                .unwrap()
        };
        let store = workspace.body_store().unwrap();
        for (path, boundary, media_type, charset) in [
            ("/response", "client-request", "text/html", "utf-8"),
            ("/binary", "client-request", "text/plain", "utf-16le"),
            ("/malformed-type", "client-request", "text/xml", "utf-8"),
            (
                "/malformed-type",
                "client-response",
                "text/markdown",
                "utf-8",
            ),
            (
                "/malformed-type-grammar",
                "client-request",
                "text/xml",
                "utf-8",
            ),
            (
                "/malformed-type-grammar",
                "client-response",
                "text/markdown",
                "utf-8",
            ),
        ] {
            let bodies = store.metadata(snapshot(path).exchange_id);
            let body = bodies
                .iter()
                .find(|body| body.boundary == boundary)
                .unwrap();
            assert_eq!(body.media_type.as_deref(), Some(media_type));
            assert_eq!(body.charset.as_deref(), Some(charset));
        }

        let empty = snapshot("/empty");
        let request = &empty.request_heads[0].head;
        let response = &empty.response_heads[0].head;
        assert!(request.headers.values("content-type").next().is_none());
        assert_eq!(
            response.headers.values("content-type").next(),
            Some(UTF16.as_bytes())
        );
        let bodies = store.metadata(empty.exchange_id);
        for (boundary, media_type) in [
            ("client-request", "application/json"),
            ("client-response", "application/xml"),
        ] {
            let body = bodies
                .iter()
                .find(|body| body.boundary == boundary)
                .unwrap();
            assert_eq!(body.media_type.as_deref(), Some(media_type));
            assert_eq!(body.charset.as_deref(), Some("utf-8"));
            assert_eq!(body.retained_bytes, 0);
        }
    };
    check(&app).await;
    for (name, format) in [
        ("transcoded.tmcap", Native),
        ("transcoded.saz", SazExtended),
        ("transcoded.har", Har),
    ] {
        let reopened = reopen_trace(&app, folder.path(), name, format).await;
        check(&reopened).await;
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Compare source and reopened evidence from the same wire fixture.
async fn saz_preview_keeps_projected_and_redacted_request_evidence_honest() {
    use crate::TraceSaveFormat::{SazExtended, SazStrict};

    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    app.service.set_redact_sensitive_headers(true);
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let mut sender = client(&proxy).await;
    let body = crate::inspector::encode_content(&["gzip".into()], b"checkout".to_vec())
        .await
        .unwrap();
    let chunked = Request::post(format!("http://{origin}/chunked"))
        .header("host", origin.to_string())
        .header("x-checkout", "chunked")
        .header("transfer-encoding", "chunked")
        .header("content-encoding", "gzip")
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    let mut redacted = post(origin, Bytes::from_static(b"checkout"));
    redacted
        .headers_mut()
        .insert("cookie", "checkout=hidden".parse().unwrap());
    for request in [chunked, redacted] {
        sender
            .send_request(request)
            .await
            .unwrap()
            .into_body()
            .collect()
            .await
            .unwrap();
    }
    drop(sender);
    app.shutdown().await.unwrap();
    server.abort();

    let check = async |workspace: &Application, strict: bool| {
        for (path, condition, expected) in [
            (
                "/chunked",
                serde_json::json!({"field":"request-header","op":"present","name":"Transfer-Encoding"}),
                (1, 0),
            ),
            (
                "/chunked",
                serde_json::json!({"field":"request-header","op":"present","name":"Content-Length"}),
                (0, 0),
            ),
            (
                "/checkout",
                serde_json::json!({"field":"request-header","op":"present","name":"Cookie"}),
                (1, 0),
            ),
            (
                "/checkout",
                serde_json::json!({"field":"request-cookie","op":"present","name":"checkout","negate":true}),
                (0, 1),
            ),
        ] {
            let mut selected = rule(&serde_json::json!([
                {"field":"path","op":"is","value":path},
                condition,
            ]));
            selected.direction = BreakpointDirection::Request;
            selected.capture = BreakpointCapture::Head;
            let result = workspace.preview_breakpoint_rule(selected).await.unwrap();
            assert_eq!(
                (result.matched, result.unavailable),
                if strict { (0, 1) } else { expected },
                "{path}: {condition}",
            );
        }
    };
    check(&app, false).await;
    for (name, format) in [
        ("extended-headers.saz", SazExtended),
        ("strict-headers.saz", SazStrict),
    ] {
        let reopened = reopen_trace(&app, folder.path(), name, format).await;
        check(&reopened, format == SazStrict).await;
        let rows = reopened
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap();
        let row = rows
            .sessions
            .iter()
            .find(|row| row.path == "/chunked")
            .unwrap();
        let id = crate::response_assets::parse_exchange_id(&row.id).unwrap();
        assert_eq!(
            retained_body(&reopened, id, ExchangeBoundary::ClientRequest)
                .await
                .as_ref()
                .map(|body| body.bytes.as_slice()),
            Some(b"checkout".as_slice()),
        );
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn saved_preview_keeps_pre_breakpoint_abort_reachability() {
    use crate::TraceSaveFormat::{Native, SazExtended, SazStrict};
    use transmog_core::{
        ClientIdentity, ConnectionId, HeaderBlock, HttpLegVersion, RequestHead, SessionId,
        SessionMetadata, StreamId,
        intercept::{
            ExchangeFailure, ExchangeFailureKind, ExchangeMetadata, ExchangeStage, HookAbort,
            InterceptorId, InterceptorIdentity,
        },
        observe::{ObserverEvent, ObserverEventKind},
    };

    let folder = tempfile::tempdir().unwrap();
    let app_config = |name| AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join(name),
        )),
        ..AppConfig::default()
    };
    let app = Application::new(app_config("traffic")).unwrap();
    let recording = folder.path().join("abort-recording.tmcap");
    app.start_capture(crate::CaptureStartRequest {
        password: None,
        include_network_context: false,
        path: recording.clone(),
        max_file_bytes: u64::MAX,
        retain_body_samples: false,
        redact_sensitive_headers: false,
    })
    .await
    .unwrap();
    for (id, path, hook) in [
        (1, "/earlier", "transmog.test.earlier"),
        (
            2,
            "/interactive",
            transmog_session::INTERACTIVE_CONTROL_HOOK_ID,
        ),
    ] {
        let request = RequestHead {
            method: "GET".into(),
            target: transmog_core::Target {
                scheme: "http".into(),
                authority: "example.test".into(),
                host: "example.test".into(),
                port: 80,
                path: path.into(),
                query: None,
            },
            headers: HeaderBlock::default(),
            source_version: HttpLegVersion::Http1,
        };
        let metadata = Arc::new(ExchangeMetadata::from_session(
            &SessionMetadata {
                session_id: SessionId(id),
                downstream_connection_id: ConnectionId(id),
                stream_id: StreamId(id),
                client_addr: "127.0.0.1:1000".parse().unwrap(),
                client_identity: ClientIdentity::default(),
                proxy_addr: "127.0.0.1:2000".parse().unwrap(),
                ingress_version: request.source_version,
                egress_version: None,
            },
            request.target.clone(),
        ));
        let events = [
            ObserverEventKind::ExchangeStarted {
                metadata: Arc::clone(&metadata),
            },
            ObserverEventKind::RequestHeadObserved {
                boundary: ExchangeBoundary::ClientRequest,
                head: request,
            },
            ObserverEventKind::HookEffect(HookEffect {
                sequence: 1,
                interceptor: InterceptorIdentity {
                    id: InterceptorId::new(hook),
                    name: "Fixture".into(),
                    chain_position: 0,
                },
                phase: HookPhase::RequestHead,
                action: HookEffectAction::Abort(HookAbort::Policy("hook-only reason".into())),
                changed: true,
            }),
            ObserverEventKind::Failed(ExchangeFailure {
                metadata: Arc::clone(&metadata),
                stage: ExchangeStage::RequestHead,
                kind: ExchangeFailureKind::HookAborted(HookAbort::Rejected),
                request_committed: false,
                response_committed: false,
                message: "Request rejected".into(),
            }),
        ];
        for (sequence, kind) in (1..).zip(events) {
            let event = ObserverEvent {
                exchange_id: metadata.exchange_id,
                sequence,
                kind,
            };
            app.service.catalog().apply(event.clone());
            app.service.capture().record(event).await;
        }
    }
    app.stop_capture().await.unwrap();
    let check = async |workspace: &Application| {
        let mut selected = rule(&serde_json::json!([{"field":"method","op":"is","value":"GET"}]));
        selected.direction = BreakpointDirection::Request;
        selected.capture = BreakpointCapture::Head;
        let preview = workspace.preview_breakpoint_rule(selected).await.unwrap();
        assert_eq!((preview.matched, preview.unavailable), (1, 0));
        assert_eq!(preview.examples[0].url, "http://example.test/interactive");
    };
    check(&app).await;
    let recorded = Application::new(app_config("recorded")).unwrap();
    recorded
        .import_trace(
            crate::TraceImportRequest {
                path: recording,
                operation_id: "abort-recording".into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    check(&recorded).await;
    for (name, format) in [
        ("abort.tmcap", Native),
        ("abort-strict.saz", SazStrict),
        ("abort-extended.saz", SazExtended),
    ] {
        let reopened = reopen_trace(&app, folder.path(), name, format).await;
        check(&reopened).await;
        if format == SazStrict {
            let copied =
                reopen_trace(&reopened, folder.path(), "abort-resaved.tmcap", Native).await;
            check(&copied).await;
        }
    }
}

async fn assert_response_message_eligibility_after_edit(
    app: &Application,
    selected: &BreakpointRule,
    exchange_id: &str,
) {
    use transmog_core::intercept::{InterceptorId, InterceptorIdentity, ResponseHeadChanges};

    let id = crate::response_assets::parse_exchange_id(exchange_id).unwrap();
    let mut snapshot = app.service.catalog().get_metadata(id).unwrap();
    let client_response = snapshot
        .response_heads
        .iter_mut()
        .find(|head| head.boundary == ExchangeBoundary::ClientResponse)
        .unwrap();
    client_response.head.status = 204;
    let response_edit = |interceptor_id| HookEffect {
        sequence: 1,
        interceptor: InterceptorIdentity {
            id: InterceptorId::new(interceptor_id),
            name: Arc::from("Response editor"),
            chain_position: 0,
        },
        phase: HookPhase::ResponseHead,
        action: HookEffectAction::ReplaceResponseHead(ResponseHeadChanges {
            status_changed: true,
            headers: HeaderChanges::default(),
        }),
        changed: true,
    };
    let compiled = selected.compile().unwrap();
    for (edit, expected) in [
        (
            transmog_session::INTERACTIVE_CONTROL_HOOK_ID,
            BreakpointMatch::Match,
        ),
        ("response-head-script", BreakpointMatch::Unknown),
    ] {
        snapshot.hook_effects = vec![response_edit(edit)];
        let (result, _) = preview_snapshot(app, &snapshot, selected, &compiled, None).await;
        assert_eq!(result, expected);
    }
}

#[cfg(any(windows, target_os = "linux"))]
#[tokio::test]
async fn preview_uses_process_identity_only_while_the_exchange_is_paused() {
    use transmog_core::{
        ConnectionId, HeaderBlock, RequestHead, SessionId, SessionMetadata, StreamId, Target,
        intercept::{ExchangeMetadata, HookContext, RequestHeadAction, RequestHeadEvent},
        observe::{ObserverEvent, ObserverEventKind},
    };
    use transmog_runtime::{ClientProcessInstance, current_process_identity, process_instance_id};

    let app = Application::new(AppConfig::default()).unwrap();
    let instance = process_instance_id(std::process::id()).unwrap();
    let mut selected = rule(&serde_json::json!([
        {"field":"process-instance","op":"is","value":instance}
    ]));
    selected.direction = BreakpointDirection::Request;
    selected.capture = BreakpointCapture::Head;
    app.save_breakpoint_rules(0, vec![selected.clone()], 120_000)
        .unwrap();
    let head = RequestHead {
        method: "GET".into(),
        target: Target {
            scheme: "https".into(),
            authority: "example.test".into(),
            host: "example.test".into(),
            port: 443,
            path: "/".into(),
            query: None,
        },
        headers: HeaderBlock::new(),
        source_version: HttpLegVersion::Http1,
    };
    let metadata = ExchangeMetadata::from_session(
        &SessionMetadata {
            session_id: SessionId(1),
            downstream_connection_id: ConnectionId(1),
            stream_id: StreamId(1),
            client_addr: "127.0.0.1:1000".parse().unwrap(),
            client_identity: current_process_identity(),
            proxy_addr: "127.0.0.1:2000".parse().unwrap(),
            ingress_version: head.source_version,
            egress_version: None,
        },
        head.target.clone(),
    );
    for (sequence, kind) in [
        ObserverEventKind::ExchangeStarted {
            metadata: Arc::new(metadata.clone()),
        },
        ObserverEventKind::RequestHeadObserved {
            boundary: ExchangeBoundary::ClientRequest,
            head: head.clone(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        app.service.catalog().apply(ObserverEvent {
            exchange_id: metadata.exchange_id,
            sequence: 1 + sequence as u64,
            kind,
        });
    }
    let interceptor = app
        .service
        .controller()
        .interceptor_factory()
        .create(&metadata)
        .unwrap();
    let context = HookContext::new(metadata, Duration::from_secs(5));
    context
        .extensions()
        .insert(ClientProcessInstance(Arc::from(instance)));
    let pending = tokio::spawn(async move {
        interceptor
            .on_request_head(RequestHeadEvent { context, head })
            .await
    });
    let pause = wait_for_pause(&app, BreakpointPhaseInput::RequestHead).await;
    let preview = app.preview_breakpoint_rule(selected.clone()).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (1, 0));

    app.decide_desktop_breakpoint(&pause, BreakpointAction::Continue)
        .unwrap();
    assert!(matches!(
        pending.await.unwrap(),
        RequestHeadAction::Continue
    ));
    let preview = app.preview_breakpoint_rule(selected).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (0, 1));
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "compares the same exchanges across archive formats"
)]
async fn preview_distinguishes_recorded_and_missing_client_ips_after_saving() {
    use crate::TraceSaveFormat::{Native, SazExtended, SazStrict};

    let folder = tempfile::tempdir().unwrap();
    let app_for = |directory: &str| {
        Application::new(AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                folder.path().join(directory),
            )),
            ..AppConfig::default()
        })
        .unwrap()
    };
    let app = app_for("traffic");
    let har = folder.path().join("without-client.har");
    fs::write(
        &har,
        br#"{"log":{"version":"1.2","entries":[{
          "startedDateTime":"2026-01-01T00:00:00Z","time":1,
          "request":{"method":"GET","url":"https://example.test/unknown","httpVersion":"HTTP/1.1","headers":[]},
          "response":{"status":200,"httpVersion":"HTTP/1.1","headers":[],"content":{"size":0}},
          "serverIPAddress":"127.0.0.1"
        }]}}"#,
    )
    .unwrap();
    let saz = folder.path().join("with-client.saz");
    let mut zip = zip::ZipWriter::new(File::create(&saz).unwrap());
    for (name, contents) in [
        (
            "raw/1_c.txt",
            "GET https://example.test/recorded HTTP/1.1\r\nHost: example.test\r\n\r\n",
        ),
        (
            "raw/1_s.txt",
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
        ),
        (
            "raw/1_m.xml",
            "<Session BitFlags='1'><SessionFlags><SessionFlag N='x-clientIP' V='127.0.0.1'/></SessionFlags></Session>",
        ),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(contents.as_bytes()).unwrap();
    }
    drop(zip.finish().unwrap());
    for (path, operation_id) in [(har, "har"), (saz, "saz")] {
        app.import_trace(
            crate::TraceImportRequest {
                path,
                operation_id: operation_id.into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    }

    let mut selected = rule(&serde_json::json!([{
        "field":"client-ip","op":"is","value":"127.0.0.1"
    }]));
    selected.direction = BreakpointDirection::Request;
    selected.capture = BreakpointCapture::Head;
    let mut excluded = selected.clone();
    excluded.filter.conditions[0].negate = true;
    let check = async |workspace: &Application| {
        let preview = workspace
            .preview_breakpoint_rule(selected.clone())
            .await
            .unwrap();
        assert_eq!((preview.matched, preview.unavailable), (1, 1));
        assert_eq!(preview.examples[0].url, "https://example.test/recorded");
        let preview = workspace
            .preview_breakpoint_rule(excluded.clone())
            .await
            .unwrap();
        assert_eq!((preview.matched, preview.unavailable), (0, 1));
    };
    check(&app).await;

    for (format, name) in [
        (Native, "native.tmcap"),
        (SazStrict, "strict.saz"),
        (SazExtended, "extended.saz"),
    ] {
        let copy = folder.path().join(name);
        let options = crate::TraceSaveOptions {
            format,
            ..Default::default()
        };
        app.save_traffic_trace(copy.clone(), options).await.unwrap();
        let reopened = app_for(&format!("{name}-traffic"));
        reopened
            .import_trace(
                crate::TraceImportRequest {
                    path: copy,
                    operation_id: "reopen".into(),
                    password: None,
                    max_file_bytes: u64::MAX,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        check(&reopened).await;
    }
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "checks each retained observation after reopening the same fixture"
)]
async fn preview_preserves_netlog_request_head_gaps_in_saved_copies() {
    use crate::TraceSaveFormat::{Native, SazExtended, SazStrict};

    let folder = tempfile::tempdir().unwrap();
    let app_for = |directory: &str| {
        Application::new(AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                folder.path().join(directory),
            )),
            ..AppConfig::default()
        })
        .unwrap()
    };
    let app = app_for("traffic");
    let path = folder.path().join("head-gaps.json");
    fs::write(
        &path,
        br#"{"constants":{},"events":[
          {"source":{"type":"URL_REQUEST","id":1},"type":"URL_REQUEST_START_JOB","time":1,"params":{"url":"https://example.test/unknown"}},
          {"source":{"type":"URL_REQUEST","id":2},"type":"URL_REQUEST_START_JOB","time":2,"params":{"url":"https://example.test/recorded"}},
          {"source":{"type":"URL_REQUEST","id":2},"type":"HTTP_TRANSACTION_SEND_REQUEST_HEADERS","time":3,"params":{"line":"POST /recorded HTTP/1.1","headers":["X-Match: yes"]}},
          {"source":{"type":"URL_REQUEST","id":3},"type":"URL_REQUEST_START_JOB","time":4,"params":{"url":"https://example.test/empty","method":"GET"}},
          {"source":{"type":"URL_REQUEST","id":3},"type":"HTTP_TRANSACTION_SEND_REQUEST_HEADERS","time":5,"params":{"headers":[]}}
        ]}"#,
    )
    .unwrap();
    let open = async |workspace: &Application, path| {
        workspace
            .import_trace(
                crate::TraceImportRequest {
                    path,
                    operation_id: "open".into(),
                    password: None,
                    max_file_bytes: u64::MAX,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
    };
    let check = async |workspace: &Application| {
        let traffic = workspace
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap();
        for (path, method) in [
            ("/recorded", Some("POST")),
            ("/empty", Some("GET")),
            ("/unknown", None),
        ] {
            let row = traffic
                .sessions
                .iter()
                .find(|row| row.path == path)
                .unwrap();
            assert_eq!(row.method, method.unwrap_or("—"));
            assert_eq!(row.client_method.as_deref(), method);
        }
        for (condition, path, unavailable) in [
            (
                serde_json::json!({"field":"method","op":"is","value":"GET"}),
                "empty",
                1,
            ),
            (
                serde_json::json!({"field":"method","op":"is","value":"GET","negate":true}),
                "recorded",
                1,
            ),
            (
                serde_json::json!({"field":"request-header","op":"present","name":"X-Match"}),
                "recorded",
                1,
            ),
            (
                serde_json::json!({"field":"request-header","op":"present","name":"X-Match","negate":true}),
                "empty",
                1,
            ),
            (
                serde_json::json!({"field":"path","op":"is","value":"/unknown"}),
                "unknown",
                0,
            ),
            (
                serde_json::json!({"field":"url","op":"is","value":"https://example.test/unknown"}),
                "unknown",
                0,
            ),
        ] {
            let mut selected = rule(&serde_json::json!([condition]));
            selected.direction = BreakpointDirection::Request;
            selected.capture = BreakpointCapture::Head;
            let preview = workspace.preview_breakpoint_rule(selected).await.unwrap();
            assert_eq!((preview.matched, preview.unavailable), (1, unavailable));
            assert_eq!(
                preview.examples[0].url,
                format!("https://example.test/{path}")
            );
            assert_eq!(
                preview.examples[0].method,
                match path {
                    "recorded" => "POST",
                    "empty" => "GET",
                    _ => "—",
                }
            );
        }
    };
    open(&app, path).await;
    check(&app).await;

    for (format, name) in [
        (Native, "native.tmcap"),
        (SazStrict, "strict.saz"),
        (SazExtended, "extended.saz"),
    ] {
        let copy = folder.path().join(name);
        app.save_traffic_trace(
            copy.clone(),
            crate::TraceSaveOptions {
                format,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let reopened = app_for(&format!("{name}-traffic"));
        if format == Native {
            assert_native_preview_evidence_preserves_entry_provenance(&copy);
        }
        open(&reopened, copy).await;
        check(&reopened).await;
    }
}

fn assert_native_preview_evidence_preserves_entry_provenance(path: &std::path::Path) {
    use transmog_capture::{BREAKPOINT_PREVIEW_EVIDENCE_KIND, CaptureLimits, CaptureRecordKind};

    let recovered =
        transmog_capture::recover(File::open(path).unwrap(), CaptureLimits::default()).unwrap();
    let mut gaps = 0;
    for record in recovered.records {
        if let CaptureRecordKind::Unknown { kind, payload } = record.kind {
            if kind == "entry-provenance" {
                assert!(payload["source"].get("requestHeadGaps").is_none());
                assert!(payload["source"].get("sazResponseFlattened").is_none());
            } else if kind == BREAKPOINT_PREVIEW_EVIDENCE_KIND {
                assert_eq!(payload["requestHeadGaps"]["method"], true);
                assert_eq!(payload["requestHeadGaps"]["headers"], true);
                gaps += 1;
            }
        }
    }
    assert_eq!(gaps, 1);
}

#[tokio::test]
async fn preview_requires_message_admission_evidence_in_partial_netlog_heads() {
    use BreakpointCapture::{Head, Message};
    use BreakpointDirection::{Request, Response};

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("message-gaps.json");
    fs::write(
        &path,
        br#"{"constants":{},"events":[
          {"source":{"type":"URL_REQUEST","id":1},"type":"URL_REQUEST_START_JOB","time":1,"params":{"url":"https://example.test/missing-headers","method":"GET"}},
          {"source":{"type":"URL_REQUEST","id":1},"type":"HTTP_TRANSACTION_SEND_REQUEST_HEADERS","time":2,"params":{"line":"GET /missing-headers HTTP/1.1"}},
          {"source":{"type":"URL_REQUEST","id":1},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":3,"params":{"headers":["HTTP/1.1 200 OK","Content-Length: 0"]}},
          {"source":{"type":"URL_REQUEST","id":1},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":4},
          {"source":{"type":"URL_REQUEST","id":2},"type":"URL_REQUEST_START_JOB","time":5,"params":{"url":"https://example.test/missing-method"}},
          {"source":{"type":"URL_REQUEST","id":2},"type":"HTTP_TRANSACTION_SEND_REQUEST_HEADERS","time":6,"params":{"headers":[]}},
          {"source":{"type":"URL_REQUEST","id":2},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":7,"params":{"headers":["HTTP/1.1 200 OK","Content-Length: 0"]}},
          {"source":{"type":"URL_REQUEST","id":2},"type":"REQUEST_ALIVE","phase":"PHASE_END","time":8}
        ]}"#,
    )
    .unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    app.import_trace(
        crate::TraceImportRequest {
            path,
            operation_id: "open".into(),
            password: None,
            max_file_bytes: u64::MAX,
        },
        Arc::new(|_| {}),
    )
    .await
    .unwrap();

    for (direction, capture, expected) in [
        (Request, Head, (2, 0)),
        (Response, Head, (2, 0)),
        (Request, Message, (0, 2)),
        (Response, Message, (1, 1)),
    ] {
        let mut selected = rule(&serde_json::json!([{
            "field":"path","op":"contains","value":"/missing-"
        }]));
        selected.direction = direction;
        selected.capture = capture;
        let preview = app.preview_breakpoint_rule(selected).await.unwrap();
        assert_eq!((preview.matched, preview.unavailable), expected);
    }
}

#[tokio::test]
async fn preview_keeps_netlog_stripped_value_and_cookie_evidence_unknown() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("stripped.json");
    let mut document = serde_json::json!({"constants": {}, "events": [
        {"source":{"type":"URL_REQUEST","id":1},"type":"URL_REQUEST_START_JOB","time":1,
         "params":{"url":"https://example.test/","method":"GET"}},
        {"source":{"type":"URL_REQUEST","id":1},"type":"HTTP_TRANSACTION_SEND_REQUEST_HEADERS","time":2,
         "params":{"line":"GET / HTTP/1.1","headers":["Cookie: [21 bytes were stripped]",
            "Authorization: [16 bytes were stripped]","X-Example: [16 bytes were stripped]"]}},
        {"source":{"type":"URL_REQUEST","id":1},"type":"HTTP_TRANSACTION_READ_RESPONSE_HEADERS","time":3,
         "params":{"headers":["HTTP/1.1 200 OK","Set-Cookie: [21 bytes were stripped]",
            "WWW-Authenticate: Negotiate [12 bytes were stripped]"]}}
    ]});
    for (mode, stripped) in [
        (None, true),
        (Some("Default"), true),
        (Some("IncludeSensitive"), false),
        (Some("Everything"), false),
    ] {
        if let Some(mode) = mode {
            document["constants"]["logCaptureMode"] = mode.into();
        }
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let app = Application::new(AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                folder.path().join(mode.unwrap_or("unspecified")),
            )),
            ..AppConfig::default()
        })
        .unwrap();
        app.import_trace(
            crate::TraceImportRequest {
                path: path.clone(),
                operation_id: "open".into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();

        for (direction, condition, needs_value) in [
            (
                BreakpointDirection::Request,
                serde_json::json!({"field":"request-header","op":"present","name":"Cookie"}),
                false,
            ),
            (
                BreakpointDirection::Request,
                serde_json::json!({"field":"request-header","op":"is","name":"Authorization","value":"[16 bytes were stripped]"}),
                true,
            ),
            (
                BreakpointDirection::Request,
                serde_json::json!({"field":"request-cookie","op":"present","name":"sid","negate":true}),
                true,
            ),
            (
                BreakpointDirection::Request,
                serde_json::json!({"field":"request-header","op":"is","name":"X-Example","value":"[16 bytes were stripped]"}),
                false,
            ),
            (
                BreakpointDirection::Response,
                serde_json::json!({"field":"response-header","op":"present","name":"Set-Cookie"}),
                false,
            ),
            (
                BreakpointDirection::Response,
                serde_json::json!({"field":"response-header","op":"is","name":"WWW-Authenticate","value":"Negotiate [12 bytes were stripped]"}),
                true,
            ),
            (
                BreakpointDirection::Response,
                serde_json::json!({"field":"response-cookie","op":"present","name":"sid","negate":true}),
                true,
            ),
        ] {
            let mut selected = rule(&serde_json::json!([condition]));
            selected.capture = BreakpointCapture::Head;
            selected.direction = direction;
            let preview = app.preview_breakpoint_rule(selected).await.unwrap();
            let expected = if needs_value && stripped {
                (0, 1)
            } else {
                (1, 0)
            };
            assert_eq!((preview.matched, preview.unavailable), expected);
        }
    }
}

#[tokio::test]
async fn preview_requires_an_observed_imported_http_version_and_accepts_har_aliases() {
    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    let entries: Vec<_> = [
        ("blank", ""),
        ("http1", "HTTP/1.1"),
        ("http2", "h2"),
        ("http3", "h3"),
    ]
    .into_iter()
    .map(|(path, version)| {
        serde_json::json!({
            "startedDateTime":"2026-01-01T00:00:00Z","time":1,
            "request":{"method":"GET","url":format!("https://example.test/{path}"),
                       "httpVersion":version,"headers":[]},
            "response":{"status":200,"httpVersion":version,"headers":[],"content":{"size":0}}
        })
    })
    .collect();
    let path = folder.path().join("protocols.har");
    let document = serde_json::json!({"log":{"version":"1.2","entries":entries}});
    fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    app.import_trace(
        crate::TraceImportRequest {
            path,
            operation_id: "protocols".into(),
            password: None,
            max_file_bytes: u64::MAX,
        },
        Arc::new(|_| {}),
    )
    .await
    .unwrap();

    for (version, path) in [
        ("HTTP/1.1", "http1"),
        ("HTTP/2", "http2"),
        ("HTTP/3", "http3"),
    ] {
        let mut selected = rule(&serde_json::json!([{
            "field":"http-version","op":"is","value":version
        }]));
        selected.direction = BreakpointDirection::Request;
        selected.capture = BreakpointCapture::Head;
        let preview = app.preview_breakpoint_rule(selected.clone()).await.unwrap();
        assert_eq!((preview.matched, preview.unavailable), (1, 1));
        assert_eq!(
            preview.examples[0].url,
            format!("https://example.test/{path}")
        );

        selected.filter.conditions[0].negate = true;
        let preview = app.preview_breakpoint_rule(selected).await.unwrap();
        assert_eq!((preview.matched, preview.unavailable), (2, 1));
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // The same translated handshake is checked through both exports.
async fn preview_preserves_request_evidence_for_imported_translated_websocket_responses() {
    use crate::TraceSaveFormat::{SazExtended, SazStrict};
    use ExchangeBoundary::{ClientRequest, ClientResponse, UpstreamResponse};
    use transmog_capture::{CaptureLimits, CaptureRecord, CaptureRecordKind, CaptureWriter};
    use transmog_core::{
        performance::{PerformanceEvidence, ProtocolObservation},
        stream::{StreamState, StreamStatus},
    };
    use transmog_session::BreakpointFilterMode::{All, Any};

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("translated-websocket.tmcap");
    let records = [
        CaptureRecordKind::RequestHead {
            boundary: ClientRequest,
            method: "CONNECT".into(),
            target: "https://example.test/socket".into(),
            headers: vec![],
        },
        CaptureRecordKind::ResponseHead {
            boundary: UpstreamResponse,
            status: 101,
            headers: vec![],
        },
        CaptureRecordKind::ResponseHead {
            boundary: ClientResponse,
            status: 200,
            headers: vec![],
        },
        CaptureRecordKind::Performance(PerformanceEvidence {
            protocols: [
                ("client-request", "HTTP/2"),
                ("upstream-response", "HTTP/1.1"),
            ]
            .into_iter()
            .map(|(boundary, version)| ProtocolObservation {
                boundary: boundary.into(),
                version: version.into(),
                reason: None,
            })
            .collect(),
            ..Default::default()
        }),
        CaptureRecordKind::Completed,
        CaptureRecordKind::StreamState(StreamState::now(
            StreamProtocol::WebSocket,
            StreamStatus::Open,
            None,
        )),
    ];
    let mut writer =
        CaptureWriter::new(File::create(&path).unwrap(), CaptureLimits::default()).unwrap();
    for (sequence, kind) in records.into_iter().enumerate() {
        writer
            .append(&CaptureRecord {
                exchange_id: 1,
                sequence: sequence as u64 + 1,
                kind,
            })
            .unwrap();
    }
    writer.seal().unwrap();
    drop(writer);
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    app.import_trace(
        crate::TraceImportRequest {
            path,
            operation_id: "translated-websocket".into(),
            password: None,
            max_file_bytes: u64::MAX,
        },
        Arc::new(|_| {}),
    )
    .await
    .unwrap();

    let request = serde_json::json!({"field":"path","op":"is","value":"/socket"});
    let status = serde_json::json!({"field":"status","op":"is","value":"101"});
    let exclusion = serde_json::json!({
        "field":"response-header", "op":"present", "name":"upgrade", "negate":true
    });
    for (mode, conditions, expected) in [
        (All, serde_json::json!([status]), (0, 1)),
        (All, serde_json::json!([exclusion]), (0, 1)),
        (All, serde_json::json!([request]), (1, 0)),
        (Any, serde_json::json!([request, status]), (1, 0)),
    ] {
        let mut selected = rule(&conditions);
        selected.direction = BreakpointDirection::Response;
        selected.capture = BreakpointCapture::Head;
        selected.filter.mode = mode;
        let preview = app.preview_breakpoint_rule(selected).await.unwrap();
        assert_eq!((preview.matched, preview.unavailable), expected);
    }

    for (name, format) in [
        ("socket-strict.saz", SazStrict),
        ("socket-extended.saz", SazExtended),
    ] {
        let reopened = reopen_trace(&app, folder.path(), name, format).await;
        for (method, matches) in [("CONNECT", 1), ("GET", 0)] {
            let mut selected =
                rule(&serde_json::json!([{"field":"method","op":"is","value":method}]));
            selected.direction = BreakpointDirection::Request;
            selected.capture = BreakpointCapture::Head;
            let preview = reopened.preview_breakpoint_rule(selected).await.unwrap();
            assert_eq!(
                (preview.matched, preview.unavailable),
                (matches, 0),
                "{name}"
            );
            if matches == 1 {
                assert_eq!(preview.examples[0].method, "CONNECT");
            }
        }
        if format == SazExtended {
            let path = folder.path().join("socket-resaved.saz");
            reopened
                .save_traffic_trace(
                    path.clone(),
                    crate::TraceSaveOptions {
                        format,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let mut archive = transmog_saz::SazArchive::open(
                std::io::Cursor::new(fs::read(path).unwrap()),
                transmog_saz::SazImportLimits::default(),
            )
            .unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            let session = &index.sessions[0];
            assert_eq!(
                (
                    session.request.as_ref().unwrap().start_line.as_str(),
                    session
                        .response
                        .as_ref()
                        .unwrap()
                        .response_head()
                        .unwrap()
                        .status,
                    session.metadata.flags["x-transmog-websocket-original-status"].as_str(),
                ),
                ("GET https://example.test/socket HTTP/1.1", 101, "200"),
            );
        }
    }
}

#[tokio::test]
async fn exact_http_1_minor_version_matches_live_and_in_preview() {
    let app = Application::new(AppConfig::default()).unwrap();
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let mut selected =
        rule(&serde_json::json!([{"field":"http-version","op":"is","value":"HTTP/1.0"}]));
    selected.direction = BreakpointDirection::Request;
    selected.capture = BreakpointCapture::Head;
    app.save_breakpoint_rules(0, vec![selected.clone()], 120_000)
        .unwrap();
    let mut sender = client(&proxy).await;
    let mut request = post(origin, Bytes::from_static(b"checkout"));
    *request.version_mut() = http::Version::HTTP_10;
    let pending = tokio::spawn(sender.send_request(request));
    let pause = wait_for_pause(&app, BreakpointPhaseInput::RequestHead).await;
    app.decide_desktop_breakpoint(&pause, BreakpointAction::Continue)
        .unwrap();
    pending
        .await
        .unwrap()
        .unwrap()
        .into_body()
        .collect()
        .await
        .unwrap();
    drop(sender);
    app.shutdown().await.unwrap();
    server.abort();
    let preview = app.preview_breakpoint_rule(selected).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (1, 0));
}

#[tokio::test]
async fn message_edits_reach_both_receivers_and_other_callers_pass() {
    tokio::time::timeout(Duration::from_secs(30), exercise_message_edits())
        .await
        .unwrap();
}

#[tokio::test]
async fn saved_local_response_reaches_client_without_an_upstream_connection() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        response_asset_root: Some(folder.path().join("responses")),
        ..AppConfig::default()
    })
    .unwrap();
    let stored = app
        .create_response_asset(crate::AuthoredResponseAsset {
            id: "local-checkout".into(),
            revision: 1,
            status: 201,
            headers: transmog_core::HeaderBlock::new(),
            body: b"local response".to_vec(),
            media_type: Some("text/plain".into()),
        })
        .unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = start_proxy(&app).await;
    let mut selected = rule(&serde_json::json!([]));
    selected.direction = BreakpointDirection::Request;
    app.save_breakpoint_rules(0, vec![selected], 120_000)
        .unwrap();
    let mut sender = client(&proxy).await;
    let pending = tokio::spawn(sender.send_request(post(
        origin.local_addr().unwrap(),
        Bytes::from_static(b"cart"),
    )));
    let pause = wait_for_pause(&app, BreakpointPhaseInput::RequestMessage).await;
    let draft = app
        .breakpoint_saved_response(&pause, &stored.asset_ref())
        .await
        .unwrap();
    assert!(
        app.breakpoint_saved_response(&pause, "local-checkout@2")
            .await
            .is_err()
    );
    app.decide_desktop_breakpoint(
        &pause,
        BreakpointAction::RespondLocally {
            head: transmog_control_model::ResponseHead {
                status: draft.status,
                headers: draft.headers,
            },
            body: STANDARD.decode(draft.body_base64).unwrap(),
        },
    )
    .unwrap();
    let reply = pending.await.unwrap().unwrap();
    assert_eq!(reply.status(), 201);
    assert_eq!(
        reply.into_body().collect().await.unwrap().to_bytes(),
        b"local response"[..]
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), origin.accept())
            .await
            .is_err()
    );
    assert!(
        app.breakpoint_saved_response(&pause, &stored.asset_ref())
            .await
            .is_err()
    );
    drop(sender);
    app.shutdown().await.unwrap();
    let mut selected = rule(&serde_json::json!([{"field":"status","op":"is","value":"201"}]));
    selected.direction = BreakpointDirection::Response;
    selected.capture = BreakpointCapture::Head;
    let preview = app.preview_breakpoint_rule(selected).await.unwrap();
    assert_eq!((preview.matched, preview.unavailable), (1, 0));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn preview_uses_the_pre_edit_local_response_in_traffic_and_native_recordings() {
    let folder = tempfile::tempdir().unwrap();
    let direct_path = folder.path().join("direct.tmcap");
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    app.start_capture(crate::CaptureStartRequest {
        path: direct_path.clone(),
        password: None,
        include_network_context: false,
        max_file_bytes: u64::MAX,
        retain_body_samples: true,
        redact_sensitive_headers: false,
    })
    .await
    .unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = start_proxy(&app).await;
    let mut request_rule = rule(&serde_json::json!([]));
    request_rule.id = "request".into();
    request_rule.direction = BreakpointDirection::Request;
    request_rule.capture = BreakpointCapture::Head;
    let response_rule = |status: &str, header: &str| {
        let mut selected = rule(&serde_json::json!([
            {"field":"status","op":"is","value":status},
            {"field":"response-header","name":"x-test-stage","op":"is","value":header}
        ]));
        selected.direction = BreakpointDirection::Response;
        selected.capture = BreakpointCapture::Head;
        selected
    };
    let original_response = response_rule("201", "original");
    let mut complete_response = original_response.clone();
    complete_response.capture = BreakpointCapture::Message;
    let mut original_body = complete_response.clone();
    original_body.filter.conditions.extend(
        serde_json::from_value::<Vec<_>>(serde_json::json!([
            {"field":"body-text","op":"contains","value":"local"}
        ]))
        .unwrap(),
    );
    app.save_breakpoint_rules(0, vec![request_rule, original_body.clone()], 120_000)
        .unwrap();
    let mut sender = client(&proxy).await;
    for replace_body in [false, true] {
        let mut original = b"local".to_vec();
        let retained_body = replace_body.then(|| {
            // Revision-one readers reject this size in a legacy body-edit report.
            original.resize(1024 * 1024 + 1, b'x');
            let mut edited = original.clone();
            edited[..5].copy_from_slice(b"other");
            edited
        });
        let content_length = original.len().to_string();
        let incoming = tokio::spawn(sender.send_request(post(
            origin.local_addr().unwrap(),
            Bytes::from_static(b"cart"),
        )));
        let request = wait_for_pause(&app, BreakpointPhaseInput::RequestHead).await;
        app.decide_desktop_breakpoint(
            &request,
            BreakpointAction::RespondLocally {
                head: transmog_control_model::ResponseHead {
                    status: 201,
                    headers: vec![HeaderField {
                        name: "x-test-stage".into(),
                        value: b"original".to_vec(),
                    }],
                },
                body: original.clone(),
            },
        )
        .unwrap();
        let response = wait_for_pause(&app, BreakpointPhaseInput::ResponseMessage).await;
        assert_eq!(response.exchange_id, request.exchange_id);
        let detail = app.breakpoint_detail(&response).unwrap();
        if !replace_body {
            assert_eq!(detail.body_hex.as_deref(), Some("6c 6f 63 61 6c"));
        }
        let mut editor = detail.response_head.unwrap();
        assert_eq!(editor.status, 201);
        editor.status = 203;
        editor.headers[0].value = b"edited".to_vec();
        app.decide_desktop_breakpoint(
            &response,
            BreakpointAction::ReplaceResponseMessage {
                head: Some(editor),
                body: retained_body.clone(),
            },
        )
        .unwrap();
        let delivered = incoming.await.unwrap().unwrap();
        assert_eq!(delivered.status(), 203);
        assert_eq!(delivered.headers()["x-test-stage"], "edited");
        assert_eq!(
            delivered.headers()["content-length"],
            content_length.as_str()
        );
        assert_eq!(
            delivered.into_body().collect().await.unwrap().to_bytes(),
            retained_body.as_deref().unwrap_or(&original)
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), origin.accept())
            .await
            .is_err()
    );
    drop(sender);
    app.stop_capture().await.unwrap();
    app.shutdown().await.unwrap();

    let copied = reopen_trace(
        &app,
        folder.path(),
        "copy.tmcap",
        crate::TraceSaveFormat::Native,
    )
    .await;
    for path in [&direct_path, &folder.path().join("copy.tmcap")] {
        assert_native_large_breakpoint_edit_is_optional(path);
    }
    let directly_recorded = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("direct-bodies"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    directly_recorded
        .import_trace(
            crate::TraceImportRequest {
                path: direct_path,
                operation_id: "direct".into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    for workspace in [&app, &copied, &directly_recorded] {
        for (selected, expected) in [
            (original_response.clone(), (2, 0)),
            (complete_response.clone(), (2, 0)),
            (original_body.clone(), (1, 1)),
            (response_rule("203", "edited"), (0, 0)),
        ] {
            let preview = workspace.preview_breakpoint_rule(selected).await.unwrap();
            assert_eq!((preview.matched, preview.unavailable), expected);
        }
    }
}

fn assert_native_large_breakpoint_edit_is_optional(path: &std::path::Path) {
    use transmog_capture::{BREAKPOINT_PREVIEW_EFFECTS_KIND, CaptureLimits, CaptureRecordKind};

    let recovered =
        transmog_capture::recover(File::open(path).unwrap(), CaptureLimits::default()).unwrap();
    let mut edits = 0;
    for record in recovered.records {
        match record.kind {
            CaptureRecordKind::Unknown { kind, payload }
                if kind == BREAKPOINT_PREVIEW_EFFECTS_KIND =>
            {
                let effects = BreakpointPreviewEffects::from_payload(&payload).unwrap();
                edits += usize::from(effects.breakpoint_response_body_changed);
            }
            CaptureRecordKind::HookEffect { body_edit, .. } => assert!(body_edit.is_none()),
            _ => {}
        }
    }
    assert_eq!(edits, 1);
}

#[tokio::test]
async fn body_exclusion_for_oversize_decoded_input_preserves_wire_at_origin() {
    let app = Application::new(AppConfig::default()).unwrap();
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let mut selected = rule(
        &serde_json::json!([{"field":"body-text","op":"contains","value":"ignore","negate":true}]),
    );
    selected.direction = BreakpointDirection::Request;
    app.save_breakpoint_rules(0, vec![selected], 1000).unwrap();
    let body = vec![b'x'; 4 * 1024 * 1024 + 1];
    let encoded = crate::inspector::encode_content(&["gzip".to_owned()], body)
        .await
        .unwrap();
    let mut request = post(origin, Bytes::from(encoded.clone()));
    request
        .headers_mut()
        .insert("content-encoding", "gzip".parse().unwrap());
    let mut sender = client(&proxy).await;
    let response = tokio::time::timeout(Duration::from_secs(5), sender.send_request(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        encoded
    );
    let state = app.breakpoint_queue_status();
    assert_eq!(state.paused, []);
    assert!(
        state
            .skips
            .iter()
            .any(|skip| skip.kind == transmog_control_model::BreakpointSkipKind::BodyTooLarge)
    );
    drop(sender);
    app.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn rule_changes_apply_on_reused_connections_while_a_previous_response_waits() {
    let app = Application::new(AppConfig::default()).unwrap();
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let matching = |status| {
        let mut rule = rule(
            &serde_json::json!([{"field":"status","op":"range","value":status,"upper":"599"}]),
        );
        rule.capture = transmog_session::BreakpointCapture::Head;
        rule.direction = BreakpointDirection::Response;
        rule
    };
    let request = |status: &'static str| {
        let mut req = post(origin, Bytes::from_static(b"checkout"));
        req.headers_mut()
            .insert("x-status", status.parse().unwrap());
        req
    };
    app.save_breakpoint_rules(0, vec![matching("500")], 120_000)
        .unwrap();
    let mut existing = client(&proxy).await;
    let warm = existing.send_request(request("200")).await.unwrap();
    warm.into_body().collect().await.unwrap();
    let mut other = client(&proxy).await;
    let first = tokio::spawn(other.send_request(request("500")));
    let earlier = wait_for_pause(&app, BreakpointPhaseInput::ResponseHead).await;
    let detail = app.breakpoint_detail(&earlier).unwrap();
    app.save_breakpoint_rules(1, vec![matching("503")], 60_000)
        .unwrap();
    let passed = tokio::time::timeout(
        Duration::from_secs(5),
        existing.send_request(request("500")),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(passed.status(), 500);
    passed.into_body().collect().await.unwrap();
    let matched = tokio::spawn(existing.send_request(request("503")));
    let latest = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = app.breakpoint_queue_status();
            if let Some(row) = status.paused.iter().find(|row| row.status == Some(503)) {
                break BreakpointCorrelation {
                    controller_id: status.controller_id.unwrap(),
                    decision_id: row.decision_id,
                    exchange_id: row.exchange_id.clone(),
                    phase: row.phase,
                };
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(app.breakpoint_detail(&earlier).unwrap(), detail);
    app.decide_desktop_breakpoint(&latest, BreakpointAction::Continue)
        .unwrap();
    app.decide_desktop_breakpoint(&earlier, BreakpointAction::Continue)
        .unwrap();
    assert_eq!(matched.await.unwrap().unwrap().status(), 503);
    assert_eq!(first.await.unwrap().unwrap().status(), 500);
    drop((other, existing));
    app.shutdown().await.unwrap();
    server.abort();
}

async fn exercise_message_edits() {
    let folder = tempfile::tempdir().unwrap();
    let app = Application::new(AppConfig {
        body_store: Some(crate::BodyStoreConfig::product_default(
            folder.path().join("traffic"),
        )),
        ..AppConfig::default()
    })
    .unwrap();
    let (origin, server) = echo_origin().await;
    let proxy = start_proxy(&app).await;
    let executable = std::env::current_exe().unwrap();
    let mut criteria = vec![serde_json::json!({"field":"path","op":"is","value":"/checkout"})];
    if cfg!(windows) {
        criteria.push(serde_json::json!({"field":"executable","op":"is","value":executable.file_name().unwrap().to_str().unwrap()}));
    }
    app.save_breakpoint_rules(0, vec![rule(&serde_json::json!(criteria))], 120_000)
        .unwrap();
    let mut sender = client(&proxy).await;
    let pending = tokio::spawn(async move {
        let response = sender
            .send_request(post(origin, Bytes::from_static(b"original")))
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        (parts, body.collect().await.unwrap().to_bytes())
    });
    let request = wait_for_pause(&app, BreakpointPhaseInput::RequestMessage).await;

    #[cfg(windows)]
    verify_other_caller(&app, &proxy, origin).await;

    let detail = app.breakpoint_detail(&request).unwrap();
    let mut head = detail.request_head.unwrap();
    head.headers
        .iter_mut()
        .find(|field| field.name == "x-checkout")
        .unwrap()
        .value = b"verified".to_vec();
    app.decide_desktop_breakpoint(
        &request,
        BreakpointAction::ReplaceRequestMessage {
            head: Some(head),
            body: Some(b"edited at request".to_vec()),
        },
    )
    .unwrap();
    let response = wait_for_pause(&app, BreakpointPhaseInput::ResponseMessage).await;
    let detail = app.breakpoint_detail(&response).unwrap();
    assert_eq!(
        hex::decode(detail.body_hex.unwrap().replace(' ', "")).unwrap(),
        b"edited at request"
    );
    let mut head = detail.response_head.unwrap();
    assert!(
        head.headers
            .iter()
            .any(|field| field.name == "x-received" && field.value == b"verified")
    );
    head.status = 202;
    head.headers.push(HeaderField {
        name: "x-reviewed".into(),
        value: b"yes".to_vec(),
    });
    app.decide_desktop_breakpoint(
        &response,
        BreakpointAction::ReplaceResponseMessage {
            head: Some(head),
            body: Some(br#"{"checked":true}"#.to_vec()),
        },
    )
    .unwrap();
    let (received, wire) = pending.await.unwrap();
    assert_eq!(received.status, 202);
    assert_eq!(received.headers["x-reviewed"], "yes");
    assert_eq!(received.headers["content-encoding"], "gzip");
    if let Some(length) = received.headers.get("content-length") {
        assert_eq!(
            length.to_str().unwrap().parse::<usize>().unwrap(),
            wire.len()
        );
    }
    assert_eq!(
        crate::inspector::decode_content_with_limit(&["gzip".into()], wire.to_vec(), 4096)
            .await
            .unwrap(),
        br#"{"checked":true}"#
    );
    app.shutdown().await.unwrap();
    verify_retained_traffic(&app).await;
    server.abort();
}

async fn verify_retained_traffic(app: &Application) {
    #[cfg(windows)]
    {
        let traffic = app
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap();
        assert!(traffic.sessions.iter().any(|row| {
            row.path == "/checkout"
                && row
                    .caller
                    .process_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case("curl.exe"))
        }));
    }
    let mut preview_rule = rule(
        &serde_json::json!([{"field":"body-text","op":"contains","value":"edited at request"}]),
    );
    preview_rule.direction = BreakpointDirection::Response;
    let preview = app.preview_breakpoint_rule(preview_rule).await.unwrap();
    assert_eq!(preview.matched, 1);
    assert_eq!(preview.examples[0].method, "POST");
}

#[cfg(windows)]
async fn verify_other_caller(app: &Application, proxy: &str, origin: SocketAddr) {
    let output = tokio::process::Command::new("curl.exe")
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            "5",
            "--noproxy",
            "",
            "--proxy",
            &format!("http://{proxy}"),
            "--compressed",
            "-H",
            "x-checkout: original",
            "-H",
            "content-type: application/json",
            "--data-binary",
            "original",
            &format!("http://{origin}/checkout"),
        ])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"original");
    assert_eq!(app.breakpoint_queue_status().paused.len(), 1);
}
