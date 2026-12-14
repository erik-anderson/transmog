//! Operator entry point for the runnable explicit proxy and CA generation.

mod arguments;
mod circular;
mod context;
mod help;
mod inspection;
mod interrupts;
mod mcp;
mod mcp_logging;
mod output;
mod passwords;
mod root_lifecycle;
mod roots;
mod support;
mod support_profile;
mod support_recording;

use std::{
    env,
    error::Error,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::SocketAddr,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bytes::Bytes;
use transmog_capture::{
    CaptureExporter, CaptureLimits, CapturePolicy, CaptureReader, CaptureSummary, CaptureWriter,
    JsonLinesExporter, RecoveredCapture,
};
use transmog_content::{ContentLimits, ContentPolicy};
use transmog_core::{
    HeaderField, RoutePolicy,
    intercept::{
        BodyHookError, BodyPlan, BoxBodyFuture, BoxHookFuture, BufferedBody, BufferedBodyHandler,
        ExchangeInterceptor, ExchangeMetadata, HookInitError, InterceptorChainFactory,
        InterceptorFactory, InterceptorRegistration, InterceptorRequirement,
        NoopInterceptorFactory, RequestHeadAction, RequestHeadEvent, ResponseBodyAction,
        ResponseBodyEvent, ResponseHeadAction, ResponseHeadEvent,
    },
    observe::{
        BodyObservation, BoxObserverFuture, ObservationInterest, Observer, ObserverConfig,
        ObserverDeliveryPolicy, ObserverError, ObserverEvent, ObserverHub,
    },
};
use transmog_key_protection::SystemKeyProtection;
use transmog_runtime::{
    ExchangeEvidence, ListenerConfig, ProxyComponents, ProxyConfig, ProxyServer,
    WebSocketSessionEvidence, WebSocketSessionOutcome,
};
use transmog_saz::{SazExporter, SazLimits, SazMode};
use transmog_session::{CaptureManager, CaptureStart};
use transmog_tls::{
    CachedMitmCertificateResolver, CertificateResolverError, CompositeTrustSource,
    DownstreamCertificateResolver, EndpointIdentity, PemTrustSource, ProxyCa, SystemTrustSource,
    TrustSnapshot, TrustSource,
};

fn main() {
    #[cfg(windows)]
    if let Some(code) = transmog_host_windows::recovery_command_exit_code() {
        std::process::exit(code);
    }
    let mcp_stdio = env::args().nth(1).as_deref() == Some("mcp")
        && env::args().nth(2).as_deref() == Some("serve");
    let diagnostics = mcp_stdio.then(mcp_logging::Diagnostics::new);
    let writer = diagnostics.as_ref().map_or_else(
        || tracing_subscriber::fmt::writer::BoxMakeWriter::new(std::io::stderr),
        |diagnostics| tracing_subscriber::fmt::writer::BoxMakeWriter::new(diagnostics.clone()),
    );
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "transmog=info".into()),
        )
        .with_target(false)
        .try_init()
        .ok();
    // Stdio uses blocking OS reads on Windows/macOS. Runtime Drop otherwise
    // waits forever for an open input pipe, even after protocol cancellation.
    let mut builder = if mcp_stdio {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    };
    let result = builder.enable_all().build().map(|runtime| {
        let result = runtime.block_on(run());
        if mcp_stdio {
            runtime.shutdown_timeout(std::time::Duration::from_secs(1));
        }
        result
    });
    let result = result.unwrap_or_else(|error| Err(error.into()));
    let failed = result.is_err();
    if let Err(error) = result {
        if let Some(diagnostics) = &diagnostics {
            diagnostics.error(&error);
        } else {
            eprintln!("transmog-cli: {error}");
        }
    }
    if let Some(diagnostics) = &diagnostics {
        diagnostics.finish();
    }
    if failed {
        std::process::exit(2);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<String> = env::args().skip(1).collect();
    if let Some(help) = help::requested(&arguments)? {
        println!("{help}");
        return Ok(());
    }
    match arguments.first().map(String::as_str) {
        Some("mcp") => mcp::command(&arguments[1..]).await,
        Some("profile") => support_profile::command(&arguments[1..]),
        Some("context") => context::command(&arguments[1..]),
        Some("record") => support::record(&arguments[1..]).await,
        Some("roots") => support::cleanup_roots(&arguments[1..]),
        Some("--version" | "-V") => {
            println!("transmog-cli {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("serve") => serve(&arguments[1..]).await,
        Some("ca") if arguments.get(1).map(String::as_str) == Some("generate") => {
            generate_ca(&arguments[2..])
        }
        Some("ca") if arguments.get(1).map(String::as_str) == Some("issue") => {
            issue_certificate(&arguments[2..])
        }
        Some("ca") if arguments.get(1).map(String::as_str) == Some("protect") => {
            protect_ca(&arguments[2..])
        }
        Some("capture") => capture_command(&arguments[1..]),
        _ => Err(invalid_input("unknown command; run `transmog-cli help`").into()),
    }
}

fn manual_proxy_address_instructions(endpoint: std::net::SocketAddr) -> String {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    let address = match endpoint.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), endpoint.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(Ipv6Addr::LOCALHOST.into(), endpoint.port())
        }
        _ => endpoint,
    };
    let mut instructions = format!("Set your application's HTTP and HTTPS proxy to {address}.");
    if address != endpoint {
        use std::fmt::Write as _;
        write!(
            instructions,
            "\nFrom another device, use this computer's LAN address and port {}.",
            endpoint.port(),
        )
        .expect("writing to a String succeeds");
    }
    instructions
}

fn validate_serve_options(arguments: &[String]) -> io::Result<()> {
    arguments::validate_repeatable(
        arguments,
        &[
            "--ca-cert",
            "--ca-key",
            "--upstream-ca-cert",
            "--listen",
            "--route",
            "--proof-id",
            "--capture",
        ],
        &["--capture-bodies", "--allow-remote", "--no-decrypt-https"],
        inspection::PROCESS_OPTIONS,
    )?;
    inspection::process_policy(arguments)?;
    if inspection::decrypt_https(arguments) {
        required_option(arguments, "--ca-cert")?;
        required_option(arguments, "--ca-key")?;
    } else if option(arguments, "--ca-cert").is_some() || option(arguments, "--ca-key").is_some() {
        return Err(invalid_input(
            "--no-decrypt-https cannot be combined with --ca-cert or --ca-key; opaque HTTPS uses no interception CA",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)] // One standalone proxy lifecycle and outcome report.
async fn serve(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    validate_serve_options(arguments)?;
    let decrypt_https = inspection::decrypt_https(arguments);
    let process_inspection = inspection::process_policy(arguments)?;
    let listen_addr = option(arguments, "--listen")
        .unwrap_or("127.0.0.1:0")
        .parse::<SocketAddr>()?;
    let route_policy = parse_route(option(arguments, "--route").unwrap_or("auto"))?;
    let proof_id = option(arguments, "--proof-id");
    let proof = proof_id
        .map(|id| ProofFactory::new(id.to_owned(), 16 * 1024 * 1024))
        .transpose()?;
    let capture_path = option(arguments, "--capture").map(PathBuf::from);
    let capture_bodies = arguments.iter().any(|value| value == "--capture-bodies");
    if capture_bodies && capture_path.is_none() {
        return Err(invalid_input("--capture-bodies requires --capture PATH").into());
    }
    let allow_remote_clients = arguments.iter().any(|value| value == "--allow-remote");
    let listener = ListenerConfig {
        listen_addr,
        allow_remote_clients,
    };
    listener.validate()?;
    let ca = if decrypt_https {
        Some(load_ca(
            &fs::read(required_option(arguments, "--ca-cert")?)?,
            Path::new(required_option(arguments, "--ca-key")?),
        )?)
    } else {
        None
    };
    let thumbprint = ca.as_ref().map(ProxyCa::sha256_thumbprint).transpose()?;
    let trust = load_upstream_trust(arguments)?;
    let interceptor: Arc<dyn InterceptorFactory> = proof.map_or_else(
        || Arc::new(NoopInterceptorFactory) as Arc<dyn InterceptorFactory>,
        |proof| Arc::new(proof),
    );
    let config = ProxyConfig {
        listener,
        decrypt_https,
        process_inspection,
        route_policy,
        limits: transmog_runtime::RuntimeLimits {
            max_request_body_bytes: usize::MAX,
            ..transmog_runtime::RuntimeLimits::default()
        },
        ..ProxyConfig::default()
    };
    let (components, prepared_capture) = build_components(
        &config,
        ca,
        interceptor,
        proof_id.is_some(),
        capture_path.as_deref(),
        capture_bodies,
    )?;
    inspection::print_policy(&config.process_inspection, decrypt_https);
    let mut interrupts = interrupts::register()?;
    let proxy = ProxyServer::bind_with_components(config, trust, components).await?;
    let actual_addr = proxy.local_addr()?;
    let capture = if let Some(PreparedLiveCapture { manager, request }) = prepared_capture {
        // The observer is wired up, but no traffic is served until the writer is ready.
        manager.start(request).await?;
        Some(manager)
    } else {
        None
    };
    let mut evidence = proxy.subscribe_evidence();
    let mut websocket_evidence = proxy.subscribe_websocket_evidence();
    tokio::spawn(async move {
        while let Ok(event) = evidence.recv().await {
            print_evidence(&event);
            tracing::info!(
                session_id = %event.session_id.0,
                ingress = ?event.ingress_version,
                egress = ?event.egress_version,
                trust_generation = event.trust_generation,
                "intercepted exchange completed"
            );
        }
    });
    tokio::spawn(async move {
        while let Ok(event) = websocket_evidence.recv().await {
            print_websocket_evidence(&event);
        }
    });

    println!("LISTEN_ADDR={actual_addr}");
    eprintln!("{}", manual_proxy_address_instructions(actual_addr));
    if let Some(thumbprint) = thumbprint {
        println!("CA_SHA256={thumbprint}");
    }
    println!("ROUTE_POLICY={route_policy:?}");
    println!("Press Ctrl+C to stop the proxy and save any active capture.");
    let result = proxy
        .serve(async {
            if let Err(error) = interrupts::wait(&mut interrupts).await {
                tracing::error!(%error, "failed to wait for Ctrl+C");
            }
        })
        .await;
    if result.is_ok()
        && let Some(capture) = capture
    {
        seal_live_capture(&capture).await?;
    }
    result?;
    Ok(())
}

fn load_upstream_trust(arguments: &[String]) -> Result<Arc<TrustSnapshot>, Box<dyn Error>> {
    let Some(path) = option(arguments, "--upstream-ca-cert") else {
        return Ok(Arc::new(TrustSnapshot::load(&SystemTrustSource, 1)?));
    };
    let additional = Arc::new(PemTrustSource::from_pem(
        &fs::read(path)?,
        format!("operator PEM bundle {path}"),
    )?) as Arc<dyn TrustSource>;
    let sources = vec![
        Arc::new(SystemTrustSource) as Arc<dyn TrustSource>,
        additional,
    ];
    let composite = CompositeTrustSource::new("operating system plus operator PEM bundle", sources);
    Ok(Arc::new(TrustSnapshot::load(&composite, 1)?))
}

fn build_components(
    config: &ProxyConfig,
    ca: Option<ProxyCa>,
    interceptor: Arc<dyn InterceptorFactory>,
    enable_content_processing: bool,
    capture_path: Option<&Path>,
    capture_bodies: bool,
) -> Result<(ProxyComponents, Option<PreparedLiveCapture>), Box<dyn Error>> {
    let hooks = InterceptorChainFactory::new(
        vec![InterceptorRegistration::new(
            "application",
            interceptor,
            InterceptorRequirement::Required,
        )],
        config.limits.hooks,
    );
    let certificates: Arc<dyn DownstreamCertificateResolver> = if let Some(ca) = ca {
        Arc::new(CachedMitmCertificateResolver::new(
            ca,
            config.limits.leaf_cache_capacity,
            config.limits.leaf_validity_days,
        )?)
    } else {
        Arc::new(NoInterceptionCertificates)
    };
    let mut components = ProxyComponents::new(hooks, certificates);
    if enable_content_processing {
        components = components.with_content_policy(ContentPolicy::preserve_original_output(
            ContentLimits::default(),
        ));
    }
    let capture = if let Some(path) = capture_path {
        let mut policy = CapturePolicy::default();
        policy.retain_body_samples = capture_bodies;
        let capture = prepare_live_capture(path, policy, config)?;
        let observer = Arc::new(FileCaptureObserver {
            state: capture.manager.clone(),
        });
        components = components.with_observers(ObserverHub::new(vec![(
            observer,
            ObserverConfig {
                // Recording is flow control: a full bounded queue slows the
                // producer until the writer can retain the next event.
                delivery: ObserverDeliveryPolicy::WaitForCapacity,
                callback_timeout: None,
                interest: ObservationInterest {
                    lifecycle: true,
                    sensitive_headers: false,
                    request_body: if capture_bodies {
                        BodyObservation::Full
                    } else {
                        BodyObservation::MetadataOnly
                    },
                    response_body: if capture_bodies {
                        BodyObservation::Full
                    } else {
                        BodyObservation::MetadataOnly
                    },
                },
                ..ObserverConfig::default()
            },
        )]));
        Some(capture)
    } else {
        None
    };
    Ok((components, capture))
}

/// Opaque HTTPS never creates or loads interception certificate material.
struct NoInterceptionCertificates;

impl DownstreamCertificateResolver for NoInterceptionCertificates {
    fn resolve(
        &self,
        _identity: &EndpointIdentity,
        _now: std::time::SystemTime,
    ) -> Result<transmog_tls::IssuedLeaf, CertificateResolverError> {
        Err(CertificateResolverError::Provider(
            "HTTPS decryption is disabled for this run".into(),
        ))
    }
}

struct PreparedLiveCapture {
    manager: CaptureManager,
    request: CaptureStart,
}

struct FileCaptureObserver {
    state: CaptureManager,
}
impl Observer for FileCaptureObserver {
    fn on_event(&self, event: ObserverEvent) -> BoxObserverFuture<'_> {
        Box::pin(async move {
            self.state.record(event).await;
            if let transmog_session::CaptureStatus::Failed(failure) = self.state.status() {
                return Err(ObserverError::new(failure.message));
            }
            Ok(())
        })
    }
}
fn prepare_live_capture(
    path: &Path,
    policy: CapturePolicy,
    config: &ProxyConfig,
) -> Result<PreparedLiveCapture, Box<dyn Error>> {
    Ok(PreparedLiveCapture {
        manager: CaptureManager::new(NonZeroUsize::new(2048).unwrap())?,
        request: CaptureStart {
            path: path.to_owned(),
            policy,
            limits: CaptureLimits::default(),
            encoding: transmog_capture::CaptureEncoding::default(),
            metadata: Some(serde_json::json!({
                "application": "Transmog CLI",
                "version": env!("CARGO_PKG_VERSION"),
                "httpsDecryption": config.decrypt_https,
                "processInspection": config.process_inspection,
            })),
        },
    })
}
async fn seal_live_capture(state: &CaptureManager) -> Result<(), Box<dyn Error>> {
    state.stop().await?;
    state.shutdown().await;
    Ok(())
}

fn capture_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    match arguments.first().map(String::as_str) {
        Some("inspect") => capture_inspect(&arguments[1..]),
        Some("validate") => capture_validate(&arguments[1..]),
        Some("seal") => capture_seal(&arguments[1..]),
        Some("export") => capture_export(&arguments[1..]),
        _ => {
            Err(invalid_input("capture command must be inspect, validate, seal, or export").into())
        }
    }
}

fn recover_file(arguments: &[String]) -> Result<RecoveredCapture, Box<dyn Error>> {
    Ok(with_capture_password(arguments, |file, password| {
        transmog_capture::recover_with_password(file, CaptureLimits::default(), password)
    })?
    .0)
}

fn with_capture_password<T>(
    arguments: &[String],
    mut read: impl FnMut(
        File,
        Option<&transmog_capture::CapturePassword>,
    ) -> Result<T, transmog_capture::CaptureError>,
) -> Result<(T, Option<transmog_capture::CapturePassword>), Box<dyn Error>> {
    let path = required_option(arguments, "--input")?;
    let password_path = if option(arguments, "--source-password-file").is_some() {
        option(arguments, "--source-password-file")
    } else if !arguments.iter().any(|arg| arg == "--encrypt") {
        option(arguments, "--password-file")
    } else {
        None
    };
    let mut password = password_path.map(passwords::read_file).transpose()?;
    loop {
        let file = File::open(path)?;
        match read(file, password.as_ref()) {
            Ok(capture) => return Ok((capture, password)),
            Err(transmog_capture::CaptureError::PasswordRequired) => {
                password = Some(passwords::prompt(false)?);
            }
            Err(transmog_capture::CaptureError::InvalidPassword) if password_path.is_none() => {
                eprintln!("The capture password was not accepted.");
                password = Some(passwords::prompt(false)?);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn scan_capture(
    input: impl Read + std::io::Seek,
    password: Option<&transmog_capture::CapturePassword>,
    count_exchanges: bool,
) -> Result<(CaptureSummary, u64), transmog_capture::CaptureError> {
    let mut reader = CaptureReader::with_password(input, CaptureLimits::default(), password)?;
    Ok((reader.scan(count_exchanges)?, reader.valid_bytes()))
}

fn capture_inspect(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    arguments::validate(
        arguments,
        &["--input", "--password-file", "--source-password-file"],
        &[],
    )?;
    let ((summary, valid_bytes), _) = with_capture_password(arguments, |file, password| {
        scan_capture(file, password, true)
    })?;
    println!(
        "FORMAT_REVISION={}",
        transmog_capture::CAPTURE_FORMAT_REVISION
    );
    println!("RECORDS={}", summary.records);
    println!("EXCHANGES={}", summary.exchanges);
    println!("LOSS_MARKERS={}", summary.loss_markers);
    println!("RETAINED_BODY_BYTES={}", summary.retained_body_bytes);
    println!("SEALED={}", summary.sealed);
    println!("TRUNCATED_TAIL={}", summary.truncated_tail);
    println!("VALID_BYTES={valid_bytes}");
    Ok(())
}

fn capture_validate(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    arguments::validate(
        arguments,
        &["--input", "--password-file", "--source-password-file"],
        &[],
    )?;
    let ((summary, _), _) = with_capture_password(arguments, |file, password| {
        scan_capture(file, password, false)
    })?;
    if summary.truncated_tail {
        return Err(
            invalid_input("capture has a truncated tail; seal a recovered copy first").into(),
        );
    }
    if !summary.sealed {
        return Err(invalid_input("capture is not sealed").into());
    }
    println!("VALID=true");
    println!("RECORDS={}", summary.records);
    Ok(())
}

fn capture_seal(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    arguments::validate(
        arguments,
        &[
            "--input",
            "--output",
            "--password-file",
            "--source-password-file",
        ],
        &[],
    )?;
    let (mut reader, password) = with_capture_password(arguments, |file, password| {
        CaptureReader::with_password(file, CaptureLimits::default(), password)
    })?;
    if reader.sealed() {
        // A final footer alone says nothing about unread body integrity.
        // Preserve the corruption diagnostic for damaged sealed inputs.
        reader.scan(false)?;
        return Err(invalid_input("capture is already sealed").into());
    }
    // Batch recovery may supply a password file for a mix of protected and plain inputs.
    let password = password.filter(|_| reader.encrypted());
    let output = PathBuf::from(required_option(arguments, "--output")?);
    output::write_new(&output, |file| {
        Ok(write_sealed_capture(
            file,
            &mut reader,
            &transmog_capture::CaptureEncoding { password },
        )?)
    })?;
    println!("CAPTURE={}", output.display());
    println!("RECOVERED_TAIL={}", reader.truncated_tail());
    Ok(())
}

fn write_sealed_capture<W: Write>(
    output: W,
    reader: &mut CaptureReader<impl Read + std::io::Seek>,
    encoding: &transmog_capture::CaptureEncoding,
) -> Result<(), transmog_capture::CaptureError> {
    let mut writer = CaptureWriter::with_encoding(output, CaptureLimits::default(), encoding)?;
    for record in reader.records() {
        let record = record?;
        if !matches!(
            record.kind,
            transmog_capture::CaptureRecordKind::Seal { .. }
        ) {
            writer.append(&record)?;
        }
    }
    writer.seal()
}

fn capture_export(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    arguments::validate(
        arguments,
        &[
            "--input",
            "--output",
            "--format",
            "--password-file",
            "--source-password-file",
        ],
        &["--encrypt"],
    )?;
    let format = option(arguments, "--format").unwrap_or("jsonl");
    if !["jsonl", "saz", "saz-extended"].contains(&format) {
        return Err(invalid_input("--format must be jsonl, saz, or saz-extended").into());
    }
    if arguments.iter().any(|argument| argument == "--encrypt") && format == "jsonl" {
        return Err(invalid_input("JSONL does not support password encryption; choose SAZ").into());
    }
    let output = option(arguments, "--output").unwrap_or("-");
    if format != "jsonl" && output == "-" {
        return Err(invalid_input("SAZ output must be a seekable file, not stdout").into());
    }
    let password = passwords::output(arguments)?;
    let (report, sealed, truncated) = match format {
        "jsonl" => {
            let (mut reader, _) = with_capture_password(arguments, |file, password| {
                if output == "-" {
                    // A pipe cannot discard an already published prefix on late corruption.
                    CaptureReader::open_verified(file, CaptureLimits::default(), password)
                } else {
                    CaptureReader::with_password(file, CaptureLimits::default(), password)
                }
            })?;
            let report = if output == "-" {
                JsonLinesExporter::new(io::stdout().lock()).export_records(reader.records())?
            } else {
                output::write_new(Path::new(output), |file| {
                    Ok(JsonLinesExporter::new(file).export_records(reader.records())?)
                })?
            };
            (report, reader.sealed(), reader.truncated_tail())
        }
        "saz" | "saz-extended" => {
            let capture = recover_file(arguments)?;
            let mode = if format == "saz" {
                SazMode::Strict
            } else {
                SazMode::Extended
            };
            let report = output::write_new(Path::new(output), |file| {
                let mut exporter = SazExporter::new(file, mode, SazLimits::default())?;
                if let Some(password) = password {
                    exporter = exporter.encrypted(password)?;
                }
                let report = exporter.export(&capture)?;
                let detail = exporter
                    .report()
                    .ok_or_else(|| io::Error::other("SAZ export report is unavailable"))?;
                if detail.placeholder_sessions > 0 {
                    eprintln!(
                        "PLACEHOLDER_SESSIONS={}. Uncaptured HTTP headers use labeled SAZ placeholders, not server responses",
                        detail.placeholder_sessions
                    );
                }
                if detail.connection_sessions > 0 {
                    eprintln!(
                        "CONNECTION_CONTEXT_SESSIONS={}. Additional CONNECT rows are Transmog summaries of recorded connection evidence",
                        detail.connection_sessions
                    );
                }
                if detail.incomplete_bodies > 0 {
                    eprintln!(
                        "INCOMPLETE_BODIES={}. The SAZ contains retained body prefixes; missing bytes cannot be recovered",
                        detail.incomplete_bodies
                    );
                }
                Ok(report)
            })?;
            (report, capture.sealed, capture.truncated_tail)
        }
        _ => return Err(invalid_input("--format must be jsonl, saz, or saz-extended").into()),
    };
    eprintln!("EXPORTED_RECORDS={}", report.records);
    eprintln!("EXPORTED_BYTES={}", report.bytes);
    eprintln!("SOURCE_SEALED={sealed}");
    eprintln!("SOURCE_TRUNCATED_TAIL={truncated}");
    Ok(())
}

fn print_evidence(event: &ExchangeEvidence) {
    let h3_alpn = event
        .h3
        .as_ref()
        .map_or("-", |telemetry| telemetry.alpn.as_str());
    let ingress_alpn = protocol_alpn(event.ingress_version);
    let egress_alpn = event.h3.as_ref().map_or_else(
        || protocol_alpn(event.egress_version),
        |telemetry| telemetry.alpn.as_str(),
    );
    let adapter = if event.h3.is_some() {
        "quiche"
    } else {
        "hyper"
    };
    let upstream_peer = event.h3.as_ref().map_or_else(
        || "-".to_owned(),
        |telemetry| telemetry.peer_addr.to_string(),
    );
    let peer_chain_sha256 = event.h3.as_ref().map_or_else(
        || "-".to_owned(),
        |telemetry| telemetry.peer_chain_sha256.join(","),
    );
    let upstream_verification = if event.target_scheme == "https" {
        "verified"
    } else {
        "not-applicable"
    };
    let route_attempts = event
        .route_attempts
        .iter()
        .map(|attempt| format!("{:?}:{}", attempt.protocol, attempt.outcome))
        .collect::<Vec<_>>()
        .join(",");
    let fallback_count = event.route_attempts.len().saturating_sub(1);
    println!(
        "EVIDENCE session_id={} connection_id={} stream_id={} scheme={} host={} path={} ingress={:?} ingress_alpn={} egress={:?} egress_alpn={} adapter={} upstream_verification={} request_breakpoint={} response_breakpoint={} request_event_id={}:request response_event_id={}:response trust_generation={} h3_alpn={} h3_peer={} peer_chain_sha256={} route_attempts={} fallback_count={}",
        event.session_id.0,
        event.downstream_connection_id.0,
        event.stream_id.0,
        event.target_scheme,
        event.target_host,
        event.target_path,
        event.ingress_version,
        ingress_alpn,
        event.egress_version,
        egress_alpn,
        adapter,
        upstream_verification,
        event.request_breakpoint_fired,
        event.response_breakpoint_fired,
        event.session_id.0,
        event.session_id.0,
        event.trust_generation,
        h3_alpn,
        upstream_peer,
        peer_chain_sha256,
        route_attempts,
        fallback_count,
    );
}

fn print_websocket_evidence(event: &WebSocketSessionEvidence) {
    match &event.outcome {
        WebSocketSessionOutcome::Completed(report) => println!(
            "WS_EVIDENCE session_id={} target={} outcome=completed client_bytes={} server_bytes={} clean_close={} messages={} controls={} effects={}",
            event.session_id.0,
            event.target,
            report.client_to_server_wire_bytes,
            report.server_to_client_wire_bytes,
            report.clean_close,
            report.messages,
            report.control_frames,
            report.effects.len(),
        ),
        WebSocketSessionOutcome::Failed(_) => println!(
            "WS_EVIDENCE session_id={} target={} outcome=failed",
            event.session_id.0, event.target,
        ),
    }
}

fn protocol_alpn(version: transmog_core::HttpLegVersion) -> &'static str {
    match version {
        transmog_core::HttpLegVersion::Http1 => "http/1.1",
        transmog_core::HttpLegVersion::Http2 => "h2",
        transmog_core::HttpLegVersion::Http3 => "h3",
    }
}

fn generate_ca(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    arguments::validate(arguments, &["--cert", "--key", "--name"], &[])?;
    let certificate_path = PathBuf::from(required_option(arguments, "--cert")?);
    let key_path = PathBuf::from(required_option(arguments, "--key")?);
    let common_name = option(arguments, "--name").unwrap_or("Transmog local interception CA");
    if certificate_path.exists() || key_path.exists() {
        return Err(invalid_input("refusing to overwrite an existing certificate or key").into());
    }
    let ca = ProxyCa::generate(common_name, 365)?;
    let key = zeroize::Zeroizing::new(ca.private_key_pem_pkcs8()?);
    transmog_key_protection::write_new(&key_path, &key, &SystemKeyProtection)?;
    if let Err(error) = write_new(&certificate_path, &ca.certificate_pem()?) {
        let _ = transmog_key_protection::remove(&key_path, &SystemKeyProtection);
        return Err(error.into());
    }
    println!("CA_CERT={}", certificate_path.display());
    println!("CA_KEY={}", key_path.display());
    println!("CA_SHA256={}", ca.sha256_thumbprint()?);
    eprintln!(
        "The private key is protected for this OS user. Install only the public certificate."
    );
    Ok(())
}

fn load_ca(certificate: &[u8], key_path: &Path) -> Result<ProxyCa, Box<dyn Error>> {
    let key = transmog_key_protection::read(key_path, &SystemKeyProtection)?;
    let ca = ProxyCa::from_pem(certificate, &key)?;
    transmog_key_protection::protect_existing(key_path, &SystemKeyProtection)?;
    Ok(ca)
}

fn protect_ca(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    arguments::validate(arguments, &["--ca-cert", "--ca-key"], &[])?;
    let certificate = required_option(arguments, "--ca-cert")?;
    let key = required_option(arguments, "--ca-key")?;
    let ca = load_ca(&fs::read(certificate)?, Path::new(key))?;
    println!("CA_SHA256={}", ca.sha256_thumbprint()?);
    println!("The interception CA private key is protected for this OS user.");
    Ok(())
}

fn issue_certificate(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    arguments::validate(
        arguments,
        &[
            "--ca-cert",
            "--ca-key",
            "--identity",
            "--cert",
            "--key",
            "--days",
        ],
        &[],
    )?;
    let ca_certificate_path = required_option(arguments, "--ca-cert")?;
    let ca_key_path = required_option(arguments, "--ca-key")?;
    let identity = EndpointIdentity::parse(required_option(arguments, "--identity")?)?;
    let certificate_path = PathBuf::from(required_option(arguments, "--cert")?);
    let key_path = PathBuf::from(required_option(arguments, "--key")?);
    let validity_days = option(arguments, "--days").unwrap_or("7").parse::<u32>()?;
    let ca = load_ca(&fs::read(ca_certificate_path)?, Path::new(ca_key_path))?;
    let leaf = ca.issue(identity, validity_days)?;
    write_new(&key_path, &leaf.private_key.private_key_to_pem_pkcs8()?)?;
    if let Err(error) = write_new(&certificate_path, &leaf.certificate.to_pem()?) {
        let _ = fs::remove_file(&key_path);
        return Err(error.into());
    }
    println!("LEAF_CERT={}", certificate_path.display());
    println!("LEAF_KEY={}", key_path.display());
    println!("LEAF_IDENTITY={}", leaf.identity.as_text());
    Ok(())
}

fn write_new(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

fn option<'a>(arguments: &'a [String], name: &str) -> Option<&'a str> {
    arguments::options(arguments)
        .find(|(option, _)| *option == name)
        .and_then(|(_, value)| value)
        .filter(|value| !value.is_empty() && !value.starts_with("--"))
}

fn required_option<'a>(arguments: &'a [String], name: &str) -> io::Result<&'a str> {
    option(arguments, name).ok_or_else(|| invalid_input(format!("missing required {name}")))
}

fn parse_route(value: &str) -> io::Result<RoutePolicy> {
    match value.to_ascii_lowercase().as_str() {
        "auto" => Ok(RoutePolicy::Auto),
        "h1" | "http1" => Ok(RoutePolicy::Http1Only),
        "h2" | "http2" => Ok(RoutePolicy::Http2Only),
        "h3" | "http3" => Ok(RoutePolicy::Http3Only),
        _ => Err(invalid_input("--route must be auto, h1, h2, or h3")),
    }
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

struct ProofFactory {
    id: Arc<str>,
    request_marker: HeaderField,
    response_marker: HeaderField,
    max_body_bytes: usize,
}

impl ProofFactory {
    fn new(id: String, max_body_bytes: usize) -> io::Result<Self> {
        let invalid = |_| {
            invalid_input("--proof-id must be a valid HTTP header value without control characters")
        };
        let request_marker =
            HeaderField::try_new("x-intercept-test", id.as_bytes()).map_err(invalid)?;
        let response_marker =
            HeaderField::try_new("x-intercepted-by", id.as_bytes()).map_err(invalid)?;
        Ok(Self {
            id: id.into(),
            request_marker,
            response_marker,
            max_body_bytes,
        })
    }
}

impl InterceptorFactory for ProofFactory {
    fn create(
        &self,
        _metadata: &ExchangeMetadata,
    ) -> Result<Arc<dyn ExchangeInterceptor>, HookInitError> {
        Ok(Arc::new(ProofInterceptor {
            id: Arc::clone(&self.id),
            request_marker: self.request_marker.clone(),
            response_marker: self.response_marker.clone(),
            max_body_bytes: self.max_body_bytes,
            html: AtomicBool::new(false),
        }))
    }
}

struct ProofInterceptor {
    id: Arc<str>,
    request_marker: HeaderField,
    response_marker: HeaderField,
    max_body_bytes: usize,
    html: AtomicBool,
}

impl ExchangeInterceptor for ProofInterceptor {
    fn on_request_head(&self, event: RequestHeadEvent) -> BoxHookFuture<'_, RequestHeadAction> {
        Box::pin(async move {
            let mut head = event.head;
            head.headers.replace_all(self.request_marker.clone());
            head.headers.replace_all(
                HeaderField::try_new("accept-encoding", "identity")
                    .expect("static identity header is valid"),
            );
            RequestHeadAction::Replace(head)
        })
    }

    fn on_response_head(&self, event: ResponseHeadEvent) -> BoxHookFuture<'_, ResponseHeadAction> {
        Box::pin(async move {
            let mut head = event.head;
            let is_html = head.headers.values("content-type").any(|value| {
                std::str::from_utf8(value)
                    .is_ok_and(|value| value.to_ascii_lowercase().contains("text/html"))
            });
            self.html.store(is_html, Ordering::Release);
            if !is_html {
                return ResponseHeadAction::Continue;
            }
            head.headers.replace_all(self.response_marker.clone());
            ResponseHeadAction::Replace(head)
        })
    }

    fn on_response_body(&self, _event: ResponseBodyEvent) -> BoxHookFuture<'_, ResponseBodyAction> {
        let action = if self.html.load(Ordering::Acquire) {
            let marker = format!(
                "<meta name=\"intercept-proxy-proof\" content=\"{}\">",
                escape_html_attribute(&self.id)
            )
            .into_bytes();
            ResponseBodyAction::decoded(BodyPlan::Buffer {
                limit: NonZeroUsize::new(self.max_body_bytes).expect("proof body bound is nonzero"),
                handler: Box::new(HtmlProofEditor {
                    max_output_body_bytes: self.max_body_bytes.saturating_add(marker.len()),
                    marker,
                }),
            })
        } else {
            ResponseBodyAction::pass_through()
        };
        Box::pin(async move { action })
    }
}

fn escape_html_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&#39;")
}

struct HtmlProofEditor {
    marker: Vec<u8>,
    max_output_body_bytes: usize,
}

impl BufferedBodyHandler for HtmlProofEditor {
    fn on_body(
        &mut self,
        body: BufferedBody,
    ) -> BoxBodyFuture<'_, Result<BufferedBody, BodyHookError>> {
        Box::pin(async move {
            let trailers = body.trailers().cloned();
            let mut bytes = body.data().to_vec();
            let position = find_ascii_case_insensitive(&bytes, b"</head>")
                .or_else(|| find_ascii_case_insensitive(&bytes, b"<body"))
                .unwrap_or(0);
            bytes.splice(position..position, self.marker.iter().copied());
            BufferedBody::try_new(self.max_output_body_bytes, Bytes::from(bytes), trailers)
                .map_err(BodyHookError::from)
        })
    }
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_client_address_preserves_the_port_and_replaces_only_wildcards() {
        for (bound, client, wildcard) in [
            ("0.0.0.0:49157", "127.0.0.1:49157", true),
            ("[::]:8888", "[::1]:8888", true),
            ("127.0.0.1:8080", "127.0.0.1:8080", false),
            ("192.0.2.1:8080", "192.0.2.1:8080", false),
            ("[2001:db8::1]:8080", "[2001:db8::1]:8080", false),
        ] {
            let instructions = manual_proxy_address_instructions(bound.parse().unwrap());
            assert!(instructions.starts_with(&format!(
                "Set your application's HTTP and HTTPS proxy to {client}."
            )));
            assert_eq!(instructions.contains("LAN address"), wildcard);
        }
    }

    #[test]
    fn standalone_serve_accepts_repeatable_names_and_requires_ca_only_when_decrypting() {
        for arguments in [
            vec!["--no-decrypt-https"],
            vec![
                "--no-decrypt-https",
                "--process",
                "browser",
                "--process",
                "worker",
            ],
            vec![
                "--no-decrypt-https",
                "--exclude-process",
                "browser",
                "--exclude-process",
                "worker",
            ],
            vec!["--ca-cert", "existing.pem", "--ca-key", "existing.key"],
        ] {
            let arguments = arguments.into_iter().map(str::to_owned).collect::<Vec<_>>();
            #[cfg(any(windows, target_os = "linux"))]
            assert!(validate_serve_options(&arguments).is_ok(), "{arguments:?}");
            #[cfg(not(any(windows, target_os = "linux")))]
            assert_eq!(
                validate_serve_options(&arguments).is_err(),
                arguments
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "--process" | "--exclude-process"))
            );
        }
        for arguments in [
            vec![],
            vec!["--ca-cert", "existing.pem"],
            vec!["--no-decrypt-https", "--ca-cert", "existing.pem"],
            vec!["--no-decrypt-https", "--ca-key", "existing.key"],
        ] {
            assert!(
                validate_serve_options(
                    &arguments.into_iter().map(str::to_owned).collect::<Vec<_>>()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn proof_values_are_validated_before_files_or_traffic_and_html_is_escaped() {
        for value in ["bad\r\nvalue", "bad\0value"] {
            assert!(ProofFactory::new(value.into(), 1024).is_err());
        }
        assert!(ProofFactory::new("test-id".into(), 1024).is_ok());
        assert_eq!(escape_html_attribute("\"<&>'"), "&quot;&lt;&amp;&gt;&#39;");
    }

    #[test]
    fn streamed_summary_matches_recovery_and_checks_body_corruption() {
        use transmog_capture::{CaptureRecord, CaptureRecordKind};
        use transmog_core::observe::ExchangeBoundary;
        let mut writer = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
        for index in 0..16 {
            writer
                .append(&CaptureRecord {
                    exchange_id: 7,
                    sequence: index + 1,
                    kind: CaptureRecordKind::BodySegment {
                        boundary: ExchangeBoundary::ClientResponse,
                        byte_count: 256 * 1024,
                        bytes: Some(vec![123; 256 * 1024]),
                        truncated: false,
                    },
                })
                .unwrap();
        }
        writer
            .append(&transmog_capture::loss_record(8, 1, 1, "fixture"))
            .unwrap();
        writer.seal().unwrap();
        let bytes = writer.into_inner().unwrap();
        let recovered = transmog_capture::recover(
            std::io::Cursor::new(bytes.as_slice()),
            CaptureLimits::default(),
        )
        .unwrap();
        let (summary, valid_bytes) =
            scan_capture(std::io::Cursor::new(bytes.as_slice()), None, true).unwrap();
        assert_eq!(summary, recovered.summary());
        assert_eq!(valid_bytes, bytes.len() as u64);

        let mut reader = CaptureReader::new(
            std::io::Cursor::new(bytes.as_slice()),
            CaptureLimits::default(),
        )
        .unwrap();
        let frame = reader.read_next().unwrap().unwrap();
        let mut damaged = bytes;
        damaged[usize::try_from(frame.offset + frame.frame_bytes - 1).unwrap()] ^= 1;
        assert!(scan_capture(std::io::Cursor::new(damaged.as_slice()), None, false).is_err());
        assert!(
            CaptureReader::open_verified(
                std::io::Cursor::new(&damaged),
                CaptureLimits::default(),
                None
            )
            .is_err()
        );

        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("damaged.tmcap");
        let destination = root.path().join("output");
        std::fs::write(&source, damaged).unwrap();
        let args = [
            "--input".into(),
            source.to_string_lossy().into_owned(),
            "--output".into(),
            destination.to_string_lossy().into_owned(),
        ];
        let error = capture_seal(&args).unwrap_err();
        assert!(error.is::<transmog_capture::CaptureError>());
        assert!(capture_export(&args).is_err());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn saz_missing_heads_exports_a_labeled_placeholder_in_both_modes() {
        use transmog_capture::{CaptureRecord, CaptureRecordKind};
        use transmog_core::observe::ExchangeBoundary;
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.tmcap");
        let mut writer =
            CaptureWriter::new(File::create(&source).unwrap(), CaptureLimits::default()).unwrap();
        writer
            .append(&CaptureRecord {
                exchange_id: 1,
                sequence: 1,
                kind: CaptureRecordKind::RequestHead {
                    boundary: ExchangeBoundary::ClientRequest,
                    method: "GET".into(),
                    target: "http://example.test/".into(),
                    headers: vec![],
                },
            })
            .unwrap();
        writer.seal().unwrap();
        drop(writer);
        for format in ["saz", "saz-extended"] {
            let output = directory.path().join(format!("{format}.saz"));
            let arguments = vec![
                "--input".into(),
                source.to_string_lossy().into_owned(),
                "--format".into(),
                format.into(),
                "--output".into(),
                output.to_string_lossy().into_owned(),
            ];
            capture_export(&arguments).unwrap();
            let mut archive = transmog_saz::SazArchive::open(
                std::io::Cursor::new(std::fs::read(output).unwrap()),
                transmog_saz::SazImportLimits::default(),
            )
            .unwrap();
            let index = archive.index(|_, _| {}, || false).unwrap();
            assert_eq!(index.sessions.len(), 1);
            assert_eq!(
                index.sessions[0].response.as_ref().unwrap().start_line,
                "HTTP/1.1 599 Transmog response not captured"
            );
            assert!(
                index.sessions[0].metadata.flags["ui-comments"]
                    .contains("response headers were not captured")
            );
        }
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 3);
    }

    #[test]
    fn export_rejects_invalid_formats_and_encryption_before_prompting_or_reading() {
        let arguments = ["--input", "missing.tmcap", "--encrypt"].map(str::to_owned);
        assert!(
            capture_export(&arguments)
                .unwrap_err()
                .to_string()
                .contains("JSONL")
        );
        let arguments = ["--input", "missing.tmcap", "--format", "unknown"].map(str::to_owned);
        assert!(
            capture_export(&arguments)
                .unwrap_err()
                .to_string()
                .contains("--format")
        );
    }

    #[test]
    fn required_values_cannot_consume_another_option() {
        let arguments = vec!["--input".into(), "--output".into(), "copy.tmcap".into()];
        assert!(required_option(&arguments, "--input").is_err());
    }

    #[test]
    fn capture_options_are_validated_before_opening_files() {
        let arguments = vec![
            "--input".into(),
            "missing.tmcap".into(),
            "--encrypton".into(),
        ];
        let error = capture_export(&arguments).unwrap_err().to_string();
        assert!(error.contains("--encrypton"), "unexpected error: {error}");
    }

    #[test]
    fn html_proof_prefers_head_but_supports_minimal_html() {
        let marker = b"<meta name=proof>";
        for (input, expected) in [
            (b"<html><head></head><body>x</body></html>".as_slice(), 12),
            (b"<html><body>x</body></html>".as_slice(), 6),
            (b"plain html".as_slice(), 0),
        ] {
            let position = find_ascii_case_insensitive(input, b"</head>")
                .or_else(|| find_ascii_case_insensitive(input, b"<body"))
                .unwrap_or(0);
            let mut output = input.to_vec();
            output.splice(position..position, marker.iter().copied());
            assert_eq!(&output[position..position + marker.len()], marker);
            assert_eq!(position, expected);
        }
    }

    #[test]
    fn capture_seal_preserves_encryption_with_a_shared_password_file() {
        let root = tempfile::tempdir().unwrap();
        let password = root.path().join("password");
        std::fs::write(&password, "fixture password\n").unwrap();
        let limits = CaptureLimits::default();
        let record = transmog_capture::loss_record(7, 2, 1, "test-gap");
        for encrypted in [false, true] {
            let source = root.path().join(format!("source-{encrypted}.tmcap"));
            let output = root.path().join(format!("output-{encrypted}.tmcap"));
            let encoding = transmog_capture::CaptureEncoding {
                password: encrypted
                    .then(|| passwords::read_file(password.to_str().unwrap()).unwrap()),
            };
            let mut writer = CaptureWriter::with_encoding(Vec::new(), limits, &encoding).unwrap();
            writer.append(&record).unwrap();
            let original = writer.into_inner().unwrap();
            std::fs::write(&source, &original).unwrap();
            capture_seal(&[
                "--input".into(),
                source.to_string_lossy().into_owned(),
                "--output".into(),
                output.to_string_lossy().into_owned(),
                "--source-password-file".into(),
                password.to_string_lossy().into_owned(),
            ])
            .unwrap();
            assert_eq!(std::fs::read(&source).unwrap(), original);
            if encrypted {
                assert!(matches!(
                    CaptureReader::new(File::open(&output).unwrap(), limits),
                    Err(transmog_capture::CaptureError::PasswordRequired)
                ));
            }
            let mut reader = CaptureReader::with_password(
                File::open(&output).unwrap(),
                limits,
                encoding.password.as_ref(),
            )
            .unwrap();
            assert!(reader.sealed());
            assert_eq!(reader.records().next().unwrap().unwrap(), record);
        }
    }

    #[test]
    fn recovered_native_capture_can_be_resealed_without_mutating_records() {
        let source_record = transmog_capture::loss_record(7, 2, 1, "test-gap");
        let mut source = CaptureWriter::new(Vec::new(), CaptureLimits::default()).unwrap();
        source.append(&source_record).unwrap();
        let mut reader = CaptureReader::new(
            std::io::Cursor::new(source.into_inner().unwrap()),
            CaptureLimits::default(),
        )
        .unwrap();
        assert!(!reader.sealed());

        let mut output = Vec::new();
        write_sealed_capture(
            &mut output,
            &mut reader,
            &transmog_capture::CaptureEncoding::default(),
        )
        .unwrap();
        let sealed =
            transmog_capture::recover(std::io::Cursor::new(&output[..]), CaptureLimits::default())
                .unwrap();
        assert!(sealed.sealed);
        assert_eq!(sealed.records.first(), Some(&source_record));
    }
}
