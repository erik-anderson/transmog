//! Synthetic Fiddler Everywhere SAZ fixtures and an opt-in local import check.
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, Cursor, Read, Seek, Write},
    path::Path,
    sync::Arc,
};

use transmog_app::{
    AppConfig, Application, AutoResponseBatchInput, BodyStoreConfig, RequestCommandFormat,
    ResponseSetIntakeDestination, ResponseSetIntakeInput, ResponseSetIntakeMode,
    ResponseSetIntakeSource, ResponseSetIntakeTrafficQuery, SessionQueryInput, TraceImportRequest,
    TraceImportResult, TraceSaveFormat, TraceSaveOptions, TrafficSearchMode, TrafficSearchRequest,
    comparison::{
        ComparisonOptions, ComparisonRequest, ComparisonScope, ComparisonState, ComparisonSubject,
        PairingOptions,
    },
};
use transmog_core::performance::TransportOutcome;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const POST: &str = concat!(
    "POST https://archive.example.test:8443/stamp HTTP/2\r\n",
    ":method: POST\r\n:authority: archive.example.test:8443\r\n",
    ":scheme: https\r\n:path: /stamp?\r\n",
    "content-length: 5\r\nx-colour: violet\r\nx-colour: green\r\n\r\npaint",
);

const H2_METADATA: &str = r#"<Session BitFlags="1" ServerCertificatePolicyErrors="RemoteCertificateNameMismatch">
<PipeInfo CltReuse="true" Reused="true"/>
<CertificateChainInfo>
  <Certificate>
    <CertificateInfo Key="sha256thumbprint" Value="ABCDEF0000000000000000000000000000000000000000000000000000000000"/>
    <CertificateInfo Key="Subject" Value="CN=Archive Fixture &amp; Lab"/>
    <CertificateInfo Key="issuer" Value="CN=Fixture Authority"/>
  </Certificate>
</CertificateChainInfo>
<SessionFlags>
  <SessionFlag N="HTTPS-CLIENT-PROTOCOLVERSION" V="Tls12"/>
  <SessionFlag N="https-client-ciphersuite" V="TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256"/>
  <SessionFlag N="https-server-protocolversion" V="Tls13"/>
  <SessionFlag N="https-server-cipherstrength" V="128"/>
  <SessionFlag N="x-hostip" V="192.0.2.42"/>
  <SessionFlag N="x-serversocket" V="fixture/socket-A"/>
  <SessionFlag N="reused-connect-session-id" V="100"/>
</SessionFlags>
</Session>"#;

fn fixture(path: &Path) {
    let mut zip = ZipWriter::new(File::create(path).unwrap());
    let options = SimpleFileOptions::default();
    zip.add_directory("raw/", options).unwrap();
    for (id, request, response, metadata) in [
        (
            100,
            "CONNECT archive.example.test:8443 HTTP/1.1\r\nHost: archive.example.test:8443\r\n\r\n",
            "HTTP/1.1 200 Connection Established\r\nFiddlerGateway: Fixture Proxy\r\nContent-Length: 20\r\n\r\nFixture tunnel notes",
            r#"<Session BitFlags="2300"><TunnelInfo BytesEgress="1,234" BytesIngress="567"/>
               <SessionFlags><SessionFlag N="x-responsebodytransferlength" V="0"/></SessionFlags></Session>"#,
        ),
        (
            102,
            POST,
            "HTTP/2 201\r\n:status: 201\r\ncontent-length: 3\r\n\r\nink",
            H2_METADATA,
        ),
        (
            103,
            "GET /palette HTTP/2\n:method: GET\n:scheme: https\n:authority: archive.example.test:8443\n:path: /palette\n\n",
            "HTTP/2 204\r\n\r\n",
            H2_METADATA,
        ),
        (
            104,
            "OPTIONS * HTTP/2.0\r\n:method: OPTIONS\r\n:scheme: https\r\n:authority: ARCHIVE.example.test:8443\r\n:path: *\r\nHost: archive.example.test:8443\r\n\r\n",
            "HTTP/2 204\r\n\r\n",
            r#"<Session BitFlags="1"><SessionTimers ClientDoneResponse="2025-01-02T03:04:05Z"/>
               <PipeInfo CltReuse="false" Reused="false"/><SessionFlags>
               <SessionFlag N="reused-connect-session-id" V="100"/></SessionFlags></Session>"#,
        ),
        (
            105,
            "CONNECT unspecified-tunnel.example.test:443 HTTP/1.1\r\nHost: unspecified-tunnel.example.test:443\r\n\r\n",
            "HTTP/1.1 200 Connection Established\r\nFiddlerGateway: Fixture Proxy\r\n\r\n",
            r#"<Session BitFlags="300"><TunnelInfo BytesIngress="17"/><SessionFlags>
               <SessionFlag N="x-responsebodytransferlength" V="0"/>
               <SessionFlag N="https-client-protocol" V="Tls13"/></SessionFlags></Session>"#,
        ),
        (
            106,
            "CONNECT blind.example.test:443 HTTP/1.1\r\nHost: blind.example.test:443\r\n\r\n",
            "HTTP/1.1 200 Connection Established\r\n\r\n",
            r#"<Session BitFlags="1400" ServerCertificatePolicyErrors="None"><TunnelInfo BytesIngress="23"/><SessionFlags><SessionFlag N="https-client-protocol" V="Tls13"/></SessionFlags></Session>"#,
        ),
        (
            107,
            "CONNECT decrypted.example.test:443 HTTP/1.1\r\nHost: decrypted.example.test:443\r\n\r\n",
            "HTTP/1.1 200 Connection Established\r\n\r\n",
            r#"<Session BitFlags="2300"><TunnelInfo BytesIngress="61" BytesEgress="73"/></Session>"#,
        ),
        (
            108,
            "CONNECT upstream-tls.example.test:443 HTTP/1.1\r\nHost: upstream-tls.example.test:443\r\n\r\n",
            "HTTP/1.1 200 Connection Established\r\n\r\n",
            r#"<Session BitFlags="300"><SessionFlags>
               <SessionFlag N="https-server-protocol" V="Tls12"/></SessionFlags></Session>"#,
        ),
        (
            200,
            "CONNECT no-route.example.test:443 HTTP/1.1\r\nHost: no-route.example.test:443\r\n\r\n",
            "HTTP/1.1 502 Fiddler - DNS Lookup Failed\r\n\r\nFixture proxy error",
            r#"<Session BitFlags="300"><SessionFlags>
               <SessionFlag N="x-failsession-when" V="BeforeConnect"/>
               </SessionFlags></Session>"#,
        ),
        (
            205,
            "GET https://archive.example.test/ambiguous HTTP/2\r\n:authority: archive.example.test\r\n:authority: other.example.test\r\n\r\n",
            "HTTP/2 204\r\n\r\n",
            r#"<Session BitFlags="1"/>"#,
        ),
    ] {
        for (suffix, text) in [("c.txt", request), ("s.txt", response), ("m.xml", metadata)] {
            zip.start_file(format!("raw/{id}_{suffix}"), options)
                .unwrap();
            if id == 103 && suffix == "c.txt" {
                let (head, _) = text.rsplit_once('\n').unwrap();
                zip.write_all(head.as_bytes()).unwrap();
                zip.write_all(b"x-label: \xe9\n\n").unwrap();
            } else if id == 104 && suffix == "m.xml" {
                zip.write_all(text.strip_suffix("</Session>").unwrap().as_bytes())
                    .unwrap();
                zip.write_all(b"<SessionMetrics><ClientDoneResponse>metric value</ClientDoneResponse><Oversized>")
                    .unwrap();
                zip.write_all(&[b'a'; 8193]).unwrap();
                zip.write_all(b"</Oversized>").unwrap();
                for index in 0..260 {
                    write!(zip, "<Metric{index:03}>17</Metric{index:03}>").unwrap();
                }
                zip.write_all(b"</SessionMetrics></Session>").unwrap();
            } else {
                zip.write_all(text.as_bytes()).unwrap();
            }
        }
    }
    zip.finish().unwrap();
}

fn app(cache: &Path) -> Application {
    Application::new(AppConfig {
        body_store: Some(BodyStoreConfig::product_default(cache.to_owned())),
        ..Default::default()
    })
    .unwrap()
}

fn request_members(archive: &ZipArchive<impl Read + Seek>) -> Vec<String> {
    archive
        .file_names()
        .map(Result::unwrap)
        .filter(|name| request_member_number(name).is_some())
        .map(std::borrow::Cow::into_owned)
        .collect()
}

fn request_member_number(name: &str) -> Option<u64> {
    name.replace('\\', "/")
        .to_ascii_lowercase()
        .strip_prefix("raw/")?
        .strip_suffix("_c.txt")?
        .parse()
        .ok()
}

async fn import(app: &Application, path: &Path) -> TraceImportResult {
    import_result(app, path)
        .await
        .unwrap_or_else(|_| panic!("SAZ application import failed"))
}

async fn import_result(
    app: &Application,
    path: &Path,
) -> Result<TraceImportResult, transmog_app::AppError> {
    app.import_trace(
        TraceImportRequest {
            path: path.to_owned(),
            password: None,
            operation_id: "SAZ interoperability".into(),
            max_file_bytes: u64::MAX,
        },
        Arc::new(|_| {}),
    )
    .await
}

fn write_triplets(path: &Path, members: &[(&str, &[u8])]) {
    let mut zip = ZipWriter::new(File::create(path).unwrap());
    for &(name, data) in members {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

async fn save_archive(source: &Application, output: &Path, format: TraceSaveFormat) {
    source
        .save_traffic_trace(
            output.into(),
            TraceSaveOptions {
                format,
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn long_certificate_properties_and_tls_facts_survive_desktop_archives() {
    use std::fmt::Write as _;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("certificates.saz");
    let long = "server.example.test,".repeat(1000);
    let key = "extension".repeat(12);
    let mut xml =
        format!(r#"<Session ServerCertificatePolicyErrors="{long}"><CertificateChainInfo>"#);
    for index in 0..33 {
        write!(
            xml,
            r#"<Certificate><CertificateInfo Key="SHA256Thumbprint" Value="{index:064x}"/>"#
        )
        .unwrap();
        if index == 0 {
            for n in 0..18 {
                write!(
                    xml,
                    r#"<CertificateInfo Key="Property{n}" Value="sample"/>"#
                )
                .unwrap();
            }
            write!(xml, r#"<CertificateInfo Key="{key}" Value="{long}"/>"#).unwrap();
        }
        xml.push_str("</Certificate>");
    }
    write!(xml, r#"</CertificateChainInfo><SessionFlags><SessionFlag N="x-transmog-server-tls-group" V="{long}"/>"#).unwrap();
    for n in 0..70 {
        write!(
            xml,
            r#"<SessionFlag N="https-server-fact-{n}" V="sample"/>"#
        )
        .unwrap();
    }
    xml.push_str("</SessionFlags></Session>");
    write_triplets(
        &path,
        &[
            (
                "raw/1_c.txt",
                b"GET https://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n",
            ),
            ("raw/1_s.txt", b"HTTP/1.1 204 No Content\r\n\r\n"),
            ("raw/1_m.xml", xml.as_bytes()),
        ],
    );
    let verify = |application: &Application| {
        let row = all_sessions(application).pop().unwrap();
        let detail = application.session_detail(&row.id).unwrap();
        let tls = detail
            .performance
            .transports
            .iter()
            .find(|transport| transport.leg == "upstream")
            .unwrap()
            .tls
            .as_ref()
            .unwrap();
        assert_eq!(tls.server_chain.len(), 33);
        assert_eq!(tls.server_chain[0].recorded_fields.len(), 19);
        assert_eq!(tls.server_chain[0].recorded_fields[&key], long);
        assert_eq!(tls.details[transmog_saz::FIDDLER_CERTIFICATE_POLICY], long);
        assert_eq!(tls.details["Negotiated group"], long);
        assert_eq!(tls.details["https-server-fact-9"], "sample");
        assert!(!tls.valid());
        assert!(detail.performance.valid_for_capture(true));
        let inspection = application.inspect_certificates(&row.id).unwrap();
        assert_eq!(inspection.certificates.len(), 33);
    };
    let source = app(&root.path().join("cache"));
    assert_eq!(import(&source, &path).await.issues, [] as [String; 0]);
    verify(&source);
    for (name, format) in [
        ("certs.tmcap", TraceSaveFormat::Native),
        ("strict.saz", TraceSaveFormat::SazStrict),
        ("extended.saz", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(name);
        save_archive(&source, &output, format).await;
        let reopened = app(&root.path().join(format!("{name}-cache")));
        assert_eq!(import(&reopened, &output).await.issues, [] as [String; 0]);
        verify(&reopened);
    }
}

#[tokio::test]
async fn conventional_abort_reuse_and_annotations_survive_both_profiles_and_native() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("legacy-metadata.saz");
    write_triplets(&path, &[
        ("raw/1_c.txt", b"GET https://fixture.example.test/aborted HTTP/1.1\r\n\r\n"),
        ("raw/1_s.txt", b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"),
        ("raw/1_m.xml", br#"<Session BitFlags="19" Aborted="true"><PipeInfo CltReuse="false"/><SessionFlags><SessionFlag N="UI-Comments" V="Fixture &amp; annotation"/><SessionFlag N="ui-hide" V="true"/><SessionFlag N="ui-italic" V="true"/></SessionFlags></Session>"#),
        ("raw/2_c.txt", b"GET https://fixture.example.test/missing HTTP/1.1\r\n\r\n"),
        ("raw/2_s.txt", b""),
        ("raw/2_m.xml", br#"<Session><SessionFlags><SessionFlag N="ui-comments" V="Missing fixture response"/></SessionFlags></Session>"#),
        ("raw/3_c.txt", b""),
        ("raw/3_s.txt", b""),
        ("raw/3_m.xml", br#"<Session Aborted="true"><SessionFlags><SessionFlag N="x-transmog-terminal" V="unknown"/><SessionFlag N="ui-comments" V="Metadata only"/></SessionFlags></Session>"#),
    ]);
    let source = app(&root.path().join("legacy-source"));
    let report = import(&source, &path).await;
    assert_eq!(
        report.issues,
        [
            "Session 2: Response was not saved",
            "Session 3: Request was not saved",
            "Session 3: Response was not saved"
        ]
    );
    let native = root.path().join("metadata.tmcap");
    save_archive(&source, &native, TraceSaveFormat::Native).await;
    let reopened = app(&root.path().join("legacy-native"));
    assert_eq!(import(&reopened, &native).await.issues, [] as [String; 0]);
    for (suffix, format) in [
        ("strict", TraceSaveFormat::SazStrict),
        ("extended", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(format!("{suffix}.saz"));
        save_archive(&reopened, &output, format).await;
        let mut zip = transmog_saz::SazArchive::open(
            Cursor::new(std::fs::read(&output).unwrap()),
            transmog_saz::SazImportLimits::default(),
        )
        .unwrap();
        let index = zip.index(|_, _| {}, || false).unwrap();
        let metadata = index
            .sessions
            .iter()
            .map(|session| &session.metadata)
            .find(|metadata| metadata.annotations().contains_key("ui-hide"))
            .unwrap();
        assert!(metadata.aborted);
        assert_eq!(metadata.bit_flags & 0x18, 0x10);
        assert_eq!(metadata.pipe_reuse("client"), Some(false));
        assert_eq!(metadata.pipe_reuse("upstream"), Some(true));
        assert_eq!(
            metadata.annotations()["ui-comments"],
            "Fixture & annotation"
        );
        assert_eq!(metadata.annotations()["ui-italic"], "true");
        let missing = index
            .sessions
            .iter()
            .find(|row| {
                row.metadata
                    .annotations()
                    .get("ui-comments")
                    .is_some_and(|comment| comment == "Missing fixture response")
            })
            .unwrap();
        assert!(!missing.metadata.aborted);
        assert!(missing.metadata.flags["ui-comments"].contains("Transmog placeholder"));
        let metadata_only = index
            .sessions
            .iter()
            .find(|row| {
                row.metadata
                    .annotations()
                    .get("ui-comments")
                    .is_some_and(|comment| comment == "Metadata only")
            })
            .unwrap();
        assert!(metadata_only.metadata.aborted);
        let destination = app(&root.path().join(suffix));
        import(&destination, &output).await;
        let rows = all_sessions(&destination);
        assert_eq!(
            rows.len(),
            3,
            "saved UI annotations must be inert on import"
        );
        let aborted = rows.iter().find(|row| row.path == "/aborted").unwrap();
        let detail = destination.session_detail(&aborted.id).unwrap();
        assert_eq!(aborted.status, Some(200));
        assert_eq!(detail.terminal_state, "failed");
    }
}

#[tokio::test]
async fn stacked_transfer_codings_are_inspectable_and_unsupported_framing_keeps_the_head() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("transfer.saz");
    let compressed = [
        31, 139, 8, 0, 0, 0, 0, 0, 0, 255, 75, 203, 172, 40, 41, 45, 74, 85, 40, 41, 74, 204, 43,
        78, 75, 45, 82, 72, 206, 207, 43, 73, 205, 43, 1, 0, 248, 190, 89, 34, 24, 0, 0, 0,
    ];
    let mut chunk = format!("{:X}\r\n", compressed.len()).into_bytes();
    chunk.extend_from_slice(&compressed);
    chunk.extend_from_slice(b"\r\n0\r\nX-Fixture: trailer\r\n\r\n");
    let mut response = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    response.extend_from_slice(&chunk);
    let mut request = b"POST https://fixture.example.test/stacked HTTP/1.1\r\nContent-Type: text/plain\r\nTransfer-Encoding: gzip, chunked\r\n\r\n".to_vec();
    request.extend_from_slice(&chunk);
    let mut opaque = b"POST https://fixture.example.test/opaque-coding HTTP/1.1\r\nContent-Encoding: fixture\r\nTransfer-Encoding: gzip, chunked\r\n\r\n".to_vec();
    opaque.extend_from_slice(&chunk);
    let mut nominated = b"POST https://fixture.example.test/nominated-coding HTTP/1.1\r\nConnection: content-encoding\r\nTransfer-Encoding: gzip, chunked\r\n\r\n".to_vec();
    nominated.extend_from_slice(&chunk);
    let too_many = format!(
        "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: {}gzip\r\n\r\nsynthetic",
        "gzip, ".repeat(transmog_capture::MAX_SAVED_BODY_CONTENT_CODINGS - 1)
    );
    write_triplets(&path, &[
        ("raw/1_c.txt", &request),
        ("raw/1_s.txt", &response),
        ("raw/2_c.txt", b"GET https://fixture.example.test/unsupported HTTP/1.1\r\n\r\n"),
        ("raw/2_s.txt", b"HTTP/1.1 202 Accepted\r\nTransfer-Encoding: example, chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"),
        ("raw/3_c.txt", b"GET https://fixture.example.test/excess-codings HTTP/1.1\r\n\r\n"),
        ("raw/3_s.txt", too_many.as_bytes()),
        ("raw/4_c.txt", b"POST https://fixture.example.test/chunked HTTP/1.1\r\nTransfer-Encoding: chunked\r\nTrailer: X-Fixture\r\n\r\n3\r\nabc\r\n0\r\nX-Fixture: example\r\n\r\n"),
        ("raw/4_s.txt", b"HTTP/1.1 200 OK\r\n\r\n"),
        ("raw/5_c.txt", b"POST https://fixture.example.test/unavailable-body HTTP/1.1\r\nTransfer-Encoding: fixture, chunked\r\n\r\n"),
        ("raw/5_s.txt", b"HTTP/1.1 200 OK\r\nTransfer-Encoding: fixture, chunked\r\n\r\n"),
        ("raw/6_c.txt", &opaque),
        ("raw/6_s.txt", b"HTTP/1.1 200 OK\r\n\r\n"),
        ("raw/7_c.txt", b"GET https://fixture.example.test/truncated-chunks HTTP/1.1\r\n\r\n"),
        ("raw/7_s.txt", b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n3\r\nabc\r\n"),
        ("raw/8_c.txt", &nominated),
        ("raw/8_s.txt", b"HTTP/1.1 200 OK\r\n\r\n"),
    ]);
    let source = app(&root.path().join("transfer-source"));
    let report = import(&source, &path).await;
    assert_eq!(
        report.issues,
        [
            "Session 2: Response body uses unsupported transfer framing",
            "Session 5: Request body uses unsupported transfer framing",
            "Session 5: Response body uses unsupported transfer framing",
            "Session 7: body framing or checksum unavailable"
        ]
    );
    let rows = all_sessions(&source);
    assert!(
        rows.iter()
            .any(|row| row.path == "/unsupported" && row.status == Some(202))
    );
    let layered = rows
        .iter()
        .find(|row| row.path == "/excess-codings")
        .unwrap();
    assert!(
        source
            .session_detail(&layered.id)
            .unwrap()
            .stored_bodies
            .iter()
            .any(|body| body.boundary == "client-response" && body.retained_bytes == 9)
    );
    assert_stacked_body(&source).await;
    assert_stacked_replay_headers(&source, &rows);
    assert_stacked_round_trips(&source, root.path()).await;
}

fn assert_stacked_replay_headers(source: &Application, rows: &[transmog_app::SessionSummary]) {
    let stacked = rows.iter().find(|row| row.path == "/stacked").unwrap();
    let (captured, _) = source
        .captured_request_head(&stacked.id, "client-request")
        .unwrap();
    let (replay, _) = source
        .captured_request_replay_head(&stacked.id, "client-request")
        .unwrap();
    assert!(
        !captured
            .headers
            .iter()
            .any(|field| field.name.eq_ignore_ascii_case("content-encoding"))
    );
    assert!(
        replay
            .headers
            .iter()
            .any(|field| field.name.eq_ignore_ascii_case("content-encoding")
                && field.value == "gzip")
    );
    let replay_command = source
        .request_command(&stacked.id, RequestCommandFormat::Curl)
        .unwrap();
    assert!(
        replay_command
            .notices
            .iter()
            .any(|notice| notice.contains("saved transfer compression as Content-Encoding"))
    );
    let opaque = rows
        .iter()
        .find(|row| row.path == "/opaque-coding")
        .unwrap();
    let (replay, _) = source
        .captured_request_replay_head(&opaque.id, "client-request")
        .unwrap();
    assert!(
        replay
            .headers
            .iter()
            .any(|field| field.name.eq_ignore_ascii_case("content-encoding")
                && field.value == "fixture, gzip")
    );
    assert_nominated_replay_is_blocked(source);
}

fn assert_nominated_replay_is_blocked(source: &Application) {
    let nominated = all_sessions(source)
        .into_iter()
        .find(|row| row.path == "/nominated-coding")
        .unwrap();
    assert!(
        source
            .request_command(&nominated.id, RequestCommandFormat::Curl)
            .is_err()
    );
    assert!(source.composer_source(&nominated.id).is_err());
    assert!(
        source
            .captured_request_replay_head(&nominated.id, "client-request")
            .is_err()
    );
}

async fn assert_stacked_round_trips(source: &Application, root: &Path) {
    for (name, format) in [
        ("transfer.tmcap", TraceSaveFormat::Native),
        ("transfer-strict.saz", TraceSaveFormat::SazStrict),
        ("transfer-extended.saz", TraceSaveFormat::SazExtended),
    ] {
        let output = root.join(name);
        save_archive(source, &output, format).await;
        let reopened = app(&root.join(format!("{name}-cache")));
        import(&reopened, &output).await;
        assert_stacked_body(&reopened).await;
        assert_nominated_replay_is_blocked(&reopened);
    }
    let workspace = root.join("transfer-workspace.tmcap");
    let review = source.review_traffic_export(None).unwrap();
    source
        .save_workspace_capture(workspace.clone(), review.id)
        .await
        .unwrap();
    let reopened = app(&root.join("transfer-workspace-cache"));
    import(&reopened, &workspace).await;
    let rows = all_sessions(&reopened);
    // Unsupported framing preserves the wire length. A truncated chunk stream
    // has no verified payload length, so its framing bytes must not count.
    for (path, observed) in [("/unsupported", 13), ("/truncated-chunks", 0)] {
        let row = rows.iter().find(|row| row.path == path).unwrap();
        let detail = reopened.session_detail(&row.id).unwrap();
        let lost = detail
            .stored_bodies
            .iter()
            .find(|body| body.boundary == "client-response")
            .unwrap();
        assert_eq!(lost.observed_bytes, observed, "{path}");
        assert_eq!(lost.retained_bytes, 0);
        assert_ne!(lost.availability, transmog_app::BodyAvailability::Complete);
    }
    let har = root.join("transfer.har");
    save_archive(source, &har, TraceSaveFormat::Har).await;
    let entries: serde_json::Value = serde_json::from_slice(&std::fs::read(&har).unwrap()).unwrap();
    let chunked = entries["log"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["request"]["url"] == "https://fixture.example.test/chunked")
        .unwrap();
    assert_eq!(chunked["request"]["postData"]["text"], "abc");
    assert!(
        !chunked["request"]["headers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| {
                field["name"].as_str().is_some_and(|name| {
                    name.eq_ignore_ascii_case("transfer-encoding")
                        || name.eq_ignore_ascii_case("trailer")
                })
            })
    );
    let reopened = app(&root.join("transfer-har-cache"));
    import(&reopened, &har).await;
    assert_stacked_body(&reopened).await;
    assert_nominated_replay_is_blocked(&reopened);
    let unavailable = all_sessions(&reopened)
        .into_iter()
        .find(|row| row.path == "/unavailable-body")
        .unwrap();
    let detail = reopened.session_detail(&unavailable.id).unwrap();
    assert_eq!(detail.stored_bodies.len(), 2);
    for body in &detail.stored_bodies {
        assert_ne!(body.availability, transmog_app::BodyAvailability::Complete);
    }
}

#[tokio::test]
async fn response_only_304_keeps_advertised_transfer_headers() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("response-only.saz");
    write_triplets(
        &path,
        &[(
            "raw/1_s.txt",
            b"HTTP/1.1 304 Not Modified\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
        )],
    );
    let source = app(&root.path().join("response-only"));
    assert_eq!(
        import(&source, &path).await.issues,
        ["Session 1: Request was not saved"]
    );
    let output = root.path().join("response-only-strict.saz");
    save_archive(&source, &output, TraceSaveFormat::SazStrict).await;
    let mut archive = transmog_saz::SazArchive::open(
        Cursor::new(std::fs::read(&output).unwrap()),
        transmog_saz::SazImportLimits::default(),
    )
    .unwrap();
    let index = archive.index(|_, _| {}, || false).unwrap();
    let response = index.sessions[0].response.as_ref().unwrap();
    assert_eq!(response.response_head().unwrap().status, 304);
    assert_eq!(
        response.headers.values("transfer-encoding").next(),
        Some(b"gzip, chunked".as_slice())
    );
    assert_eq!(response.body.wire_bytes, 0);
}

#[tokio::test]
async fn opaque_content_coding_is_not_removed_from_replay() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("opaque-headers.saz");
    write_triplets(&path, &[
        ("raw/1_c.txt", b"POST https://fixture.example.test/opaque HTTP/1.1\r\nContent-Encoding: \x80\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"),
        ("raw/1_s.txt", b"HTTP/1.1 200 OK\r\n\r\n"),
        ("raw/2_c.txt", b"POST https://fixture.example.test/opaque-stacked HTTP/1.1\r\nContent-Encoding: \x80\r\nTransfer-Encoding: gzip, chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"),
        ("raw/2_s.txt", b"HTTP/1.1 200 OK\r\n\r\n"),
    ]);
    let source = app(&root.path().join("opaque-headers-cache"));
    assert_eq!(
        import(&source, &path).await.issues,
        ["Session 2: Request body uses unsupported transfer framing"]
    );
    for row in all_sessions(&source) {
        assert!(
            source
                .request_command(&row.id, RequestCommandFormat::Curl)
                .is_err()
        );
        assert!(
            source
                .captured_request_replay_head(&row.id, "client-request")
                .is_err()
        );
    }
}

#[tokio::test]
async fn workspace_save_retains_only_verified_incomplete_entity_prefixes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("prefix.saz");
    write_triplets(
        &path,
        &[
            (
                "raw/1_c.txt",
                b"GET https://fixture.example.test/retained-prefix HTTP/1.1\r\n\r\n",
            ),
            (
                "raw/1_s.txt",
                b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc",
            ),
            (
                "raw/2_c.txt",
                b"GET https://fixture.example.test/excess-bytes HTTP/1.1\r\n\r\n",
            ),
            (
                "raw/2_s.txt",
                b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nabc",
            ),
            (
                "raw/3_c.txt",
                b"GET https://fixture.example.test/invalid-length HTTP/1.1\r\n\r\n",
            ),
            (
                "raw/3_s.txt",
                b"HTTP/1.1 200 OK\r\nContent-Length: +9\r\n\r\nabc",
            ),
            (
                "raw/4_c.txt",
                b"GET https://fixture.example.test/conflicting-framing HTTP/1.1\r\n\r\n",
            ),
            (
                "raw/4_s.txt",
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\nContent-Length: 9\r\n\r\nabc",
            ),
        ],
    );
    let source = app(&root.path().join("prefix-cache"));
    import(&source, &path).await;
    let review = source.review_traffic_export(None).unwrap();
    let workspace = root.path().join("prefix.tmcap");
    source
        .save_workspace_capture(workspace.clone(), review.id)
        .await
        .unwrap();
    let reopened = app(&root.path().join("prefix-workspace-cache"));
    import(&reopened, &workspace).await;
    for application in [&source, &reopened] {
        for (path, retained) in [
            ("/retained-prefix", 3),
            ("/excess-bytes", 0),
            ("/invalid-length", 0),
            ("/conflicting-framing", 0),
        ] {
            let row = all_sessions(application)
                .into_iter()
                .find(|row| row.path == path)
                .unwrap();
            let detail = application.session_detail(&row.id).unwrap();
            let body = detail
                .stored_bodies
                .iter()
                .find(|body| body.boundary == "client-response")
                .unwrap();
            assert_eq!(body.retained_bytes, retained);
            assert_ne!(body.availability, transmog_app::BodyAvailability::Complete);
        }
    }
}

#[tokio::test]
async fn har_keeps_the_extended_websocket_replay_guard() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("extended-request.saz");
    write_triplets(&path, &[
        ("raw/1_c.txt", b"CONNECT /fixture HTTP/3\r\n:scheme: https\r\n:authority: fixture.example.test\r\n:path: /fixture\r\n:protocol: websocket\r\n\r\n"),
        ("raw/1_s.txt", b"HTTP/3 403\r\n\r\n"),
    ]);
    let source = app(&root.path().join("extended-cache"));
    import(&source, &path).await;
    let har = root.path().join("extended-request.har");
    save_archive(&source, &har, TraceSaveFormat::Har).await;
    let reopened = app(&root.path().join("har-extended-cache"));
    import(&reopened, &har).await;
    let row = all_sessions(&reopened).pop().unwrap();
    let error = reopened
        .request_command(&row.id, RequestCommandFormat::Curl)
        .unwrap_err();
    assert!(error.message.contains("WebSocket extended CONNECT"));
}

async fn assert_stacked_body(application: &Application) {
    let row = all_sessions(application)
        .into_iter()
        .find(|row| row.path == "/stacked")
        .unwrap();
    for boundary in ["client-request", "client-response"] {
        let body = application
            .inspect_body(transmog_app::BodyInspectionRequest {
                session_id: row.id.clone(),
                boundary: boundary.into(),
                representation: transmog_app::BodyRepresentation::OriginalText,
                decode_content: true,
                offset: 0,
                max_bytes: None,
            })
            .await
            .unwrap();
        assert_eq!(body.display, "fixture transfer content");
    }
    let source = application.composer_source(&row.id).unwrap();
    assert!(source.body_available);
    assert!(
        source
            .headers
            .iter()
            .any(|field| field.name.eq_ignore_ascii_case("content-encoding")
                && field.value == "gzip")
    );
    let command = application
        .request_command(&row.id, RequestCommandFormat::Curl)
        .unwrap();
    assert!(
        command
            .text
            .to_ascii_lowercase()
            .contains("content-encoding: gzip")
    );
}

#[tokio::test]
async fn websocket_history_is_inspectable_after_native_and_saz_round_trips() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("frames.saz");
    let mut frames = b"\r\n".to_vec();
    for (id, direction, frame) in [
        (1, "Response", b"\x01\x02he".as_slice()),
        (2, "Request", b"\x82\x82\x01\x02\x03\x04\x01\xfd".as_slice()),
        (3, "Response", b"\x80\x03llo".as_slice()),
        (4, "Response", b"\x88\x04\x03\xe8ok".as_slice()),
    ] {
        let time = if id == 4 {
            "0001-01-01T00:00:00"
        } else {
            "2025-01-02T03:04:05.1234567+00:00"
        };
        write!(
            frames,
            "{direction}-Length: {}\r\nID: {id}\r\nDoneRead: {time}\r\n\r\n",
            frame.len()
        )
        .unwrap();
        frames.extend_from_slice(frame);
        frames.extend_from_slice(b"\r\n");
    }
    let partial = b"Response-Length: 4\r\n\r\n\x81\x02ok\r\nResponse-Length: 3\r\n\r\n\x01\x01x\r\nRequest-Length: 7\r\n\r\n\x01\x81\0\0\0\0y\r\n";
    let crowded = "X-Fixture: recorded\r\n".repeat(1024);
    let h2_request = format!(
        "CONNECT /socket-h2 HTTP/2\r\n:scheme: https\r\n:authority: fixture.example.test\r\n:path: /socket-h2\r\n:protocol: websocket\r\n{crowded}\r\n"
    );
    let h2_response = format!("HTTP/2 200\r\n{crowded}\r\n");
    write_triplets(&path, &[
        ("raw/1_c.txt", b"GET https://fixture.example.test/socket HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"),
        ("raw/1_s.txt", b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"),
        ("raw/1_m.xml", br#"<Session BitFlags="40001"/>"#),
        ("raw/1_w.txt", &frames),
        ("raw/2_c.txt", b"GET https://fixture.example.test/ordinary HTTP/1.1\r\n\r\n"),
        ("raw/2_s.txt", b"HTTP/1.1 200 OK\r\n\r\n"),
        ("raw/2_w.txt", &frames),
        ("raw/3_c.txt", h2_request.as_bytes()),
        ("raw/3_s.txt", h2_response.as_bytes()),
        ("raw/3_w.txt", &frames),
        ("raw/4_c.txt", b"GET https://fixture.example.test/partial HTTP/1.1\r\nUpgrade: websocket\r\n\r\n"),
        ("raw/4_s.txt", b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n"),
        ("raw/4_w.txt", partial),
        ("raw/5_c.txt", b"CONNECT /socket-h3 HTTP/3\r\n:scheme: https\r\n:authority: fixture.example.test\r\n:path: /socket-h3\r\n:protocol: websocket\r\n\r\n"),
        ("raw/5_s.txt", b"HTTP/3 200\r\n\r\n"),
        ("raw/5_w.txt", b""),
        ("raw/6_c.txt", b"GET https://fixture.example.test/no-frames HTTP/1.1\r\nUpgrade: websocket\r\n\r\n"),
        ("raw/6_s.txt", b"HTTP/1.1 101 Switching Protocols\r\n\r\n"),
        ("raw/6_w.txt", b""),
        ("raw/7_c.txt", b"GET https://fixture.example.test/unavailable-history HTTP/1.1\r\nUpgrade: websocket\r\n\r\n"),
        ("raw/7_s.txt", b"HTTP/1.1 101 Switching Protocols\r\n\r\n"),
        ("raw/7_w.txt", b"Broken frame list\r\n"),
        ("raw/8_c.txt", b"GET https://fixture.example.test/incomplete-handshake HTTP/1.1\r\nUpgrade: websocket\r\n\r\n"),
        ("raw/8_w.txt", b"Response-Length: 3\r\n\r\n\x01\x01x\r\n"),
        ("raw/9_w.txt", &frames),
        ("raw/9_m.xml", br#"<Session BitFlags="40000"/>"#),
        ("raw/10_c.txt", b"GET https://fixture.example.test/missing-history HTTP/1.1\r\nUpgrade: websocket\r\n\r\n"),
        ("raw/10_s.txt", b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n"),
        ("raw/11_c.txt", b"CONNECT /incomplete-h2 HTTP/2\r\n:scheme: https\r\n:authority: fixture.example.test\r\n:path: /incomplete-h2\r\n:protocol: websocket\r\n\r\n"),
        ("raw/11_w.txt", &frames),
        ("raw/12_c.txt", b"CONNECT /rejected-h3?room=fixture HTTP/3\r\n:scheme: https\r\n:authority: fixture.example.test\r\n:path: /rejected-h3?room=fixture\r\n:protocol: websocket\r\n\r\n"),
        ("raw/12_s.txt", b"HTTP/3 403\r\n\r\n"),
        ("raw/13_m.xml", br#"<Session BitFlags="40000"/>"#),
        ("raw/14_s.txt", b"HTTP/2 202\r\n\r\n"),
        ("raw/14_m.xml", br#"<Session BitFlags="40000"/>"#),
        ("raw/14_w.txt", &frames),
        ("raw/15_c.txt", b"GET https://fixture.example.test/other-upgrade HTTP/1.1\r\nUpgrade: websocket, h2c\r\n\r\n"),
        ("raw/15_s.txt", b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: h2c\r\n\r\n"),
    ]);
    let source = app(&root.path().join("stream-source"));
    assert_eq!(
        import(&source, &path).await.issues,
        [
            "Session 8: Response was not saved",
            "Session 9: Request was not saved",
            "Session 9: Response was not saved",
            "Session 11: Response was not saved",
            "Session 13: Request was not saved",
            "Session 13: Response was not saved",
            "Session 14: Request was not saved",
            "Session 2: The WebSocket history does not match the saved HTTP handshake.",
            "Session 4: The archive ends with an unfinished WebSocket message.",
            "Session 7: WebSocket history could not be read from the archive.",
            "Session 8: The archive ends with an unfinished WebSocket message."
        ]
    );
    assert_fixture_stream(&source);
    for (name, format) in [
        ("stream.tmcap", TraceSaveFormat::Native),
        ("stream-strict.saz", TraceSaveFormat::SazStrict),
        ("stream-extended.saz", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(name);
        save_archive(&source, &output, format).await;
        let reopened = app(&root.path().join(format!("{name}-cache")));
        assert_eq!(import(&reopened, &output).await.issues, [] as [String; 0]);
        assert_fixture_stream(&reopened);
    }
}

fn assert_fixture_stream(application: &Application) {
    let rows = all_sessions(application);
    assert_fixture_stream_coverage(application, &rows);
    let row = rows.iter().find(|row| row.path == "/socket").unwrap();
    assert_fixture_stream_messages(application, row);
}

fn assert_fixture_stream_coverage(
    application: &Application,
    rows: &[transmog_app::SessionSummary],
) {
    let stream = |id: &str| application.session_detail(id).unwrap().stream.unwrap();
    let ordinary = rows.iter().find(|row| row.path == "/ordinary").unwrap();
    assert_eq!(ordinary.status, Some(200));
    assert!(ordinary.stream_protocol.is_none());
    let other_upgrade = rows
        .iter()
        .find(|row| row.path == "/other-upgrade")
        .unwrap();
    assert!(other_upgrade.stream_protocol.is_none());
    for path in ["/socket-h2", "/socket-h3"] {
        let socket = rows.iter().find(|row| row.path == path).unwrap();
        assert_eq!(socket.status, Some(200));
        assert_eq!(socket.method, "CONNECT");
        assert!(socket.stream_protocol.is_some());
        assert_eq!(stream(&socket.id).lifetime.boundary, "incomplete");
    }
    for path in ["/no-frames", "/unavailable-history", "/missing-history"] {
        let socket = rows.iter().find(|row| row.path == path).unwrap();
        let detail = application.session_detail(&socket.id).unwrap();
        let summary = detail.stream.unwrap();
        assert_eq!(summary.retained, 0);
        assert_eq!(summary.opened_at, None);
        assert_eq!(
            detail
                .diagnostics
                .iter()
                .any(|note| note.contains("original WebSocket history was unavailable")),
            path != "/no-frames"
        );
    }
    let partial = rows.iter().find(|row| row.path == "/partial").unwrap();
    let detail = application.session_detail(&partial.id).unwrap();
    assert_eq!(detail.stream.unwrap().retained, 1);
    assert!(
        detail
            .diagnostics
            .iter()
            .any(|note| note.contains("2 observations were unavailable"))
    );
    let handshake = rows
        .iter()
        .find(|row| row.path == "/incomplete-handshake")
        .unwrap();
    assert_eq!(handshake.status, None);
    let history = stream(&handshake.id);
    assert_eq!(history.retained, 0);
    assert_eq!(history.lifetime.boundary, "incomplete");
    let h2 = rows
        .iter()
        .find(|row| row.path == "/incomplete-h2")
        .unwrap();
    assert_eq!(h2.status, None);
    assert_eq!(h2.method, "CONNECT");
    assert_eq!(stream(&h2.id).retained, 3);
    let rejected = rows
        .iter()
        .find(|row| row.url.ends_with("/rejected-h3?room=fixture"))
        .unwrap();
    assert_eq!(rejected.method, "CONNECT");
    assert_eq!(rejected.status, Some(403));
    assert!(rejected.stream_protocol.is_none());
    let command = application
        .request_command(&rejected.id, RequestCommandFormat::Curl)
        .unwrap_err();
    assert!(command.message.contains("WebSocket extended CONNECT"));
    let composer = application.composer_source(&rejected.id).unwrap_err();
    assert!(composer.message.contains("WebSocket extended CONNECT"));
    let prepared = application
        .captured_request_replay_head(&rejected.id, "client-request")
        .unwrap_err();
    assert!(prepared.message.contains("WebSocket extended CONNECT"));
    let mut without_heads = rows
        .iter()
        .filter(|row| {
            row.status.is_none()
                && !["/incomplete-handshake", "/incomplete-h2"].contains(&row.path.as_str())
        })
        .map(|row| stream(&row.id).retained)
        .collect::<Vec<_>>();
    without_heads.sort_unstable();
    assert_eq!(without_heads, [0, 3]);
    let response_only = rows.iter().find(|row| row.status == Some(202)).unwrap();
    assert_eq!(stream(&response_only.id).retained, 3);
    let detail = application.session_detail(&response_only.id).unwrap();
    let reason = detail
        .performance
        .protocols
        .iter()
        .find(|protocol| protocol.boundary == "client-response")
        .unwrap();
    assert_eq!(reason.reason.as_deref(), Some(""));
}

fn assert_fixture_stream_messages(application: &Application, row: &transmog_app::SessionSummary) {
    let page = application
        .stream_page(&transmog_app::StreamQuery {
            session_id: row.id.clone(),
            offset: 0,
            limit: 10,
            tail: false,
            anchor: None,
            sender: None,
            controls: true,
            search: String::new(),
        })
        .unwrap();
    assert_eq!(page.rows.len(), 3);
    let summary = page.summary.unwrap();
    assert_eq!(summary.last_activity, Some(1_735_787_045_123));
    assert_eq!(summary.lifetime.boundary, "incomplete");
    assert_eq!(summary.lifetime.duration_ms, None);
    assert_eq!(summary.opened_at, None);
    assert_eq!(
        summary.state.status,
        transmog_core::stream::StreamStatus::Unknown
    );
    for (row_data, (sender, kind, payload)) in page.rows.iter().zip([
        ("client", "binary", b"\0\xff".as_slice()),
        ("server", "text", b"hello".as_slice()),
        ("server", "close", b"ok".as_slice()),
    ]) {
        let message = application
            .stream_message(&row.id, row_data.sequence)
            .unwrap();
        assert_eq!(
            (
                message.sender.as_str(),
                message.kind.as_str(),
                message.payload.as_ref()
            ),
            (sender, kind, payload)
        );
        if kind == "close" {
            assert_eq!(message.at_millis, 0);
            assert_eq!(message.close_code, Some(1000));
        } else {
            assert_eq!(message.at_millis, 1_735_787_045_123);
        }
    }
}

#[tokio::test]
async fn asterisk_options_is_distinct_from_options_at_the_origin_root() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("options.saz");
    let mut zip = ZipWriter::new(File::create(&path).unwrap());
    for (index, target) in ["*", "/"].into_iter().enumerate() {
        let request = format!(
            "OPTIONS {target} HTTP/2\r\n:scheme: https\r\n:authority: options.example.test:8443\r\n:path: {target}\r\n\r\n"
        );
        for (suffix, contents) in [
            ("c.txt", request.as_str()),
            (
                "s.txt",
                "HTTP/2 200\r\ncontent-type: text/html\r\ncontent-length: 11\r\n\r\n<p>demo</p>",
            ),
            ("m.xml", r#"<Session BitFlags="1"/>"#),
        ] {
            zip.start_file(
                format!("raw/{}_{suffix}", index + 1),
                SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(contents.as_bytes()).unwrap();
        }
    }
    zip.finish().unwrap();

    let app = app(&root.path().join("cache"));
    assert_eq!(import(&app, &path).await.issues, [] as [String; 0]);
    let rows = all_sessions(&app);
    let asterisk = rows.iter().find(|row| row.path == "*").unwrap();
    let slash = rows.iter().find(|row| row.path == "/").unwrap();
    assert_eq!(asterisk.url, slash.url);
    let scope = |id: &str| ComparisonScope::Selected {
        ids: vec![id.into()],
    };
    let comparison = app
        .compare_captures(
            "compare-options-captures".into(),
            scope(&asterisk.id),
            scope(&slash.id),
            PairingOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!((comparison.left_only, comparison.right_only), (1, 1));

    let subject = |id: &str| ComparisonSubject::Exchange {
        id: id.into(),
        request_boundary: "client-request".into(),
        response_boundary: "client-response".into(),
    };
    let comparison = app
        .compare_evidence(
            ComparisonRequest {
                operation_id: "compare-options-messages".into(),
                left: subject(&asterisk.id),
                right: subject(&slash.id),
                options: ComparisonOptions::default(),
            },
            [None, None],
        )
        .await
        .unwrap();
    let row = comparison
        .rows
        .iter()
        .find(|row| row.field == "Method and URL")
        .unwrap();
    assert_eq!(row.state, ComparisonState::Different);
    assert!(row.left.starts_with("OPTIONS *"));

    assert_asterisk_is_searchable(&app, asterisk, slash).await;
    assert_asterisk_breakpoint_preview(&app, &asterisk.url).await;
    assert_asterisk_exact_rules_unavailable(&app, &asterisk.id).await;
    let denied = app
        .prepare_captured_page(asterisk.id.clone(), Arc::default())
        .await
        .err()
        .unwrap();
    assert!(denied.message.contains("with a URL path"));
    let choices = app.captured_page_choices(&asterisk.id).unwrap();
    assert_eq!(choices.pages.len(), 1);
    assert_eq!(choices.pages[0].id, slash.id);
}

async fn assert_asterisk_breakpoint_preview(app: &Application, origin: &str) {
    use transmog_session::{
        BreakpointCapture, BreakpointCondition, BreakpointDirection, BreakpointField,
        BreakpointFilter, BreakpointMode, BreakpointOperator, BreakpointRule,
    };
    let preview = app
        .preview_breakpoint_rule(BreakpointRule {
            id: "fixture-options".into(),
            name: "Fixture OPTIONS".into(),
            enabled: true,
            mode: BreakpointMode::Every,
            direction: BreakpointDirection::Request,
            capture: BreakpointCapture::Head,
            filter: BreakpointFilter {
                conditions: vec![BreakpointCondition {
                    field: BreakpointField::Method,
                    op: BreakpointOperator::Is,
                    name: None,
                    value: Some("OPTIONS".into()),
                    upper: None,
                    negate: false,
                }],
                ..Default::default()
            },
        })
        .await
        .unwrap();
    assert_eq!(preview.matched, 2);
    assert_eq!(preview.examples.len(), 2);
    assert!(
        preview
            .examples
            .iter()
            .all(|example| example.method == "OPTIONS" && example.url == origin)
    );
    assert_eq!(
        preview
            .examples
            .iter()
            .filter_map(|example| example.request_target)
            .collect::<Vec<_>>(),
        ["*"]
    );
}

async fn assert_asterisk_is_searchable(
    app: &Application,
    asterisk: &transmog_app::SessionSummary,
    slash: &transmog_app::SessionSummary,
) {
    for pattern in ["*", "OPTIONS *"] {
        let page = app
            .query_sessions(SessionQueryInput {
                search: Some(pattern.into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].id, asterisk.id);
    }
    for (pattern, expected) in [
        (
            asterisk.url.as_str(),
            HashSet::from([&asterisk.id, &slash.id]),
        ),
        ("OPTIONS *", HashSet::from([&asterisk.id])),
    ] {
        let result = app
            .search_traffic(
                TrafficSearchRequest {
                    operation_id: "find-options".into(),
                    pattern: pattern.into(),
                    mode: TrafficSearchMode::Text,
                    case_sensitive: true,
                    ignore_diacritics: false,
                    metadata: true,
                    request_headers: false,
                    response_headers: false,
                    request_bodies: false,
                    response_bodies: false,
                    body_limit_bytes: None,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        assert_eq!(result.ids.iter().collect::<HashSet<_>>(), expected);
    }
}

async fn assert_asterisk_exact_rules_unavailable(app: &Application, id: &str) {
    let picker = app
        .query_response_set_intake_traffic(ResponseSetIntakeTrafficQuery {
            offset: 0,
            search: String::new(),
            selected_ids: vec![id.into()],
        })
        .unwrap();
    let unavailable = picker.rows.iter().find(|row| row.id == id).unwrap();
    assert!(
        unavailable
            .unavailable_reason
            .as_deref()
            .unwrap()
            .contains("exact-match rule")
    );
    let generation = app.automation_status().generation;
    let error = app
        .review_response_set_intake(&ResponseSetIntakeInput {
            generation,
            source: ResponseSetIntakeSource::Traffic {
                ids: vec![id.into()],
            },
            destination: ResponseSetIntakeDestination::New {
                id: "options-set".into(),
                name: "Options set".into(),
                notes: String::new(),
            },
            mode: ResponseSetIntakeMode::Copy,
            acknowledge_overlaps: false,
        })
        .unwrap_err();
    assert!(error.message.contains("exact-match rule"));
    let error = app
        .create_autoresponse_batch(AutoResponseBatchInput {
            ids: vec![id.into()],
            generation,
        })
        .await
        .unwrap_err();
    assert!(error.message.contains("exact-match rule"));
    assert_eq!(app.automation_status().generation, generation);
}

#[tokio::test]
async fn bodyless_head_responses_keep_advertised_framing_in_both_saz_profiles() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("head.saz");
    let mut zip = ZipWriter::new(File::create(&path).unwrap());
    let framing = ["Content-Length: 5000", "Transfer-Encoding: chunked"];
    for (index, field) in framing.iter().enumerate() {
        let request = format!(
            "HEAD http://head.example.test/resource-{index} HTTP/1.1\r\nHost: head.example.test\r\n\r\n"
        );
        let response = format!("HTTP/1.1 200 OK\r\n{field}\r\n\r\n");
        for (suffix, text) in [("c.txt", request), ("s.txt", response)] {
            zip.start_file(
                format!("raw/{}_{suffix}", index + 1),
                SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        if index == 0 {
            zip.start_file("raw/1_m.xml", SimpleFileOptions::default())
                .unwrap();
            zip.write_all("<Session><SessionMetrics><http.duration>17</http.duration><_elapsed>23</_elapsed><durée>31</durée></SessionMetrics></Session>".as_bytes()).unwrap();
        }
    }
    zip.finish().unwrap();
    let source = app(&root.path().join("source-cache"));
    assert_eq!(import(&source, &path).await.issues, [] as [String; 0]);

    for (name, format) in [
        ("strict", TraceSaveFormat::SazStrict),
        ("extended", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(format!("{name}.saz"));
        source
            .save_traffic_trace(
                output.clone(),
                TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut zip = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        let responses = request_members(&zip)
            .iter()
            .map(|request| {
                let response = format!("{}_s.txt", request.strip_suffix("_c.txt").unwrap());
                let mut text = String::new();
                zip.by_name(&response)
                    .unwrap()
                    .read_to_string(&mut text)
                    .unwrap();
                text
            })
            .collect::<Vec<_>>();
        for field in framing {
            assert!(
                responses
                    .iter()
                    .any(|response| response.ends_with(&format!("\r\n{field}\r\n\r\n"))),
                "{name} must preserve {field} without an entity"
            );
        }
        let reopened = app(&root.path().join(name));
        assert_eq!(import(&reopened, &output).await.issues, [] as [String; 0]);
        assert!(
            all_sessions(&reopened)
                .iter()
                .all(|row| row.response_bytes == 0)
        );
        let metric_source = all_sessions(&reopened)
            .into_iter()
            .find(|row| row.path == "/resource-0")
            .unwrap();
        let metrics = reopened
            .session_detail(&metric_source.id)
            .unwrap()
            .saved_evidence;
        assert_eq!(metrics["http.duration"], "17");
        assert_eq!(metrics["_elapsed"], "23");
        assert_eq!(metrics["durée"], "31");
    }
}

#[tokio::test]
async fn unreadable_connect_diagnostics_do_not_block_saving_the_empty_entity() {
    for tail_bytes in [6000, 100_000] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("connect-diagnostic.saz");
        write_connect_diagnostic(&path, tail_bytes, true);
        let source = app(&root.path().join("source-cache"));
        let report = import(&source, &path).await;
        assert_eq!(report.issues.len(), 1);
        assert!(report.issues[0].contains("could not be read"));
        let row = all_sessions(&source).pop().unwrap();
        assert_eq!(row.response_bytes, 0);
        let detail = source.session_detail(&row.id).unwrap();
        assert!(
            detail
                .diagnostics
                .iter()
                .any(|text| text.contains("could not be read"))
        );
        source
            .save_traffic_trace(root.path().join("saved.tmcap"), TraceSaveOptions::default())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn long_connect_diagnostic_is_expandable_and_survives_all_save_formats() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("connect-diagnostic.saz");
    let size = 300_000;
    write_connect_diagnostic(&path, size, false);
    let source = app(&root.path().join("source-cache"));
    assert_eq!(import(&source, &path).await.issues, [] as [String; 0]);
    let expected = format!(
        "{}\n{}",
        transmog_saz::FIDDLER_CONNECT_DIAGNOSTIC,
        "q".repeat(size)
    );
    let verify = |application: &Application| {
        let row = all_sessions(application).pop().unwrap();
        assert_eq!(row.response_bytes, 0);
        let preview = application.session_detail(&row.id).unwrap();
        assert!(preview.raw_data_truncated);
        let mut raw = String::new();
        loop {
            let page = application.capture_raw_page(&row.id, raw.len()).unwrap();
            assert_ne!(page.text, "");
            raw.push_str(&page.text);
            if !page.truncated {
                break;
            }
        }
        let data: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(
            data["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note.as_str() == Some(expected.as_str()))
        );
    };
    verify(&source);
    for (name, format) in [
        ("copy.tmcap", TraceSaveFormat::Native),
        ("strict.saz", TraceSaveFormat::SazStrict),
        ("extended.saz", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(name);
        source
            .save_traffic_trace(
                output.clone(),
                TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let reopened = app(&root.path().join(format!("{name}-cache")));
        assert_eq!(import(&reopened, &output).await.issues, [] as [String; 0]);
        verify(&reopened);
    }
}

fn write_connect_diagnostic(path: &Path, tail_bytes: usize, corrupt: bool) {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (suffix, text) in [
        (
            "c.txt",
            "CONNECT diagnostic.example.test:443 HTTP/1.1\r\nHost: diagnostic.example.test:443\r\n\r\n",
        ),
        (
            "s.txt",
            "HTTP/1.1 200 Connection Established\r\nFiddlerGateway: Fixture proxy\r\n",
        ),
        (
            "m.xml",
            r#"<Session BitFlags="2300"><SessionFlags><SessionFlag N="x-responsebodytransferlength" V="0"/></SessionFlags></Session>"#,
        ),
    ] {
        zip.start_file(format!("raw/1_{suffix}"), options).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
        if suffix == "s.txt" {
            write!(zip, "X-Padding: {}\r\n\r\n", "p".repeat(12_000)).unwrap();
            zip.write_all(&vec![b'q'; tail_bytes]).unwrap();
        }
    }
    let mut bytes = zip.finish().unwrap().into_inner();
    if corrupt {
        // Damage only the non-entity tail, past the response head prefetch.
        let start = bytes
            .windows(16)
            .position(|bytes| bytes == [b'q'; 16])
            .unwrap();
        bytes[start + tail_bytes - 1] ^= 1;
    }
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn trace_verifier_reads_asterisk_and_relative_request_authority() {
    for target in ["*", "/relative"] {
        let head = format!(
            "OPTIONS {target} HTTP/2\r\n:method: OPTIONS\r\n:scheme: https\r\n:authority: archive.example.test:8443\r\n:path: {target}\r\n\r\n"
        );
        let expected = expected_http2_request(head.as_bytes(), head.len() as u64).unwrap();
        assert_eq!(expected, ("archive.example.test".into(), false, 0));
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Keep the synthetic import and both round trips together.
async fn synthesised_fiddler_sessions_keep_http2_and_connection_evidence() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("fixture.saz");
    fixture(&path);
    let source = app(&root.path().join("source-cache"));
    let report = import(&source, &path).await;
    assert_eq!(report.trace.sessions, 10);
    assert_eq!(
        report.issues,
        ["Session 205: Request head could not be parsed"]
    );

    let rows = source
        .query_sessions(SessionQueryInput::default())
        .unwrap()
        .sessions;
    let post = rows.iter().find(|row| row.method == "POST").unwrap();
    let get = rows.iter().find(|row| row.method == "GET").unwrap();
    let options = rows.iter().find(|row| row.method == "OPTIONS").unwrap();
    let detail = source.session_detail(&options.id).unwrap();
    assert_eq!(options.path, "*");
    assert_eq!(options.url, "https://ARCHIVE.example.test:8443/");
    assert_eq!(
        detail.requests[0].target.as_deref(),
        Some(options.url.as_str())
    );
    assert_eq!(detail.requests[0].request_target.as_deref(), Some("*"));
    assert_eq!(
        source
            .copy_message_url(&options.id, "client-request")
            .unwrap(),
        options.url
    );
    assert!(
        source
            .copy_all_headers(&options.id)
            .unwrap()
            .starts_with("OPTIONS * HTTP/2.0\r\n")
    );
    let command = source
        .request_command(&options.id, RequestCommandFormat::Curl)
        .unwrap();
    assert!(command.text.contains("--request-target '*'"));
    assert!(command.text.contains("--http2-prior-knowledge"));
    assert!(command.notices.iter().any(|notice| notice.contains("Bash")));
    assert!(
        command
            .notices
            .iter()
            .all(|notice| !notice.contains("PowerShell"))
    );
    assert!(
        command
            .text
            .contains("--url 'https://ARCHIVE.example.test:8443/'")
    );
    assert!(source.composer_source(&options.id).is_err());
    assert!(matches!(
        source.captured_request_head(&options.id, "client-request"),
        Err(error) if error.message.contains("asterisk target")
    ));
    assert_eq!(
        detail.saved_evidence[transmog_saz::FIDDLER_CONNECT_SESSION_EVIDENCE],
        "100"
    );
    assert!(
        detail
            .performance
            .transports
            .iter()
            .all(|transport| transport.tls.is_none())
    );
    assert!(
        !detail
            .performance
            .transports
            .iter()
            .any(|transport| { transport.leg == "upstream" && transport.shared })
    );
    assert_eq!(
        detail.saz_pipe_reuse.as_ref().unwrap().get("client"),
        Some(&false)
    );
    assert!(
        detail
            .performance
            .transports
            .iter()
            .any(|transport| transport.leg == "client")
    );
    assert_saz_metrics(&detail);
    assert!(
        !detail
            .diagnostics
            .iter()
            .any(|text| text.contains("saved evidence limits"))
    );
    assert_eq!(post.url, "https://archive.example.test:8443/stamp?");
    assert_eq!(get.url, "https://archive.example.test:8443/palette");
    assert_eq!(post.protocol, "HTTP/2");
    assert_eq!(post.status, Some(201));
    assert_eq!((post.request_bytes, post.response_bytes), (5, 3));
    assert_eq!(source.composer_source(&post.id).unwrap().body, "7061696e74");
    let raw = source.copy_all_headers(&post.id).unwrap();
    assert!(raw.contains(":path: /stamp?\r\n"));
    assert!(raw.contains("x-colour: violet\r\nx-colour: green"));
    let binary_head = source.copy_all_headers(&get.id).unwrap();
    assert!(binary_head.contains(":path: /palette\nx-label: \\xe9"));
    assert!(binary_head.contains("HTTP/2 204"));
    let copied = source
        .copy_message_headers(&get.id, "client-request")
        .unwrap();
    assert!(copied.lines().any(|line| line == "x-label: \\xe9"));

    let detail = source.session_detail(&post.id).unwrap();
    let client = &detail.performance.transports[0];
    let upstream = &detail.performance.transports[1];
    assert_eq!(client.tls_version.as_deref(), Some("TLSv1.2"));
    assert_eq!(
        client.cipher.as_deref(),
        Some("TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256")
    );
    assert_eq!(upstream.tls_version.as_deref(), Some("TLSv1.3"));
    assert_eq!(upstream.peer.as_deref(), Some("192.0.2.42"));
    assert!(upstream.shared);
    let other = source.session_detail(&get.id).unwrap();
    assert_eq!(
        upstream.connection_id,
        other.performance.transports[1].connection_id
    );
    let tls = upstream.tls.as_ref().unwrap();
    assert_eq!(tls.details[transmog_saz::FIDDLER_CONNECT_SESSION], "100");
    assert_eq!(
        tls.details[transmog_saz::FIDDLER_CERTIFICATE_POLICY],
        "RemoteCertificateNameMismatch"
    );
    assert!(tls.verification.is_none());
    let certificate = source
        .inspect_certificates(&post.id)
        .unwrap()
        .certificates
        .remove(0);
    assert_eq!(certificate.subject, "CN=Archive Fixture & Lab");
    assert_eq!(certificate.der_base64, "");

    let tunnel = rows
        .iter()
        .find(|row| row.method == "CONNECT" && row.host == "archive.example.test")
        .unwrap();
    assert!(!tunnel.opaque_connect);
    assert_eq!(tunnel.response_bytes, 0);
    let certificates = source.inspect_certificates(&tunnel.id).unwrap();
    assert!(certificates.connections.iter().any(|connection| {
        connection
            .title
            .starts_with("Recorded client connection · ")
    }));
    let detail = source.session_detail(&tunnel.id).unwrap();
    assert!(
        detail
            .diagnostics
            .iter()
            .any(|text| text.contains("Fixture tunnel notes"))
    );
    let tunnel = detail
        .performance
        .transports
        .iter()
        .find(|transport| transport.leg == "upstream")
        .unwrap();
    assert_eq!(tunnel.outcome, TransportOutcome::Connected);
    assert_eq!(
        (tunnel.bytes_read, tunnel.bytes_written),
        (Some(567), Some(1234))
    );

    let failed = rows
        .iter()
        .find(|row| row.method == "CONNECT" && row.status == Some(502))
        .unwrap();
    assert!(!failed.opaque_connect);
    assert_unspecified_tunnel(&source, &rows);
    assert_blind_tunnel(&source, &rows);
    assert_decrypting_tunnel_without_gateway(&source, &rows);
    assert_tls_connect_without_tunnel_flags(&source, &rows);
    let detail = source.session_detail(&failed.id).unwrap();
    assert_eq!(detail.terminal_state, "failed");
    assert_eq!(
        detail.performance.transports[0].outcome,
        TransportOutcome::DnsFailed
    );
    assert_eq!(
        detail.performance.transports[0]
            .tunnel_destination
            .as_deref(),
        Some("no-route.example.test:443")
    );

    for (name, format) in [
        ("strict", TraceSaveFormat::SazStrict),
        ("extended", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(format!("{name}.saz"));
        source
            .save_traffic_trace(
                output.clone(),
                TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut zip = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        let names = request_members(&zip);
        let post = names
            .iter()
            .find_map(|name| {
                let mut bytes = Vec::new();
                zip.by_name(name).unwrap().read_to_end(&mut bytes).unwrap();
                bytes.starts_with(b"POST ").then_some(bytes)
            })
            .unwrap();
        let post = std::str::from_utf8(&post).unwrap();
        assert!(post.starts_with("POST https://archive.example.test:8443/stamp? HTTP/1.1\r\n"));
        assert!(post.contains("\r\nHost: archive.example.test:8443\r\n"));
        assert!(post.ends_with("\r\n\r\npaint"));
        assert!(request_members(&zip).iter().any(|member| {
            let mut bytes = Vec::new();
            zip.by_name(member)
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            bytes.starts_with(b"OPTIONS * HTTP/1.1\r\nHost: archive.example.test:8443\r\n")
        }));
        let reopened = app(&root.path().join(name));
        import(&reopened, &output).await;
        let rows = reopened
            .query_sessions(SessionQueryInput::default())
            .unwrap()
            .sessions;
        let post = rows.iter().find(|row| row.method == "POST").unwrap();
        let detail = reopened.session_detail(&post.id).unwrap();
        let get = rows.iter().find(|row| row.method == "GET").unwrap();
        let copied = reopened.copy_all_headers(&get.id).unwrap();
        assert!(copied.contains("x-label: \\xe9"));
        if format == TraceSaveFormat::SazExtended {
            assert_eq!(copied, binary_head);
        }
        assert!(
            !reopened
                .copy_message_headers(&post.id, "client-request")
                .unwrap()
                .to_ascii_lowercase()
                .contains("\r\nhost:")
        );
        let options = rows.iter().find(|row| row.method == "OPTIONS").unwrap();
        assert_eq!(options.path, "*");
        assert_eq!(options.url, "https://ARCHIVE.example.test:8443/");
        let options_detail = reopened.session_detail(&options.id).unwrap();
        assert_saz_metrics(&options_detail);
        assert_eq!(
            options_detail.saved_evidence[transmog_saz::FIDDLER_CONNECT_SESSION_EVIDENCE],
            "100"
        );
        assert!(
            !options_detail
                .performance
                .transports
                .iter()
                .any(|transport| { transport.leg == "upstream" && transport.shared })
        );
        let tls = detail
            .performance
            .transports
            .iter()
            .find(|transport| transport.leg == "upstream")
            .unwrap()
            .tls
            .as_ref()
            .unwrap();
        assert_eq!(
            tls.details[transmog_saz::FIDDLER_CERTIFICATE_POLICY],
            "RemoteCertificateNameMismatch"
        );
        assert_eq!(
            tls.server_chain[0].recorded_fields["subject"],
            "CN=Archive Fixture & Lab"
        );
        assert_eq!(tls.details["https-server-cipherstrength"], "128");
        assert_eq!(post.protocol, "HTTP/2");
        assert_eq!(post.request_bytes, 5);
        let connected = rows
            .iter()
            .find(|row| row.method == "CONNECT" && row.host == "archive.example.test")
            .unwrap();
        let detail = reopened.session_detail(&connected.id).unwrap();
        assert_eq!(detail.original_request_number.as_deref(), Some("100"));
        assert_eq!(connected.response_bytes, 0);
        assert!(detail.bodies.iter().any(|body| {
            body.boundary == "client-response" && !body.truncated && body.observed_bytes == 0
        }));
        assert!(
            detail
                .diagnostics
                .iter()
                .any(|text| text.contains("Fixture tunnel notes"))
        );
        assert!(detail.performance.transports.iter().any(|transport| {
            transport.outcome == TransportOutcome::Connected && transport.bytes_read == Some(567)
        }));
        let failed = rows
            .iter()
            .find(|row| row.method == "CONNECT" && row.status == Some(502))
            .unwrap();
        assert_eq!(failed.terminal, "failed");
        assert!(!failed.opaque_connect);
        assert_eq!(
            reopened
                .session_detail(&failed.id)
                .unwrap()
                .performance
                .transports[0]
                .tunnel_destination
                .as_deref(),
            Some("no-route.example.test:443")
        );
        assert_unspecified_tunnel(&reopened, &rows);
        assert_blind_tunnel(&reopened, &rows);
        assert_decrypting_tunnel_without_gateway(&reopened, &rows);
        assert_tls_connect_without_tunnel_flags(&reopened, &rows);
        let mut archive = transmog_saz::SazArchive::open(
            Cursor::new(std::fs::read(output).unwrap()),
            transmog_saz::SazImportLimits::default(),
        )
        .unwrap();
        let index = archive.index(|_, _| {}, || false).unwrap();
        let parent = index
            .sessions
            .iter()
            .find(|session| {
                session
                    .metadata
                    .flag(transmog_saz::ORIGINAL_SAZ_SESSION_FLAG, 20)
                    == Some("100")
            })
            .unwrap();
        assert_eq!(parent.metadata.bit_flags & 0x3000, 0x2000);
        assert!(
            parent
                .response
                .as_ref()
                .unwrap()
                .headers
                .values("transmog-tunnel")
                .next()
                .is_none()
        );
        let child = index
            .sessions
            .iter()
            .find(|session| {
                session
                    .metadata
                    .flag(transmog_saz::ORIGINAL_SAZ_SESSION_FLAG, 20)
                    == Some("104")
            })
            .unwrap();
        assert_eq!(
            child.metadata.archive_connect_session(),
            Some(parent.source_id.parse().unwrap())
        );
        assert_eq!(child.metadata.pipe_reuse("upstream"), Some(false));
        assert_eq!(child.metadata.metrics["ClientDoneResponse"], "metric value");
        assert_eq!(child.metadata.metrics.len(), 262);
    }

    let native = root.path().join("reopened.tmcap");
    source
        .save_traffic_trace(
            native.clone(),
            TraceSaveOptions {
                format: TraceSaveFormat::Native,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let reopened = app(&root.path().join("native"));
    import(&reopened, &native).await;
    let native_rows = all_sessions(&reopened);
    let get = native_rows.iter().find(|row| row.method == "GET").unwrap();
    assert_eq!(reopened.copy_all_headers(&get.id).unwrap(), binary_head);
    let options = native_rows
        .iter()
        .find(|row| row.method == "OPTIONS")
        .unwrap();
    assert_eq!(options.path, "*");
    assert_eq!(options.url, "https://ARCHIVE.example.test:8443/");
    assert_saz_metrics(&reopened.session_detail(&options.id).unwrap());
    assert_har_keeps_saz_connection_evidence(&source, root.path()).await;
}

async fn assert_har_keeps_saz_connection_evidence(source: &Application, root: &Path) {
    let output = root.join("recorded-pipes.har");
    let ids = all_sessions(source)
        .into_iter()
        .filter(|row| {
            row.method == "POST"
                || matches!(
                    row.host.as_str(),
                    "unspecified-tunnel.example.test"
                        | "blind.example.test"
                        | "decrypted.example.test"
                        | "no-route.example.test"
                )
        })
        .map(|row| row.id)
        .collect();
    let review = source
        .review_traffic_export(Some(transmog_app::comparison::ComparisonScope::Selected {
            ids,
        }))
        .unwrap();
    source
        .save_traffic_trace(
            output.clone(),
            TraceSaveOptions {
                format: TraceSaveFormat::Har,
                review_id: Some(review.id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let reopened = app(&root.join("har-pipes"));
    import_result(&reopened, &output).await.unwrap();
    let rows = all_sessions(&reopened);
    let post = rows.iter().find(|row| row.method == "POST").unwrap();
    let known = reopened
        .session_detail(&post.id)
        .unwrap()
        .saz_pipe_reuse
        .unwrap();
    assert_eq!(known.get("upstream"), Some(&true));
    let unmarked = rows
        .iter()
        .find(|row| row.host == "unspecified-tunnel.example.test")
        .unwrap();
    let unknown = reopened
        .session_detail(&unmarked.id)
        .unwrap()
        .saz_pipe_reuse;
    assert_eq!(unknown, Some(BTreeMap::new()));
    assert_blind_tunnel(&reopened, &rows);
    let decrypting = rows
        .iter()
        .find(|row| row.host == "decrypted.example.test")
        .unwrap();
    assert!(!decrypting.opaque_connect);
    let detail = reopened.session_detail(&decrypting.id).unwrap();
    assert_eq!(detail.saz_blind_connect, Some(false));
    let failed = rows.iter().find(|row| row.status == Some(502)).unwrap();
    let detail = reopened.session_detail(&failed.id).unwrap();
    assert_eq!(detail.terminal_state, "failed");
    assert_eq!(
        detail.performance.transports[0].outcome,
        TransportOutcome::DnsFailed
    );
}

fn assert_saz_metrics(detail: &transmog_app::SessionDetail) {
    assert_eq!(
        detail.saved_evidence["ClientDoneResponse"],
        "2025-01-02T03:04:05Z"
    );
    assert_eq!(detail.saved_evidence["Metric000"], "17");
    assert_eq!(detail.saved_evidence["Oversized"], "a".repeat(8193));
    assert_eq!(detail.saved_evidence["Metric259"], "17");
}

fn assert_unspecified_tunnel(app: &Application, rows: &[transmog_app::SessionSummary]) {
    let row = rows
        .iter()
        .find(|row| row.host == "unspecified-tunnel.example.test")
        .unwrap();
    assert!(!row.opaque_connect);
    let detail = app.session_detail(&row.id).unwrap();
    assert_eq!(detail.saz_blind_connect, None);
    assert!(
        detail
            .performance
            .transports
            .iter()
            .any(|transport| transport.leg == "upstream"
                && transport.bytes_read == Some(17)
                && transport.tunnel_destination.is_none())
    );
    assert!(detail.performance.transports.iter().any(|transport| {
        transport.leg == "client" && transport.tls_version.as_deref() == Some("TLSv1.3")
    }));
}

fn assert_blind_tunnel(app: &Application, rows: &[transmog_app::SessionSummary]) {
    let row = rows
        .iter()
        .find(|row| row.host == "blind.example.test")
        .unwrap();
    assert!(row.opaque_connect);
    let detail = app.session_detail(&row.id).unwrap();
    assert_eq!(detail.saz_blind_connect, Some(true));
    assert!(
        detail
            .performance
            .transports
            .iter()
            .any(|transport| { transport.leg == "client" && transport.tls_version.is_some() })
    );
    assert!(detail.performance.transports.iter().any(|transport| {
        transport.leg == "upstream" && transport.tls.is_none() && transport.bytes_read == Some(23)
    }));
}

fn assert_decrypting_tunnel_without_gateway(
    app: &Application,
    rows: &[transmog_app::SessionSummary],
) {
    let row = rows
        .iter()
        .find(|row| row.host == "decrypted.example.test")
        .unwrap();
    assert!(!row.opaque_connect);
    let detail = app.session_detail(&row.id).unwrap();
    assert!(detail.performance.transports.iter().any(|transport| {
        transport.leg == "upstream"
            && transport.outcome == TransportOutcome::Unavailable
            && transport.bytes_read == Some(61)
            && transport.bytes_written == Some(73)
    }));
}

fn assert_tls_connect_without_tunnel_flags(
    app: &Application,
    rows: &[transmog_app::SessionSummary],
) {
    let row = rows
        .iter()
        .find(|row| row.host == "upstream-tls.example.test")
        .unwrap();
    assert!(!row.opaque_connect);
    let detail = app.session_detail(&row.id).unwrap();
    assert!(detail.performance.transports.iter().any(|transport| {
        transport.leg == "upstream"
            && transport.tls_version.as_deref() == Some("TLSv1.2")
            && transport.tunnel_destination.as_deref() == Some("upstream-tls.example.test:443")
    }));
}

#[tokio::test]
async fn legacy_native_asterisk_survives_saz_and_har_exports() {
    use transmog_capture::{CaptureLimits, CaptureRecord, CaptureRecordKind, CaptureWriter};
    use transmog_core::{ClientIdentity, observe::ExchangeBoundary};

    let root = tempfile::tempdir().unwrap();
    let native = root.path().join("legacy.tmcap");
    let mut writer =
        CaptureWriter::new(File::create(&native).unwrap(), CaptureLimits::default()).unwrap();
    let request_head = |boundary| CaptureRecordKind::RequestHead {
        boundary,
        method: "OPTIONS".into(),
        target: "https://legacy.example.test:8443*".into(),
        headers: Vec::new(),
    };
    for (index, kind) in [
        CaptureRecordKind::ExchangeStarted {
            client_addr: "127.0.0.1:5555".into(),
            client_identity: ClientIdentity::LocalUnknown,
            listener_addr: "127.0.0.1:8888".into(),
            authority: "legacy.example.test:8443".into(),
            started_unix_nanos: 0,
        },
        request_head(ExchangeBoundary::ClientRequest),
        request_head(ExchangeBoundary::UpstreamRequest),
        CaptureRecordKind::ResponseHead {
            boundary: ExchangeBoundary::ClientResponse,
            status: 204,
            headers: Vec::new(),
        },
        CaptureRecordKind::Completed,
    ]
    .into_iter()
    .enumerate()
    {
        writer
            .append(&CaptureRecord {
                sequence: index as u64 + 1,
                exchange_id: 1,
                kind,
            })
            .unwrap();
    }
    writer.seal().unwrap();
    drop(writer);

    let source = app(&root.path().join("legacy"));
    import(&source, &native).await;
    let rows = all_sessions(&source);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, "*");
    assert_eq!(rows[0].url, "https://legacy.example.test:8443/");
    let detail = source.session_detail(&rows[0].id).unwrap();
    assert_eq!(detail.requests.len(), 2);
    assert!(
        detail
            .requests
            .iter()
            .all(|head| head.request_target.as_deref() == Some("*")
                && head.target.as_deref() == Some(rows[0].url.as_str()))
    );
    for (name, format) in [
        ("legacy-strict", TraceSaveFormat::SazStrict),
        ("legacy-extended", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(format!("{name}.saz"));
        source
            .save_traffic_trace(
                output.clone(),
                TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut zip = ZipArchive::new(File::open(output).unwrap()).unwrap();
        let requests = request_members(&zip);
        assert_eq!(requests.len(), 1);
        let mut text = String::new();
        zip.by_name(&requests[0])
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.starts_with("OPTIONS * HTTP/1.1\r\nHost: legacy.example.test:8443\r\n"));
    }

    assert_asterisk_har_roundtrip(&source, root.path()).await;
}

async fn assert_asterisk_har_roundtrip(source: &Application, root: &Path) {
    let har = root.join("legacy.har");
    source
        .save_traffic_trace(
            har.clone(),
            TraceSaveOptions {
                format: TraceSaveFormat::Har,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let output: serde_json::Value = serde_json::from_reader(File::open(&har).unwrap()).unwrap();
    let request = &output["log"]["entries"][0]["request"];
    assert_eq!(request["url"], "https://legacy.example.test:8443/");
    assert_eq!(request["_transmogRequestTarget"], "*");
    let reopened = app(&root.join("har-reopened"));
    import(&reopened, &har).await;
    let rows = all_sessions(&reopened);
    assert_eq!(rows[0].path, "*");
    assert_eq!(rows[0].url, "https://legacy.example.test:8443/");
}

#[tokio::test]
async fn direct_extended_native_export_keeps_measured_transport_samples() {
    use transmog_capture::CaptureRecordKind;
    use transmog_core::{
        observe::ExchangeBoundary,
        performance::{PerformanceEvidence, TransportObservation},
    };

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("direct-extended.saz");
    let samples = [(17, true), (45, false)];
    let transports = samples
        .into_iter()
        .map(|(sampled_offset_micros, shared)| TransportObservation {
            leg: "upstream".into(),
            connection_id: format!("fixture-{sampled_offset_micros}"),
            sampled_offset_micros,
            shared,
            outcome: TransportOutcome::Connected,
            ..Default::default()
        })
        .collect();
    let records = [
        CaptureRecordKind::RequestHead {
            boundary: ExchangeBoundary::ClientRequest,
            method: "GET".into(),
            target: "https://measured.example.test/".into(),
            headers: vec![],
        },
        CaptureRecordKind::Performance(PerformanceEvidence {
            transports,
            ..Default::default()
        }),
        CaptureRecordKind::ResponseHead {
            boundary: ExchangeBoundary::ClientResponse,
            status: 204,
            headers: vec![],
        },
        CaptureRecordKind::Completed,
    ];
    export_records_as_saz(&path, transmog_saz::SazMode::Extended, records);

    let mut imported: Option<Application> = None;
    for name in ["direct", "with-provenance"] {
        let input = root.path().join(format!("{name}-with-xml-metrics.saz"));
        let reopened = app(&root.path().join(format!("{name}-reopened")));
        let mut original = path.clone();
        if let Some(source) = &imported {
            original = root.path().join("saved-with-provenance.saz");
            source
                .save_traffic_trace(
                    original.clone(),
                    TraceSaveOptions {
                        format: TraceSaveFormat::SazExtended,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        keep_fixture_metric_in_xml_only(&original, &input);
        assert_eq!(import(&reopened, &input).await.issues, Vec::<String>::new());
        let row = all_sessions(&reopened).pop().unwrap();
        let detail = reopened.session_detail(&row.id).unwrap();
        assert_eq!(detail.saz_pipe_reuse, None);
        assert_eq!(detail.saved_evidence["FixtureElapsed"], "7");
        let measurements: Vec<_> = detail
            .performance
            .transports
            .iter()
            .map(|transport| (transport.sampled_offset_micros, transport.shared))
            .collect();
        assert_eq!(measurements, samples);
        imported = Some(reopened);
    }
    assert_metrics_and_diagnostics_resave_natively(&imported.unwrap(), root.path()).await;
}

async fn assert_metrics_and_diagnostics_resave_natively(source: &Application, root: &Path) {
    let output = root.join("metrics.tmcap");
    source
        .save_traffic_trace(output.clone(), TraceSaveOptions::default())
        .await
        .unwrap();
    let reopened = app(&root.join("metrics-native-reopened"));
    assert_eq!(import(&reopened, &output).await.issues, [] as [String; 0]);
    let row = all_sessions(&reopened).pop().unwrap();
    let detail = reopened.session_detail(&row.id).unwrap();
    assert_eq!(detail.saved_evidence["FixtureElapsed"], "7");
    assert_eq!(
        detail
            .diagnostics
            .iter()
            .filter(|note| *note == "Fixture saved diagnostic")
            .count(),
        64
    );
}

fn keep_fixture_metric_in_xml_only(original: &Path, output: &Path) {
    let mut input = ZipArchive::new(File::open(original).unwrap()).unwrap();
    let mut output = ZipWriter::new(File::create(output).unwrap());
    let options = SimpleFileOptions::default();
    for index in 0..input.len() {
        let mut member = input.by_index(index).unwrap();
        let name = member.name().unwrap().into_owned();
        if member.is_dir() {
            output.add_directory(name, options).unwrap();
            continue;
        }
        output.start_file(&name, options).unwrap();
        if name.ends_with("_m.xml") {
            let mut metadata = String::new();
            member.read_to_string(&mut metadata).unwrap();
            assert!(metadata.contains("Reused=\"false\""));
            if !metadata.contains("<SessionMetrics") {
                metadata = metadata.replace(
                    "</Session>",
                    "<SessionMetrics FixtureElapsed=\"7\"/></Session>",
                );
            }
            let oversized = "x".repeat(8193);
            metadata = metadata.replace("</Session>", &format!("<SessionMetrics><OptionalOverflow>{oversized}</OptionalOverflow></SessionMetrics></Session>"));
            output.write_all(metadata.as_bytes()).unwrap();
        } else if name.starts_with("transmog/session-") {
            let mut evidence: serde_json::Value = serde_json::from_reader(member).unwrap();
            if let Some(metrics) = evidence.pointer_mut("/provenance/source/sazSource/metrics") {
                *metrics = serde_json::json!({});
            }
            if let Some(diagnostics) = evidence.pointer_mut("/provenance/source/diagnostics") {
                *diagnostics = serde_json::json!(vec!["Fixture saved diagnostic"; 64]);
            }
            serde_json::to_writer(&mut output, &evidence).unwrap();
        } else {
            std::io::copy(&mut member, &mut output).unwrap();
        }
    }
    output.finish().unwrap();
}

fn export_records_as_saz(
    path: &Path,
    mode: transmog_saz::SazMode,
    kinds: impl IntoIterator<Item = transmog_capture::CaptureRecordKind>,
) {
    use transmog_capture::{CaptureExporter, CaptureRecord, RecoveredCapture};

    let mut exporter = transmog_saz::SazExporter::new(
        File::create(path).unwrap(),
        mode,
        transmog_saz::SazLimits::default(),
    )
    .unwrap();
    let records = kinds
        .into_iter()
        .enumerate()
        .map(|(index, kind)| CaptureRecord {
            sequence: index as u64 + 1,
            exchange_id: 42,
            kind,
        })
        .collect();
    exporter
        .export(&RecoveredCapture {
            records,
            valid_bytes: 0,
            sealed: true,
            truncated_tail: false,
        })
        .unwrap();
    exporter.into_inner().unwrap();
}

#[tokio::test]
async fn both_saz_profiles_preserve_large_conventional_certificate_properties() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("large-chain.saz");
    let mut archive = ZipWriter::new(File::create(&path).unwrap());
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in [
        (
            "raw/1_c.txt",
            b"GET https://certificates.example.test/ HTTP/1.1\r\n\r\n".as_slice(),
        ),
        ("raw/1_s.txt", b"HTTP/1.1 204 No Content\r\n\r\n".as_slice()),
    ] {
        archive.start_file(name, options).unwrap();
        archive.write_all(bytes).unwrap();
    }
    archive.start_file("raw/1_m.xml", options).unwrap();
    archive
        .write_all(br#"<Session BitFlags="1"><CertificateChainInfo>"#)
        .unwrap();
    let quotes = "\"".repeat(4096);
    let backslashes = r"\".repeat(4096);
    for digest in 1..=32 {
        write!(
            archive,
            r#"<Certificate><CertificateInfo Key="sha256thumbprint" Value="{digest:064x}"/>"#
        )
        .unwrap();
        for index in 0..16 {
            let value = if index % 2 == 0 {
                &quotes
            } else {
                &backslashes
            };
            write!(
                archive,
                r#"<CertificateInfo Key="Fixture{index}" Value='{value}'/>"#
            )
            .unwrap();
        }
        archive.write_all(b"</Certificate>").unwrap();
    }
    archive
        .write_all(b"</CertificateChainInfo></Session>")
        .unwrap();
    archive.finish().unwrap();

    let source = app(&root.path().join("large-chain-source"));
    assert_eq!(import(&source, &path).await.issues, Vec::<String>::new());
    for (name, format) in [
        ("strict", TraceSaveFormat::SazStrict),
        ("extended", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(format!("large-chain-{name}.saz"));
        source
            .save_traffic_trace(
                output.clone(),
                TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let reopened = app(&root.path().join(name));
        assert_eq!(
            import(&reopened, &output).await.issues,
            Vec::<String>::new()
        );
        let row = all_sessions(&reopened).pop().unwrap();
        let detail = reopened.session_detail(&row.id).unwrap();
        let tls = detail.performance.transports[0].tls.as_ref().unwrap();
        assert_eq!(tls.server_chain.len(), 32);
        assert!(tls.server_chain.iter().all(|certificate| {
            certificate.recorded_fields.len() == 16
                && certificate.recorded_fields["fixture14"] == quotes
                && certificate.recorded_fields["fixture15"] == backslashes
        }));
    }
}

#[tokio::test]
async fn large_binary_saz_heads_and_timers_can_save_as_native_and_strict() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("large-context.saz");
    let mut archive = ZipWriter::new(File::create(&path).unwrap());
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let value = vec![b'x'; 900_000];
    for (name, head) in [
        (
            "raw/1_c.txt",
            b"CONNECT timed.example.test:443 HTTP/1.1".as_slice(),
        ),
        (
            "raw/1_s.txt",
            b"HTTP/1.1 200 Connection Established\r\nFiddlerGateway: Fixture Proxy".as_slice(),
        ),
    ] {
        archive.start_file(name, options).unwrap();
        archive.write_all(head).unwrap();
        archive.write_all(b"\r\nx-label: \xe9").unwrap();
        archive.write_all(&value).unwrap();
        archive.write_all(b"\r\n\r\n").unwrap();
        if name == "raw/1_s.txt" {
            archive.write_all(b"fixture\0text").unwrap();
        }
    }
    archive.start_file("raw/1_m.xml", options).unwrap();
    archive
        .write_all(
            br#"<Session BitFlags="2300"><SessionFlags>
        <SessionFlag N="x-responsebodytransferlength" V="0"/></SessionFlags>"#,
        )
        .unwrap();
    let value = r"\".repeat(8192);
    let ampersands = "&amp;".repeat(8192);
    for page in 0..2 {
        archive.write_all(b"<SessionTimers").unwrap();
        for index in 0..192 {
            let timer = if page == 0 && index < 5 {
                &ampersands
            } else {
                &value
            };
            write!(archive, " SampleTimer{page}{index:03}=\"{timer}\"").unwrap();
        }
        archive.write_all(b"/>").unwrap();
    }
    archive.write_all(b"</Session>").unwrap();
    archive.finish().unwrap();

    let source = app(&root.path().join("large-context-source"));
    assert_eq!(import(&source, &path).await.issues, Vec::<String>::new());
    for (name, format) in [
        ("large-context.tmcap", TraceSaveFormat::Native),
        ("large-context-strict.saz", TraceSaveFormat::SazStrict),
    ] {
        let output = root.path().join(name);
        let native = format == TraceSaveFormat::Native;
        source
            .save_traffic_trace(
                output.clone(),
                TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|error| panic!("failed to save {name}: {error:?}"));
        let reopened = app(&root.path().join(format!("{name}-cache")));
        assert_eq!(
            import(&reopened, &output).await.issues,
            Vec::<String>::new()
        );
        let row = all_sessions(&reopened).pop().unwrap();
        let detail = reopened.session_detail(&row.id).unwrap();
        assert_eq!(detail.saved_evidence["SampleTimer0005"], value);
        assert!(
            detail
                .diagnostics
                .iter()
                .any(|text| text.contains("fixture\0text"))
        );
        if native {
            assert!(
                !detail
                    .diagnostics
                    .iter()
                    .any(|text| text.contains("capture record limit"))
            );
            assert_eq!(detail.saved_evidence["SampleTimer1191"], value);
        }
    }
}

#[tokio::test]
async fn extended_saz_keeps_large_binary_fields_and_original_header_text() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("large-binary.saz");
    let value = vec![0xe9; 850_000];
    let response_value = vec![0xea; 850_000];
    let mut archive = ZipWriter::new(File::create(&path).unwrap());
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    archive.start_file("raw/1_c.txt", options).unwrap();
    archive
        .write_all(b"GET https://binary.example.test/ HTTP/2\r\n:authority: binary.example.test\r\nx-label: ")
        .unwrap();
    archive.write_all(&value).unwrap();
    archive.write_all(b"\r\n\r\n").unwrap();
    archive.start_file("raw/1_s.txt", options).unwrap();
    archive
        .write_all(b"HTTP/2 204\r\n:status: 204\r\nx-result: ")
        .unwrap();
    archive.write_all(&response_value).unwrap();
    archive.write_all(b"\r\n\r\n").unwrap();
    archive.start_file("raw/1_m.xml", options).unwrap();
    archive.write_all(br#"<Session BitFlags="1"/>"#).unwrap();
    archive.finish().unwrap();

    let source = app(&root.path().join("binary-source"));
    assert_eq!(import(&source, &path).await.issues, Vec::<String>::new());
    let output = root.path().join("extended-binary.saz");
    source
        .save_traffic_trace(
            output.clone(),
            TraceSaveOptions {
                format: TraceSaveFormat::SazExtended,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut archive = transmog_saz::SazArchive::open(
        Cursor::new(std::fs::read(&output).unwrap()),
        transmog_saz::SazImportLimits::format_maximum(),
    )
    .unwrap();
    let index = archive.index(|_, _| {}, || false).unwrap();
    let evidence = index.sessions[0].evidence.as_ref().unwrap();
    assert!(
        index.sessions[0].evidence_bytes
            > transmog_saz::SazImportLimits::default().max_metadata_bytes
    );
    for (headers, name, expected) in [
        (
            &evidence.request_headers,
            b"x-label".as_slice(),
            value.as_slice(),
        ),
        (
            &evidence.response_headers,
            b"x-result".as_slice(),
            response_value.as_slice(),
        ),
    ] {
        assert!(headers.as_ref().unwrap().iter().any(|header| {
            header.name.eq_ignore_ascii_case(name) && header.value.as_deref() == Some(expected)
        }));
    }
    let reopened = app(&root.path().join("binary-reopened"));
    assert_eq!(
        import(&reopened, &output).await.issues,
        Vec::<String>::new()
    );
    let rows = all_sessions(&reopened);
    assert_eq!(rows[0].host, "binary.example.test");
    assert!(
        !reopened
            .session_detail(&rows[0].id)
            .unwrap()
            .diagnostics
            .iter()
            .any(|note| {
                note.contains("Original SAZ header text exceeded the extended evidence limit.")
            })
    );
}

#[tokio::test]
async fn both_saz_profiles_preserve_heads_at_the_field_count_limit() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("many-fields.saz");
    // Brotli-compressed gzip representation of the synthetic text "tone".
    let body = [
        139, 11, 128, 31, 139, 8, 0, 0, 0, 0, 0, 0, 10, 43, 201, 207, 75, 5, 0, 52, 183, 52, 64, 4,
        0, 0, 0, 3,
    ];
    let request_fields = "x-fixture: value\r\n".repeat(1021);
    let request = format!(
        "POST /fixture HTTP/2\r\n:scheme: https\r\n:authority: fields.example.test\r\n:path: /fixture\r\nContent-Encoding: gzip\r\nContent-Encoding: br\r\nContent-Length: {}\r\n{request_fields}\r\n",
        body.len()
    );
    let response_fields = "x-fixture: value\r\n".repeat(1023);
    let response = format!(
        "HTTP/2 200\r\n:status: 200\r\nContent-Encoding: gzip, br\r\n{response_fields}\r\n"
    );
    let mut zip = ZipWriter::new(File::create(&path).unwrap());
    for (name, message) in [("raw/1_c.txt", request), ("raw/1_s.txt", response)] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(message.as_bytes()).unwrap();
        zip.write_all(&body).unwrap();
    }
    zip.finish().unwrap();
    let source = app(&root.path().join("source-cache"));
    assert_eq!(import(&source, &path).await.issues, [] as [String; 0]);

    for (name, format) in [
        ("strict", TraceSaveFormat::SazStrict),
        ("extended", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(format!("{name}.saz"));
        source
            .save_traffic_trace(
                output.clone(),
                TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_saved_content_encoding(&output);
        let reopened = app(&root.path().join(name));
        assert_eq!(import(&reopened, &output).await.issues, [] as [String; 0]);
        let row = all_sessions(&reopened).pop().unwrap();
        assert_eq!(row.url, "https://fields.example.test/fixture");
        assert_eq!(row.status, Some(200));
        let bytes = u64::try_from(body.len()).unwrap();
        assert_eq!((row.request_bytes, row.response_bytes), (bytes, bytes));
    }
}

fn assert_saved_content_encoding(path: &Path) {
    let mut zip = ZipArchive::new(File::open(path).unwrap()).unwrap();
    let member = request_members(&zip).pop().unwrap();
    let mut request = Vec::new();
    zip.by_name(&member)
        .unwrap()
        .read_to_end(&mut request)
        .unwrap();
    let codings = b"\r\nContent-Encoding: gzip\r\nContent-Encoding: br\r\n";
    assert!(request.windows(codings.len()).any(|bytes| bytes == codings));
    let mut metadata = String::new();
    let metadata_member = format!("{}_m.xml", member.strip_suffix("_c.txt").unwrap());
    zip.by_name(&metadata_member)
        .unwrap()
        .read_to_string(&mut metadata)
        .unwrap();
    assert!(!metadata.contains("x-transmog-missing-request-headers"));
}

#[tokio::test]
async fn heads_at_the_import_limit_survive_conventional_line_endings() {
    for protocol in ["HTTP/1.0", "HTTP/1.1", "HTTP/2"] {
        assert_large_head_roundtrip(protocol).await;
    }
}

fn write_large_head_fixture(path: &Path, protocol: &str) {
    let limit = transmog_saz::SazImportLimits::default().max_head_bytes;
    let origin_form = protocol == "HTTP/1.1";
    let target = match protocol {
        "HTTP/1.0" => "https://head-limit.example.test",
        "HTTP/1.1" => "/item",
        _ => "https://head-limit.example.test/item",
    };
    let eol = if origin_form { "\r\n" } else { "\n" };
    let mut head = format!("GET {target} {protocol}{eol}").into_bytes();
    if protocol == "HTTP/2" {
        head.extend_from_slice(b":authority: head-limit.example.test\n");
    } else if origin_form {
        head.extend_from_slice(b"Host: head-limit.example.test\r\n");
    }
    let field_count = if origin_form { 1 } else { 128 };
    for index in 0..field_count {
        let name = format!("x-field-{index}");
        write!(head, "{name}:{}", if origin_form { " " } else { "" }).unwrap();
        let bytes = if index + 1 == field_count {
            limit - head.len() - 2 * eol.len()
        } else {
            8000
        };
        head.extend(std::iter::repeat_n(b'A', bytes));
        head.extend_from_slice(eol.as_bytes());
    }
    head.extend_from_slice(eol.as_bytes());
    assert_eq!(head.len(), limit);
    let mut archive = ZipWriter::new(File::create(path).unwrap());
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in [
        ("raw/1_c.txt", head.as_slice()),
        ("raw/1_s.txt", b"HTTP/2 204\r\n\r\n".as_slice()),
        ("raw/1_m.xml", br#"<Session BitFlags="1"/>"#.as_slice()),
    ] {
        archive.start_file(name, options).unwrap();
        archive.write_all(bytes).unwrap();
    }
    archive.finish().unwrap();
}

async fn assert_large_head_roundtrip(protocol: &str) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("large-head.saz");
    write_large_head_fixture(&path, protocol);
    let source = app(&root.path().join("large-head-source"));
    assert_eq!(import(&source, &path).await.issues, Vec::<String>::new());
    for (name, format) in [
        ("head.tmcap", TraceSaveFormat::Native),
        ("head-strict.saz", TraceSaveFormat::SazStrict),
        ("head-extended.saz", TraceSaveFormat::SazExtended),
    ] {
        let output = root.path().join(name);
        source
            .save_traffic_trace(
                output.clone(),
                TraceSaveOptions {
                    format,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let reopened = app(&root.path().join(format!("{name}-cache")));
        assert_eq!(
            import(&reopened, &output).await.issues,
            Vec::<String>::new()
        );
        let row = all_sessions(&reopened).pop().unwrap();
        let expected_path = if protocol == "HTTP/1.0" { "/" } else { "/item" };
        assert_eq!(
            row.url,
            format!("https://head-limit.example.test{expected_path}")
        );
        assert_eq!(row.protocol, protocol);
    }
}

fn expected_http2_request(
    mut reader: impl BufRead,
    total_bytes: u64,
) -> Option<(String, bool, u64)> {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_ascii_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    if !matches!(parts.next(), Some("HTTP/2" | "HTTP/2.0")) {
        return None;
    }
    let absolute = target
        .parse::<http::Uri>()
        .ok()
        .and_then(|uri| uri.authority().cloned());
    let mut authority = None;
    let mut host = None;
    let mut head_end = line.len() as u64;
    let mut field = Vec::new();
    loop {
        field.clear();
        let read = reader.read_until(b'\n', &mut field).unwrap();
        head_end += read as u64;
        if read == 0 || matches!(field.as_slice(), b"\r\n" | b"\n") {
            break;
        }
        if let Some(value) = field.strip_prefix(b":authority:") {
            authority = std::str::from_utf8(value)
                .ok()
                .and_then(|value| value.trim().parse().ok());
        } else if field
            .get(..5)
            .is_some_and(|name| name.eq_ignore_ascii_case(b"host:"))
        {
            host = std::str::from_utf8(&field[5..])
                .ok()
                .and_then(|value| value.trim().parse().ok());
        }
    }
    let authority = authority
        .or(absolute)
        .or(host)
        .expect("HTTP/2 request has no authority");
    Some((
        authority.host().trim_matches(['[', ']']).to_owned(),
        method == "POST",
        total_bytes - head_end,
    ))
}

fn all_sessions(app: &Application) -> Vec<transmog_app::SessionSummary> {
    let mut rows = Vec::new();
    let mut cursor = None;
    loop {
        let page = app
            .query_sessions(SessionQueryInput {
                cursor,
                limit: Some(1000),
                ..Default::default()
            })
            .unwrap();
        rows.extend(page.sessions);
        cursor = page.next_cursor;
        if cursor.is_none() {
            return rows;
        }
    }
}

/// Uses the supplied archive in place. Assertions and output contain only counts.
#[tokio::test]
#[ignore = "set TRANSMOG_SAZ_VERIFY_FILE to a local Fiddler SAZ archive"]
async fn verify_local_fiddler_archive() {
    let path = std::env::var_os("TRANSMOG_SAZ_VERIFY_FILE").expect("set TRANSMOG_SAZ_VERIFY_FILE");
    let path = Path::new(&path);
    let mut zip = ZipArchive::new(File::open(path).unwrap()).unwrap();
    let mut http2 = BTreeMap::new();
    for name in request_members(&zip) {
        let member = zip.by_name(&name).unwrap();
        let total_bytes = member.size();
        if let Some(expected) = expected_http2_request(BufReader::new(member), total_bytes) {
            let id = request_member_number(&name).unwrap().to_string();
            http2.insert(id, expected);
        }
    }
    assert!(!http2.is_empty());

    let root = tempfile::tempdir().unwrap();
    let app = app(&root.path().join("cache"));
    let report = import(&app, path).await;
    assert_eq!(report.issues.len(), 0, "import issue count");
    let rows = all_sessions(&app);
    assert_eq!(rows.len(), report.trace.sessions);
    let (mut verified, mut posts, mut certificates, mut dns_failures, mut diagnostics) =
        (0, 0, 0, 0, 0);
    let mut socket_ids = HashSet::new();
    for row in &rows {
        let detail = app.session_detail(&row.id).unwrap();
        if row.protocol == "HTTP/2" {
            let (host, post, bytes) = &http2[detail.original_id.as_ref().unwrap()];
            assert!(row.host == *host, "HTTP/2 hostname did not survive");
            assert_eq!(row.request_bytes, *bytes, "HTTP/2 request length");
            verified += 1;
            if *post {
                assert!(matches!(row.method.as_str(), "POST"));
                assert_eq!(
                    app.composer_source(&row.id).unwrap().body.len() as u64,
                    *bytes * 2
                );
                posts += 1;
            }
        }
        if detail
            .diagnostics
            .iter()
            .any(|text| text.starts_with("Fiddler CONNECT diagnostic"))
        {
            assert_eq!(row.response_bytes, 0);
            diagnostics += 1;
        }
        for transport in &detail.performance.transports {
            if transport.outcome == TransportOutcome::DnsFailed {
                assert_eq!(detail.terminal_state, "failed");
                dns_failures += 1;
            }
            if let Some(tls) = &transport.tls
                && !tls.server_chain.is_empty()
            {
                certificates += 1;
            }
            if transport.leg == "upstream" && transport.shared {
                socket_ids.insert(transport.connection_id.clone());
            }
        }
    }
    assert_eq!(verified, http2.len());
    println!(
        "{} sessions, {verified} HTTP/2 hosts, {posts} readable POST bodies, {certificates} TLS certificate chains, {dns_failures} DNS failures, {diagnostics} CONNECT diagnostics, {} shared upstream socket IDs, {} import issues",
        rows.len(),
        socket_ids.len(),
        report.issues.len()
    );
}
