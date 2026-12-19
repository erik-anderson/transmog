use super::*;
use crate::{AppConfig, BodyStoreConfig, body_store::SavedBodySource};
use std::{
    io::{self, Read},
    sync::Arc,
};
use transmog_core::{
    ClientIdentity, ConnectionId, HeaderBlock, HttpLegVersion, RequestHead, ResponseHead,
    SessionId, SessionMetadata, StreamId, Target,
    intercept::{ExchangeId, ExchangeMetadata as CapturedMetadata},
    observe::{ObserverEvent, ObserverEventKind},
};
use transmog_extensions::Manifest;

fn manifest() -> Manifest {
    serde_json::from_value(serde_json::json!({
        "formatVersion":1,"apiVersion":1,"runtime":"javascript-es2022","id":"office","name":"Office","version":"1.0.0","visualizers":[],"files":[],
        "trafficColumns":[{"id":"protocol","name":"Protocol","inputs":{"request":{"headers":["soapaction"],"body":"none"},"response":{"headers":["content-type"],"body":"none"}},"values":[
            {"value":"MS-FSSHTTP","matches":[{"direction":"response","contentTypes":["application/soap+xml"],"headers":[{"direction":"request","name":"soapaction","test":{"op":"equals","value":"CellStorageService"}}]}]},
            {"value":"Office","matches":[{"direction":"request","headers":[{"direction":"request","name":"soapaction","test":{"op":"present"}}]}]}
        ]}]
    })).unwrap()
}
#[derive(Debug)]
struct NeverRead;
impl SavedBodySource for NeverRead {
    fn open(&self) -> io::Result<Box<dyn Read + Send>> {
        panic!("A classification must never open a body")
    }
    fn length(&self) -> Option<u64> {
        Some(1_000_000_000)
    }
}
#[test]
#[allow(clippy::too_many_lines)] // Keep the ordered real catalog and unread saved-body fixture together.
fn retained_classifications_use_both_client_heads_without_loading_code_or_bodies() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("extension");
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec(&manifest()).unwrap(),
    )
    .unwrap();
    let registry = transmog_extension_registry::Registry::load(root.path().join("installed"), None);
    registry.register_directory(&directory, false).unwrap();
    let app = Application::new(AppConfig {
        extensions: Some(registry.clone()),
        body_store: Some(BodyStoreConfig::product_default(root.path().join("bodies"))),
        ..AppConfig::default()
    })
    .unwrap();
    let target = Target {
        scheme: "https".into(),
        authority: "office.invalid".into(),
        host: "office.invalid".into(),
        port: 443,
        path: "/".into(),
        query: None,
    };
    let metadata = CapturedMetadata::from_session(
        &SessionMetadata {
            session_id: SessionId(1),
            downstream_connection_id: ConnectionId(1),
            stream_id: StreamId(1),
            client_addr: "127.0.0.1:1000".parse().unwrap(),
            client_identity: ClientIdentity::default(),
            proxy_addr: "127.0.0.1:8888".parse().unwrap(),
            ingress_version: HttpLegVersion::Http1,
            egress_version: None,
        },
        target.clone(),
    );
    let catalog = app.service.catalog();
    catalog.apply(ObserverEvent {
        exchange_id: ExchangeId(1),
        sequence: 1,
        kind: ObserverEventKind::ExchangeStarted {
            metadata: Arc::new(metadata.clone()),
        },
    });
    catalog.apply(ObserverEvent {
        exchange_id: ExchangeId(1),
        sequence: 2,
        kind: ObserverEventKind::RequestHeadObserved {
            boundary: ExchangeBoundary::ClientRequest,
            head: RequestHead {
                method: "POST".into(),
                target: target.clone(),
                headers: HeaderBlock::from_fields(vec![
                    HeaderField::try_new("SOAPAction", "CellStorageService").unwrap(),
                ]),
                source_version: HttpLegVersion::Http1,
            },
        },
    });
    app.body_store.as_ref().unwrap().register_saved(
        ExchangeId(1),
        ExchangeBoundary::ClientResponse,
        &HeaderBlock::default(),
        None,
        Arc::new(NeverRead),
        1_000_000_000,
        true,
    );
    let ids = vec![format!("{:032x}", 1)];
    let keys = vec!["office:protocol".into()];
    assert_eq!(app.extension_traffic_columns().len(), 1);
    assert_eq!(
        app.classify_traffic_rows(&ids, &keys).unwrap()[0].values[&keys[0]],
        vec!["Office"]
    );
    for (sequence, boundary, expected) in [
        (3, ExchangeBoundary::UpstreamResponse, vec!["Office"]),
        (
            4,
            ExchangeBoundary::ClientResponse,
            vec!["MS-FSSHTTP", "Office"],
        ),
    ] {
        catalog.apply(ObserverEvent {
            exchange_id: ExchangeId(1),
            sequence,
            kind: ObserverEventKind::ResponseHeadObserved {
                boundary,
                ended_at_headers: false,
                head: ResponseHead {
                    status: 200,
                    headers: HeaderBlock::from_fields(vec![
                        HeaderField::try_new("Content-Type", "application/soap+xml; charset=utf-8")
                            .unwrap(),
                    ]),
                    source_version: HttpLegVersion::Http1,
                },
            },
        });
        assert_eq!(
            app.classify_traffic_rows(&ids, &keys).unwrap()[0].values[&keys[0]],
            expected
        );
    }
    assert!(app.classify_traffic_rows(&ids, &[]).unwrap().is_empty());
    assert!(
        app.classify_traffic_rows(&vec![ids[0].clone(); 513], &keys)
            .is_err()
    );
    // A second retained exchange has no matching headers. Its saved body must
    // remain untouched while list and facet queries scan retained headers.
    let mut second_metadata = metadata;
    second_metadata.exchange_id = ExchangeId(2);
    catalog.apply(ObserverEvent {
        exchange_id: ExchangeId(2),
        sequence: 1,
        kind: ObserverEventKind::ExchangeStarted {
            metadata: Arc::new(second_metadata),
        },
    });
    catalog.apply(ObserverEvent {
        exchange_id: ExchangeId(2),
        sequence: 2,
        kind: ObserverEventKind::RequestHeadObserved {
            boundary: ExchangeBoundary::ClientRequest,
            head: RequestHead {
                method: "GET".into(),
                target,
                headers: HeaderBlock::default(),
                source_version: HttpLegVersion::Http1,
            },
        },
    });
    let filter = ClassificationFilter {
        column: keys[0].clone(),
        values: vec![crate::TrafficFilterValue::Text("ms-fsshttp".into())],
    };
    let query = crate::SessionQueryInput {
        extension_filters: vec![filter.clone()],
        limit: Some(1),
        ..Default::default()
    };
    let page = app.query_sessions(query.clone()).unwrap();
    assert_eq!(page.total_matched, 1);
    assert_eq!(page.retained_count, 2);
    assert_eq!(page.sessions[0].id, ids[0]);
    assert_eq!(app.matching_traffic_ids(&query).unwrap(), ids);
    let view = app.query_traffic_view(&query).unwrap();
    assert_eq!(view.ids, ids);
    app.release_traffic_view(&view.id);
    let counts = app
        .extension_traffic_facets(&ClassificationFacetInput {
            query: query.clone(),
            column: keys[0].clone(),
        })
        .unwrap();
    assert_eq!(counts.matching_entries, 2);
    assert_eq!(counts.draft_entries, 1);
    assert_eq!(counts.omitted_entries, 0);
    assert_eq!(
        counts
            .options
            .iter()
            .map(|option| (option.label.as_str(), option.count))
            .collect::<Vec<_>>(),
        vec![("MS-FSSHTTP", 1), ("Office", 1), ("No match", 1)]
    );
    let unmatched = crate::SessionQueryInput {
        extension_filters: vec![ClassificationFilter {
            values: vec![crate::TrafficFilterValue::Unavailable],
            ..filter.clone()
        }],
        ..Default::default()
    };
    assert_eq!(
        app.query_sessions(unmatched).unwrap().sessions[0].id,
        format!("{:032x}", 2)
    );
    let host_request = crate::TrafficFacetInput {
        query: crate::SessionQueryInput {
            host: Some("other.invalid".into()),
            ..query.clone()
        },
        dimension: crate::TrafficDimension::Column(crate::workspace::TrafficColumn::Host),
        search: None,
        include_values: vec![],
        offset: 0,
        limit: None,
    };
    let hosts = app.traffic_facets(&host_request).unwrap();
    assert_eq!(
        hosts.matching_entries, 1,
        "Header scan incorrectly included the edited host restriction"
    );
    assert_eq!(hosts.options[0].label, "office.invalid");
    for column in ["not-a-qualified-key", "missing:column"] {
        let query = crate::SessionQueryInput {
            extension_filters: vec![ClassificationFilter {
                column: column.into(),
                ..filter.clone()
            }],
            ..Default::default()
        };
        assert!(app.query_sessions(query).is_err());
    }
    // Empty alternatives are unrestricted, even if retained headers are too
    // large to classify. Selecting real alternatives must still report limits.
    let target = catalog
        .with_heads(ExchangeId(2), |heads| {
            heads.request_heads[0].head.target.clone()
        })
        .unwrap();
    catalog.apply(ObserverEvent {
        exchange_id: ExchangeId(2),
        sequence: 3,
        kind: ObserverEventKind::RequestHeadObserved {
            boundary: ExchangeBoundary::ClientRequest,
            head: RequestHead {
                method: "GET".into(),
                target,
                headers: HeaderBlock::from_fields(vec![
                    HeaderField::try_new("x-padding", "x")
                        .unwrap();
                    4097
                ]),
                source_version: HttpLegVersion::Http1,
            },
        },
    });
    let empty = crate::SessionQueryInput {
        extension_filters: vec![ClassificationFilter {
            values: vec![],
            ..filter.clone()
        }],
        ..Default::default()
    };
    assert_eq!(app.query_sessions(empty).unwrap().total_matched, 2);
    assert!(
        app.query_sessions(query.clone()).is_err(),
        "Limited evidence was treated as No match"
    );
    let counts = app
        .extension_traffic_facets(&ClassificationFacetInput {
            query: crate::SessionQueryInput::default(),
            column: keys[0].clone(),
        })
        .unwrap();
    assert_eq!(counts.omitted_entries, 1);
    assert_eq!(
        counts
            .options
            .iter()
            .find(|option| option.label == "No match")
            .unwrap()
            .count,
        0
    );
    registry.set_enabled("office", false).unwrap();
    assert!(
        app.query_sessions(query).is_err(),
        "Unavailable filters must not silently broaden Traffic"
    );
    assert!(app.extension_traffic_columns().is_empty());
    assert!(app.classify_traffic_rows(&ids, &keys).unwrap().is_empty());
    assert_eq!(
        std::fs::read_dir(&directory).unwrap().count(),
        1,
        "No source module was required"
    );
}

#[test]
fn partial_header_work_never_yields_a_misleading_classification() {
    let declaration = manifest().traffic_columns.remove(0);
    let columns = vec![("office:protocol".into(), declaration)];
    let names = [
        BTreeSet::from(["soapaction".into()]),
        BTreeSet::from(["content-type".into()]),
    ];
    let mut request = vec![HeaderField::try_new("SOAPAction", "CellStorageService").unwrap()];
    let response = vec![HeaderField::try_new("Content-Type", "application/soap+xml").unwrap()];
    let run = |request: &[HeaderField], budget: &mut Budget| {
        classify(
            "row",
            Some(request),
            Some(&response),
            &columns,
            &names,
            budget,
        )
    };
    assert_eq!(
        run(&request, &mut Budget::default()).values["office:protocol"],
        vec!["MS-FSSHTTP", "Office"]
    );
    request[0].redact_value();
    assert_eq!(
        run(&request, &mut Budget::default()).values["office:protocol"],
        vec!["Office"],
        "Present may match a redacted name; a value predicate cannot"
    );
    for mut budget in [
        Budget {
            work: Cell::new(3),
            ..Budget::default()
        },
        Budget {
            bytes: 1,
            ..Budget::default()
        },
        Budget {
            output: 1,
            ..Budget::default()
        },
    ] {
        let result = run(&request, &mut budget);
        assert!(result.limited);
        assert!(result.values.is_empty());
    }
}

#[test]
fn matching_work_charges_value_bytes_before_parsing_long_content_types() {
    let column = manifest().traffic_columns.remove(0);
    let columns = vec![("office:protocol".into(), column)];
    let names = [
        BTreeSet::from(["soapaction".into()]),
        BTreeSet::from(["content-type".into()]),
    ];
    let request = [HeaderField::try_new("SOAPAction", "CellStorageService").unwrap()];
    let response = [HeaderField::try_new(
        "Content-Type",
        format!("application/soap+xml; {}", " ".repeat(512 * 1024)),
    )
    .unwrap()];
    let result = classify(
        "row",
        Some(&request),
        Some(&response),
        &columns,
        &names,
        &mut Budget::default(),
    );
    assert!(result.limited);
    assert!(result.values.is_empty());
}

#[test]
fn prepared_alternatives_preserve_unicode_or_and_limited_evidence() {
    let mut column = manifest().traffic_columns.remove(0);
    column.values[0].value = "Straße".into();
    column.values[1].value = "STRAẞE".into();
    let mut values = (0..126)
        .map(|index| crate::TrafficFilterValue::Text(format!("Unknown {index}")))
        .collect::<Vec<_>>();
    values.extend([
        crate::TrafficFilterValue::Text("straße".into()),
        crate::TrafficFilterValue::Unavailable,
    ]);
    let filter = ClassificationFilter {
        column: "office:protocol".into(),
        values,
    };
    let prepared = filter.prepare(&column);
    let row = |labels: Vec<&str>, limited| TrafficClassification {
        id: "row".into(),
        values: BTreeMap::from([(
            "office:protocol".into(),
            labels.into_iter().map(String::from).collect(),
        )]),
        limited,
    };
    assert!(prepared.matches(&row(vec!["Straße"], false)));
    assert!(prepared.matches(&row(vec!["STRAẞE"], false)));
    assert!(prepared.matches(&row(vec![], false)));
    assert!(!prepared.matches(&row(vec!["Unrelated"], false)));
    assert!(!prepared.matches(&row(vec![], true)));
    let selected = ClassificationFilter {
        column: filter.column.clone(),
        values: vec![crate::TrafficFilterValue::Text("straße".into())],
    };
    assert!(!selected.prepare(&column).matches(&row(vec![], false)));
}

fn upstream_fixture() -> transmog_core::performance::TransportObservation {
    use transmog_core::{
        PublicCertificate, TlsEvidence, VerificationResult,
        performance::{TransportObservation, TransportOutcome},
    };
    use transmog_tls::{EndpointIdentity, ProxyCa};
    let ca = ProxyCa::generate("Recorded P-256 CA", 2).unwrap();
    let leaf = ca
        .issue(EndpointIdentity::parse("localhost").unwrap(), 1)
        .unwrap();
    let chain = [&leaf.certificate, ca.certificate()]
        .into_iter()
        .map(|cert| {
            let der = cert.to_der().unwrap();
            PublicCertificate {
                sha256: transmog_extensions::sha256(&der),
                der: der.into(),
                ..Default::default()
            }
        })
        .collect();
    TransportObservation {
        leg: "upstream".into(),
        connection_id: "connected".into(),
        outcome: TransportOutcome::Connected,
        tls: Some(TlsEvidence {
            verification: Some(VerificationResult::Verified),
            server_chain: chain,
            chain_source: Some("verification-path".into()),
            details: BTreeMap::from([(
                TlsEvidence::PUBLIC_TRUST.into(),
                TlsEvidence::public_trust_label(true).into(),
            )]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn with_paths(
    app: &Application,
    id: u64,
    paths: Vec<transmog_core::performance::TransportObservation>,
) -> String {
    let mut metadata = CapturedMetadata::from_session(
        &SessionMetadata {
            session_id: SessionId(1),
            downstream_connection_id: ConnectionId(1),
            stream_id: StreamId(1),
            client_addr: "127.0.0.1:1000".parse().unwrap(),
            client_identity: ClientIdentity::default(),
            proxy_addr: "127.0.0.1:8888".parse().unwrap(),
            ingress_version: HttpLegVersion::Http1,
            egress_version: None,
        },
        Target {
            scheme: "https".into(),
            authority: "localhost".into(),
            host: "localhost".into(),
            port: 443,
            path: "/".into(),
            query: None,
        },
    );
    let exchange_id = ExchangeId(id.into());
    metadata.exchange_id = exchange_id;
    let target = metadata.original_target.as_target().clone();
    let catalog = app.service.catalog();
    catalog.apply(ObserverEvent {
        exchange_id,
        sequence: 1,
        kind: ObserverEventKind::ExchangeStarted {
            metadata: Arc::new(metadata),
        },
    });
    catalog.apply(ObserverEvent {
        exchange_id,
        sequence: 2,
        kind: ObserverEventKind::RequestHeadObserved {
            boundary: ExchangeBoundary::ClientRequest,
            head: RequestHead {
                method: "GET".into(),
                target,
                headers: HeaderBlock::from_fields(vec![]),
                source_version: HttpLegVersion::Http1,
            },
        },
    });
    catalog.apply(ObserverEvent {
        exchange_id,
        sequence: 3,
        kind: ObserverEventKind::Performance(transmog_core::performance::PerformanceEvidence {
            transports: paths,
            ..Default::default()
        }),
    });
    format!("{id:032x}")
}

fn recorded_paths(app: &Application) -> Vec<String> {
    use transmog_core::{TlsEvidence, performance::TransportOutcome};
    let path = upstream_fixture();
    let mut failed = path.clone();
    failed.connection_id = "failed".into();
    failed.outcome = TransportOutcome::TlsFailed;
    let mut downstream = path.clone();
    downstream.leg = "client".into();
    let mut peer = path.clone();
    peer.tls.as_mut().unwrap().chain_source = Some("peer-presented".into());
    let mut other = path.clone();
    other.connection_id = "resumed".into();
    let tls = other.tls.as_mut().unwrap();
    tls.chain_source = Some("resumed-session-verification-path".into());
    tls.details.insert(
        TlsEvidence::PUBLIC_TRUST.into(),
        TlsEvidence::public_trust_label(false).into(),
    );
    let mut imported = path.clone();
    let tls = imported.tls.as_mut().unwrap();
    tls.chain_source = Some("verified-path".into());
    tls.details.clear();
    let mut missing = path.clone();
    missing.tls.as_mut().unwrap().server_chain[1].der = Arc::default();
    let mut leaf = path.clone();
    let tls = leaf.tls.as_mut().unwrap();
    tls.client_chain = tls.server_chain.clone();
    tls.server_chain[1] = non_matching_ca();
    let mut intermediate = path.clone();
    intermediate
        .tls
        .as_mut()
        .unwrap()
        .server_chain
        .push(non_matching_ca());
    vec![
        with_paths(app, 1, vec![failed.clone(), path.clone(), other]),
        with_paths(app, 2, vec![downstream, failed]),
        with_paths(app, 3, vec![peer]),
        with_paths(app, 4, vec![imported]),
        with_paths(app, 5, vec![missing]),
        with_paths(app, 6, vec![leaf]),
        with_paths(app, 7, vec![intermediate]),
        with_paths(app, 8, vec![path]),
    ]
}

fn tls_application(root: &std::path::Path) -> Application {
    let registry = transmog_extension_registry::Registry::load(root.join("installed"), None);
    registry
        .register_directory(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../extensions/tls")
                .canonicalize()
                .unwrap(),
            false,
        )
        .unwrap();
    Application::new(AppConfig {
        extensions: Some(registry),
        ..Default::default()
    })
    .unwrap()
}

#[test]
fn verified_ca_keys_drive_cells_filters_counts_and_certificate_details() {
    let root = tempfile::tempdir().unwrap();
    let app = tls_application(root.path());
    let key = String::from("net.transmog.tls:p256-ca");
    assert_eq!(
        app.extension_traffic_columns()[0].upstream_server_ca_key,
        Some(transmog_extensions::CaKeyCurve::Secp256r1)
    );
    let ids = recorded_paths(&app);
    let rows = app
        .classify_traffic_rows(&ids, std::slice::from_ref(&key))
        .unwrap();
    assert_eq!(rows.len(), 8);
    for (row, expected) in rows.iter().zip([
        vec!["Yes · public root", "Yes · other root"],
        vec!["N/A"],
        vec!["Insufficient evidence"],
        vec!["Yes · root set unknown"],
        vec!["Insufficient evidence"],
        vec![],
        vec!["Yes · public root"],
        vec!["Yes · public root"],
    ]) {
        assert!(!row.limited);
        assert_eq!(row.values[&key], expected, "{}", row.id);
    }
    let query = crate::SessionQueryInput {
        extension_filters: vec![ClassificationFilter {
            column: key.clone(),
            values: vec![crate::TrafficFilterValue::Text("Yes · public root".into())],
        }],
        limit: Some(1),
        ..Default::default()
    };
    assert_eq!(app.query_sessions(query.clone()).unwrap().total_matched, 3);
    let facet = app
        .extension_traffic_facets(&ClassificationFacetInput { column: key, query })
        .unwrap();
    assert_eq!(facet.draft_entries, 3);
    assert_eq!(facet.options.last().unwrap().count, 1);
    let details = app.inspect_certificates(&ids[0]).unwrap();
    for connection in &details.connections {
        if connection.title.contains("P-256 CA") {
            assert_eq!(
                connection.p256_ca_fingerprints,
                connection.server_chain[1..]
            );
        } else {
            assert_eq!(connection.p256_ca_fingerprints, Vec::<String>::new());
        }
    }
    let intermediate = app.inspect_certificates(&ids[6]).unwrap();
    let connection = &intermediate.connections[0];
    assert_eq!(
        connection.p256_ca_fingerprints,
        connection.server_chain[1..2]
    );
    assert_eq!(
        details
            .connections
            .iter()
            .filter(|c| c.title.contains("P-256 CA"))
            .count(),
        2
    );
    assert!(
        details
            .certificates
            .iter()
            .any(|c| c.fields.iter().any(|f| f.value == "P-256 (secp256r1)"))
    );
}

fn non_matching_ca() -> transmog_core::PublicCertificate {
    use boring::{
        ec::{EcGroup, EcKey},
        nid::Nid,
        pkey::PKey,
        x509::X509,
    };
    let key = PKey::from_ec_key(
        EcKey::generate(&EcGroup::from_curve_name(Nid::SECP384R1).unwrap()).unwrap(),
    )
    .unwrap();
    let mut cert = X509::builder().unwrap();
    cert.set_pubkey(&key).unwrap();
    cert.set_not_before(&boring::asn1::Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    cert.set_not_after(&boring::asn1::Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    cert.sign(&key, boring::hash::MessageDigest::sha256())
        .unwrap();
    let der = cert.build().to_der().unwrap();
    transmog_core::PublicCertificate {
        sha256: transmog_extensions::sha256(&der),
        der: der.into(),
        ..Default::default()
    }
}

#[test]
fn recorded_root_membership_handles_missing_and_conflicting_netlog_facts() {
    use transmog_core::TlsEvidence;
    let mut tls = TlsEvidence {
        chain_source: Some("verified-path".into()),
        ..Default::default()
    };
    assert_eq!(tls.known_public_root(), None);
    tls.details
        .insert("Chromium is_issued_by_known_root".into(), "true".into());
    assert_eq!(tls.known_public_root(), Some(true));
    tls.details.insert(
        TlsEvidence::PUBLIC_TRUST.into(),
        TlsEvidence::public_trust_label(false).into(),
    );
    assert_eq!(tls.known_public_root(), None);
}

#[test]
fn repeated_leaf_in_a_recorded_path_is_never_an_issuer() {
    let root = tempfile::tempdir().unwrap();
    let app = tls_application(root.path());
    let mut path = upstream_fixture();
    let chain = &mut path.tls.as_mut().unwrap().server_chain;
    chain[1] = chain[0].clone();
    let id = with_paths(&app, 1, vec![path]);
    let key = "net.transmog.tls:p256-ca";
    let rows = app
        .classify_traffic_rows(std::slice::from_ref(&id), &[key.into()])
        .unwrap();
    assert_eq!(rows[0].values[key], ["Insufficient evidence"]);
    let view = app.inspect_certificates(&id).unwrap();
    assert_eq!(view.connections[0].server_chain.len(), 1);
    assert_eq!(
        view.connections[0].p256_ca_fingerprints,
        Vec::<String>::new()
    );
    assert!(!view.connections[0].title.contains("P-256 CA"));
}

#[test]
fn ca_classification_respects_parse_limits_and_reuses_cached_curves() {
    let app = Application::new(AppConfig::default()).unwrap();
    let id = with_paths(&app, 1, vec![upstream_fixture()]);
    let manifest: Manifest =
        serde_json::from_str(include_str!("../../../../extensions/tls/manifest.json")).unwrap();
    let key = "net.transmog.tls:p256-ca";
    let columns = PreparedColumns::new(vec![(key.into(), manifest.traffic_columns[0].clone())]);
    let mut budget = Budget {
        parses: 0,
        ..Default::default()
    };
    let limited = columns.row(&app, &id, &mut budget).unwrap();
    assert!(limited.limited && limited.values.is_empty());
    budget.parses = 1;
    for _ in 0..2 {
        let row = columns.row(&app, &id, &mut budget).unwrap();
        assert!(!row.limited);
        assert_eq!(row.values[key], ["Yes · public root"]);
        assert_eq!(budget.parses, 0);
    }
}

#[test]
fn tls_algorithms_use_current_established_upstream_handshakes_for_cells_and_filters() {
    let root = tempfile::tempdir().unwrap();
    let app = tls_application(root.path());
    let key = String::from("net.transmog.tls:algorithms");
    let ca = String::from("net.transmog.tls:p256-ca");
    let choices = app.extension_traffic_columns();
    let choice = choices.iter().find(|column| column.key == key).unwrap();
    assert_eq!(
        choice.upstream_tls,
        Some(transmog_extensions::TlsInput::Algorithms)
    );
    assert_eq!(choice.upstream_server_ca_key, None);
    assert_eq!(
        choice
            .values
            .iter()
            .filter(|v| !choice.observed_only.contains(v))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "PQC · X25519MLKEM768",
            "PQC · ML-DSA-44",
            "PQC · ML-DSA-65",
            "PQC · ML-DSA-87",
            "Classical · X25519",
            "Classical · P-256",
            "Classical · P-384",
            "No new exchange",
            "Unknown exchange",
            "N/A"
        ]
    );
    let ca_choice = choices.iter().find(|column| column.key == ca).unwrap();
    assert_eq!(ca_choice.observed_only, [] as [String; 0]);

    let ids = recorded_algorithms(&app);
    let rows = app
        .classify_traffic_rows(&ids, &[ca.clone(), key.clone()])
        .unwrap();
    let pq = "PQC · X25519MLKEM768";
    let x = "Classical · X25519";
    assert_eq!(rows.len(), ids.len());
    for (row, expected) in rows.iter().zip([
        vec![pq, "PQC · ML-DSA-65"],
        vec!["N/A"],
        vec![x],
        vec!["PQC · ML-DSA-44", x],
        vec![pq],
        vec!["No new exchange"],
        vec!["Unknown exchange"],
        vec![pq, "PQC · ML-DSA-87"],
        vec!["Unknown exchange"],
        vec![pq, "PQC · ML-DSA-65", x],
    ]) {
        assert!(!row.limited);
        assert_eq!(row.values[&key], expected, "{}", row.id);
    }
    assert_eq!(rows[0].values[&ca], ["Yes · public root"]);
    assert_eq!(rows[7].values[&ca], ["Insufficient evidence"]);
    let query = crate::SessionQueryInput {
        extension_filters: vec![ClassificationFilter {
            column: key.clone(),
            values: vec![crate::TrafficFilterValue::Text(pq.into())],
        }],
        ..Default::default()
    };
    assert_eq!(app.query_sessions(query.clone()).unwrap().total_matched, 4);
    let facets = app
        .extension_traffic_facets(&ClassificationFacetInput { column: key, query })
        .unwrap();
    assert_eq!(facets.draft_entries, 4);
    assert_eq!(facets.options.len(), choice.values.len());
    assert_eq!(
        facets.options.iter().find(|o| o.label == x).unwrap().count,
        3
    );
}

#[test]
fn tls_algorithms_do_not_read_certificates_or_exceed_the_output_budget() {
    let app = Application::new(AppConfig::default()).unwrap();
    let mut path = upstream_fixture();
    let tls = path.tls.as_mut().unwrap();
    tls.details
        .insert("Negotiated group".into(), "P-256".into());
    let id = with_paths(&app, 1, vec![path]);
    let manifest: Manifest =
        serde_json::from_str(include_str!("../../../../extensions/tls/manifest.json")).unwrap();
    let key = "net.transmog.tls:algorithms";
    let columns = PreparedColumns::new(vec![(key.into(), manifest.traffic_columns[1].clone())]);
    let mut budget = Budget {
        parses: 0,
        bytes: 0,
        ..Default::default()
    };
    let result = columns.row(&app, &id, &mut budget).unwrap();
    assert_eq!(result.values[key], ["Classical · P-256"]);
    budget.output = 0;
    let limited = columns.row(&app, &id, &mut budget).unwrap();
    assert!(limited.limited && limited.values.is_empty());
}

#[test]
fn tls_algorithms_reject_historical_or_inconsistent_exchange_evidence() {
    let root = tempfile::tempdir().unwrap();
    let app = tls_application(root.path());
    let key = "net.transmog.tls:algorithms";
    let mut path = upstream_fixture();
    let details = &mut path.tls.as_mut().unwrap().details;
    details.insert("Negotiated group ID".into(), "0x11ec".into());
    details.insert("Negotiated TLS version".into(), "TLSv1.2".into());
    details.insert("Peer handshake signature".into(), "mldsa44".into());
    let mut abbreviated = path.clone();
    abbreviated.tls_resumed = Some(true);
    let mut unversioned = abbreviated.clone();
    unversioned
        .tls
        .as_mut()
        .unwrap()
        .details
        .remove("Negotiated TLS version");
    let mut bad_id = unversioned.clone();
    bad_id.tls_resumed = Some(false);
    bad_id.tls.as_mut().unwrap().details = BTreeMap::from([
        ("Negotiated group ID".into(), "+4588".into()),
        (
            "Peer handshake signature".into(),
            "slhdsa_sha2_128s_extra".into(),
        ),
    ]);
    let mut hybrid = bad_id.clone();
    hybrid.tls.as_mut().unwrap().details = BTreeMap::from([
        ("Negotiated group ID".into(), "4586".into()),
        ("Peer handshake signature".into(), "0x091c".into()),
    ]);
    let mut conflict = path.clone();
    conflict.tls_version = Some("TLS 1.3".into());
    let mut inconsistent_resume = hybrid.clone();
    inconsistent_resume
        .tls
        .as_mut()
        .unwrap()
        .details
        .insert("Session resumed".into(), "Yes".into());
    let mut marker = hybrid.clone();
    marker.tls_resumed = None;
    marker.tls.as_mut().unwrap().details = BTreeMap::from([(
        "Key exchange".into(),
        "Not performed (TLS 1.2 session resumed)".into(),
    )]);
    let mut fresh = marker.clone();
    fresh.tls_resumed = Some(false);
    let mut tls13 = marker.clone();
    tls13.tls_version = Some("TLS 1.3".into());
    let mut malformed = hybrid.clone();
    malformed
        .tls
        .as_mut()
        .unwrap()
        .details
        .insert("Session resumed".into(), "?".into());
    let ids = [
        path,
        abbreviated,
        unversioned,
        bad_id,
        hybrid,
        conflict,
        inconsistent_resume,
        marker,
        fresh,
        tls13,
        malformed,
    ]
    .into_iter()
    .enumerate()
    .map(|(i, transport)| with_paths(&app, i as u64 + 1, vec![transport]))
    .collect::<Vec<_>>();
    let rows = app.classify_traffic_rows(&ids, &[key.into()]).unwrap();
    assert_eq!(rows[0].values[key], ["Unknown exchange"]);
    assert_eq!(rows[1].values[key], ["No new exchange"]);
    assert_eq!(rows[2].values[key], ["Unknown exchange"]);
    assert_eq!(rows[3].values[key], ["Unknown exchange"]);
    assert_eq!(
        rows[4].values[key],
        ["PQC · ML-KEM-512 + X25519", "PQC · SLH-DSA"]
    );
    assert_eq!(rows[5].values[key], ["Unknown exchange"]);
    assert_eq!(rows[6].values[key], ["Unknown exchange"]);
    assert_eq!(rows[7].values[key], ["No new exchange"]);
    for row in &rows[8..] {
        assert_eq!(row.values[key], ["Unknown exchange"]);
    }
}

fn recorded_algorithms(app: &Application) -> [String; 10] {
    use transmog_core::performance::TransportOutcome;
    let mut hybrid = upstream_fixture();
    hybrid.tls_version = Some("TLSv1.3".into());
    let details = &mut hybrid.tls.as_mut().unwrap().details;
    details.insert("Negotiated group".into(), "X25519MLKEM768".into());
    details.insert("Negotiated group ID".into(), "0x11ec".into());
    details.insert("Peer handshake signature".into(), "mldsa65".into());
    let mut failed = hybrid.clone();
    failed.outcome = TransportOutcome::TlsFailed;
    let mut downstream = hybrid.clone();
    downstream.leg = "client".into();
    let mut classical = upstream_fixture();
    classical.connection_id = "classical".into();
    let details = &mut classical.tls.as_mut().unwrap().details;
    details.insert("Negotiated group".into(), "X25519".into());
    details.insert(
        "Peer handshake signature".into(),
        "ecdsa_secp256r1_sha256".into(),
    );
    let mut signature = classical.clone();
    signature
        .tls
        .as_mut()
        .unwrap()
        .details
        .insert("Local handshake signature".into(), "mldsa44".into());
    let mut resumed = hybrid.clone();
    resumed.tls_resumed = Some(true);
    let mut abbreviated = resumed.clone();
    abbreviated.tls_version = Some("TLS 1.2".into());
    let mut conflict = classical.clone();
    conflict
        .tls
        .as_mut()
        .unwrap()
        .details
        .insert("Negotiated group ID".into(), "0x11ec".into());
    let mut imported = upstream_fixture();
    let tls = imported.tls.as_mut().unwrap();
    tls.server_chain.clear();
    tls.verification = None;
    tls.details = BTreeMap::from([
        ("Negotiated group ID".into(), "4588".into()),
        ("Peer handshake signature".into(), "0x0906".into()),
    ]);
    let mut missing = upstream_fixture();
    let tls = missing.tls.as_mut().unwrap();
    tls.offered_ciphers.push("X25519MLKEM768".into());
    tls.details
        .insert("Original session group".into(), "X25519MLKEM768".into());
    tls.details
        .insert("Original peer handshake signature".into(), "mldsa65".into());
    [
        with_paths(app, 1, vec![failed.clone(), hybrid.clone()]),
        with_paths(app, 2, vec![downstream, failed]),
        with_paths(app, 3, vec![classical.clone()]),
        with_paths(app, 4, vec![signature]),
        with_paths(app, 5, vec![resumed]),
        with_paths(app, 6, vec![abbreviated]),
        with_paths(app, 7, vec![conflict]),
        with_paths(app, 8, vec![imported]),
        with_paths(app, 9, vec![missing]),
        with_paths(app, 10, vec![classical, hybrid]),
    ]
}
