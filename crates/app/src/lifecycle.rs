use std::{
    fs::OpenOptions,
    io::Write,
    net::SocketAddr,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use transmog_content::{ContentLimits, ContentPolicy};
use transmog_core::{RoutePolicy, intercept::InterceptorChainFactory};
use transmog_key_protection::SystemKeyProtection;
use transmog_runtime::{
    AtomicRuntimeIdGenerator, ListenerConfig, ProxyComponents, ProxyConfig, ProxyServer,
    SystemRuntimeClock,
};
use transmog_session::{ApplicationSessionService, HostIntegration, HostIntegrationPlan};
use transmog_tls::{CachedMitmCertificateResolver, ProxyCa, SystemTrustSource, TrustSnapshot};

use crate::{
    AppError, BodyStore, ErrorCategory, automation::AutomationRegistry, scripts::ScriptRegistry,
};

const MAX_CA_FILE_BYTES: u64 = 1024 * 1024;

struct DisabledInterceptionCertificates;
impl transmog_tls::DownstreamCertificateResolver for DisabledInterceptionCertificates {
    fn resolve(
        &self,
        _identity: &transmog_tls::EndpointIdentity,
        _now: std::time::SystemTime,
    ) -> Result<transmog_tls::IssuedLeaf, transmog_tls::CertificateResolverError> {
        Err(transmog_tls::CertificateResolverError::Provider("HTTPS decryption is disabled; set up an interception certificate and enable decryption in Settings".into()))
    }
}

/// Product-level upstream routing selection.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyRoute {
    /// Negotiate the best supported protocol.
    #[default]
    Auto,
    /// Restrict upstream traffic to HTTP/1.1.
    Http1,
    /// Restrict upstream traffic to HTTP/2.
    Http2,
    /// Restrict upstream traffic to HTTP/3.
    Http3,
}

/// Validated inputs for one proxy run.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyStartRequest {
    /// PEM-encoded public CA certificate path.
    pub ca_certificate_path: PathBuf,
    /// OS-protected private CA key path, or a legacy PEM input.
    pub ca_private_key_path: PathBuf,
    /// Loopback listener endpoint; port zero requests an ephemeral port.
    pub listen: SocketAddr,
    /// Upstream routing policy.
    #[serde(default)]
    pub route: ProxyRoute,
    /// Explicit opt-in for non-loopback clients.
    #[serde(default)]
    pub allow_remote_clients: bool,
    /// Stream to an explicit recording without retaining entries in Traffic.
    #[serde(default)]
    pub recording_only: bool,
}

impl Default for ProxyStartRequest {
    fn default() -> Self {
        Self {
            ca_certificate_path: PathBuf::from("transmog-ca.pem"),
            ca_private_key_path: PathBuf::from("transmog-ca.key"),
            listen: "127.0.0.1:0".parse().expect("constant address is valid"),
            route: ProxyRoute::Auto,
            allow_remote_clients: false,
            recording_only: false,
        }
    }
}

/// Inputs for explicit durable CA creation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaCreateRequest {
    /// Destination for the public certificate.
    pub certificate_path: PathBuf,
    /// Destination for the OS-protected private key.
    pub private_key_path: PathBuf,
    /// Human-readable CA common name.
    pub common_name: String,
    /// Validity in days.
    pub validity_days: u32,
}

/// Public identity of a newly created CA.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaIdentity {
    /// Canonical uppercase SHA-256 certificate thumbprint.
    pub sha256: String,
    /// Public certificate path.
    pub certificate_path: PathBuf,
}

pub(crate) struct ProxyStartResources<'a> {
    pub upstream_trust: Option<Arc<TrustSnapshot>>,
    pub client_certificate_resolver:
        Option<Arc<dyn transmog_tls::client_authentication::ClientAuthenticationResolver>>,
    pub service: &'a ApplicationSessionService,
    pub runtime_ids: Arc<AtomicRuntimeIdGenerator>,
    pub runtime_limits: Option<transmog_runtime::RuntimeLimits>,
    pub body_store: Option<&'a BodyStore>,
    pub automation: AutomationRegistry,
    pub scripts: ScriptRegistry,
    pub preferences: crate::ProductPreferences,
}

async fn load_proxy_ca(
    request: ProxyStartRequest,
    expected_ca: Option<&str>,
) -> Result<(ProxyCa, ProxyStartRequest), AppError> {
    let (ca, request) = tokio::task::spawn_blocking(move || {
        let ca =
            load_proxy_ca_material(&request.ca_certificate_path, &request.ca_private_key_path)?;
        Ok::<_, AppError>((ca, request))
    })
    .await
    .map_err(|_| AppError::new(ErrorCategory::Internal, "CA loading task failed", true))??;
    if let Some(expected) = expected_ca {
        let actual = certificate_thumbprint(ca.certificate())?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "The interception certificate does not match the expected SHA-256 fingerprint.",
                false,
            ));
        }
    }
    Ok((ca, request))
}

fn load_proxy_ca_material(certificate_path: &Path, key_path: &Path) -> Result<ProxyCa, AppError> {
    let certificate = read_bounded(certificate_path)?;
    let key = transmog_key_protection::read(key_path, &SystemKeyProtection)
        .map_err(|error| key_protection_error(&error))?;
    let invalid = |message| AppError::new(ErrorCategory::InvalidInput, message, false);
    let ca = ProxyCa::from_pem(&certificate, &key)
        .map_err(|_| invalid("CA certificate or private key is invalid or mismatched"))?;
    let certificate = ca.certificate();
    if !transmog_tls_native::certificate_is_ca(certificate) {
        return Err(invalid(
            "The interception certificate must be a certificate authority.",
        ));
    }

    let invalid_dates =
        |_| invalid("The interception certificate validity dates could not be read.");
    let now = boring::asn1::Asn1Time::days_from_now(0).map_err(invalid_dates)?;
    if certificate
        .not_before()
        .compare(&now)
        .map_err(invalid_dates)?
        .is_gt()
    {
        return Err(invalid("The interception certificate is not yet valid."));
    }
    if !certificate
        .not_after()
        .compare(&now)
        .map_err(invalid_dates)?
        .is_gt()
    {
        return Err(invalid("The interception certificate has expired."));
    }
    Ok(ca)
}

pub(crate) struct PreparedHttpsInterception {
    pub(crate) certificates: Arc<dyn transmog_tls::DownstreamCertificateResolver>,
    pub(crate) certificate: boring::x509::X509,
    pub(crate) thumbprint: String,
}

pub(crate) fn prepare_https_interception(
    request: &ProxyStartRequest,
) -> Result<PreparedHttpsInterception, AppError> {
    let invalid = || {
        AppError::new(
            ErrorCategory::InvalidInput,
            "The interception certificate is unavailable, invalid, or expired. Open Settings → Connection to set up HTTPS interception, then save again.",
            false,
        )
    };
    let ca = load_proxy_ca_material(&request.ca_certificate_path, &request.ca_private_key_path)
        .map_err(|_| invalid())?;
    let certificate = ca.certificate().to_owned();
    let thumbprint = certificate_thumbprint(&certificate).map_err(|_| invalid())?;
    let certificates =
        interception_certificates(Some(ca), &transmog_runtime::RuntimeLimits::default())
            .map_err(|_| invalid())?;
    Ok(PreparedHttpsInterception {
        certificates,
        certificate,
        thumbprint,
    })
}

fn interception_certificates(
    ca: Option<ProxyCa>,
    limits: &transmog_runtime::RuntimeLimits,
) -> Result<Arc<dyn transmog_tls::DownstreamCertificateResolver>, AppError> {
    if let Some(ca) = ca {
        let resolver = CachedMitmCertificateResolver::new(
            ca,
            limits.leaf_cache_capacity,
            limits.leaf_validity_days,
        )
        .map_err(|_| {
            AppError::new(
                ErrorCategory::InvalidInput,
                "CA cannot issue bounded interception certificates",
                false,
            )
        })?;
        Ok(Arc::new(resolver))
    } else {
        Ok(Arc::new(DisabledInterceptionCertificates))
    }
}

pub(crate) async fn start_proxy(
    resources: ProxyStartResources<'_>,
    request: ProxyStartRequest,
    host: Option<Arc<dyn HostIntegration>>,
    expected_ca: Option<&str>,
) -> Result<Option<boring::x509::X509>, AppError> {
    let ProxyStartResources {
        upstream_trust,
        client_certificate_resolver,
        service,
        runtime_ids,
        runtime_limits,
        body_store,
        automation,
        scripts,
        preferences,
    } = resources;
    if !request.listen.ip().is_loopback() && !request.allow_remote_clients {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "non-loopback listening requires explicit remote-client acknowledgement",
            false,
        ));
    }
    let (ca, request) = if preferences.decrypt_https {
        let (ca, request) = load_proxy_ca(request, expected_ca).await?;
        (Some(ca), request)
    } else {
        (None, request)
    };
    let config = ProxyConfig {
        network_profile: Some(preferences.network_profiles.active_profile.clone()),
        decrypt_https: preferences.decrypt_https,
        process_inspection: preferences.process_inspection.clone(),
        isolate_outbound_connections: preferences.isolate_outbound_connections,
        reuse_server_connections: preferences.reuse_server_connections,
        allowed_outbound_protocols: preferences.allowed_outbound_protocols,
        listener: ListenerConfig {
            listen_addr: request.listen,
            allow_remote_clients: request.allow_remote_clients,
        },
        route_policy: route_policy(request.route),
        limits: runtime_limits.unwrap_or_else(|| transmog_runtime::RuntimeLimits {
            max_request_body_bytes: usize::MAX,
            ..transmog_runtime::RuntimeLimits::default()
        }),
        ..ProxyConfig::default()
    };
    let trust = match upstream_trust {
        Some(trust) => trust,
        None => Arc::new(TrustSnapshot::load(&SystemTrustSource, 1).map_err(|_| {
            AppError::new(
                ErrorCategory::Unavailable,
                "operating-system trust roots could not be loaded",
                true,
            )
        })?),
    };
    let hooks = InterceptorChainFactory::new(Vec::new(), config.limits.hooks)
        .with_registration_provider(
            "active Transmog automation",
            Arc::new(automation),
            NonZeroUsize::new(2_048).expect("automation provider limit is nonzero"),
        )
        .with_registration_provider(
            "active Transmog scripts",
            Arc::new(scripts),
            NonZeroUsize::new(64).expect("script provider limit is nonzero"),
        );
    let public_certificate = ca.as_ref().map(|ca| ca.certificate().to_owned());
    let certificates = interception_certificates(ca, &config.limits)?;
    // IDs must outlive a proxy run because retained exchanges and body-cache
    // files remain addressable after stop/start.
    let mut components = ProxyComponents::new(hooks, certificates)
        .with_infrastructure(Arc::new(SystemRuntimeClock), runtime_ids)
        .with_content_policy(ContentPolicy::preserve_original_output(
            ContentLimits::default(),
        ));
    if let Some(resolver) = client_certificate_resolver {
        components = components.with_client_certificate_resolver(resolver);
    }
    if let Some(body_store) = body_store.filter(|_| !request.recording_only) {
        components =
            components.with_observer(Arc::new(body_store.clone()), body_store.observer_config());
    }
    // Enqueue each event for body retention before the session catalog. This
    // narrows the terminal-publication race; completed detail reads then flush
    // accepted body work, and the presentation layer handles the remaining
    // cross-dispatcher scheduling window with a bounded refresh.
    let components = service.prepare_components_with_traffic(components, !request.recording_only);
    let server = ProxyServer::bind_with_components(config, trust, components)
        .await
        .map_err(|error| proxy_bind_error(request.listen, &error))?;
    match host {
        Some(integration) => {
            service
                .start_with_host(server, HostIntegrationPlan { integration })
                .await
        }
        None => service.start(server).await,
    }
    .map(|_| public_certificate)
    .map_err(AppError::from)
}

fn proxy_bind_error(address: SocketAddr, error: &transmog_runtime::ProxyRuntimeError) -> AppError {
    let message = if matches!(error, transmog_runtime::ProxyRuntimeError::Io(error) if error.kind() == std::io::ErrorKind::AddrInUse)
    {
        format!("Proxy address {address} is in use. Choose another port or use an automatic port.")
    } else {
        format!("Proxy listener could not be bound at {address}.")
    };
    AppError::new(ErrorCategory::Unavailable, message, true)
}

pub(crate) async fn create_ca(request: CaCreateRequest) -> Result<CaIdentity, AppError> {
    if request.common_name.trim().is_empty()
        || request.common_name.chars().count() > 128
        || !(1..=3650).contains(&request.validity_days)
        || request.certificate_path == request.private_key_path
    {
        return Err(AppError::new(
            ErrorCategory::InvalidInput,
            "CA creation settings are invalid",
            false,
        ));
    }
    tokio::task::spawn_blocking(move || {
        if request.certificate_path.exists() || request.private_key_path.exists() {
            return Err(AppError::new(
                ErrorCategory::Conflict,
                "CA destination already exists",
                false,
            ));
        }
        let ca = ProxyCa::generate(&request.common_name, request.validity_days)
            .map_err(|_| AppError::new(ErrorCategory::Internal, "CA generation failed", true))?;
        let key =
            zeroize::Zeroizing::new(ca.private_key_pem_pkcs8().map_err(|_| {
                AppError::new(ErrorCategory::Internal, "CA key encoding failed", true)
            })?);
        let certificate = ca
            .certificate_pem()
            .map_err(|_| AppError::new(ErrorCategory::Internal, "CA encoding failed", true))?;
        transmog_key_protection::write_new(&request.private_key_path, &key, &SystemKeyProtection)
            .map_err(|error| key_protection_error(&error))?;
        if let Err(error) = write_new(&request.certificate_path, &certificate) {
            let _ =
                transmog_key_protection::remove(&request.private_key_path, &SystemKeyProtection);
            return Err(error);
        }
        Ok(CaIdentity {
            sha256: ca
                .sha256_thumbprint()
                .map_err(|_| AppError::new(ErrorCategory::Internal, "CA identity failed", true))?,
            certificate_path: request.certificate_path,
        })
    })
    .await
    .map_err(|_| AppError::new(ErrorCategory::Internal, "CA generation task failed", true))?
}

/// Validates a certificate/key pair and atomically protects a legacy private key.
/// The certificate and its trust identity remain unchanged.
///
/// # Errors
/// Returns an error for unusable material, I/O or unavailable OS protection.
pub fn protect_ca_private_key(certificate_path: &Path, key_path: &Path) -> Result<(), AppError> {
    validate_ca_private_key(certificate_path, key_path)?;
    transmog_key_protection::protect_existing(key_path, &SystemKeyProtection)
        .map_err(|error| key_protection_error(&error))
}

/// Checks that the private key can be opened and matches a currently valid CA certificate.
/// This inspection does not modify the files or operating-system trust.
///
/// # Errors
/// Returns an error for unusable material, I/O or inaccessible OS protection.
pub fn validate_ca_private_key(certificate_path: &Path, key_path: &Path) -> Result<(), AppError> {
    load_proxy_ca_material(certificate_path, key_path).map(|_| ())
}

/// Reads the canonical SHA-256 fingerprint of the public PEM certificate.
///
/// # Errors
/// Returns an error if the certificate cannot be read, parsed, or fingerprinted.
pub fn interception_certificate_thumbprint(certificate_path: &Path) -> Result<String, AppError> {
    let certificate =
        boring::x509::X509::from_pem(&read_bounded(certificate_path)?).map_err(|_| {
            AppError::new(
                ErrorCategory::InvalidInput,
                "The public interception certificate is invalid.",
                false,
            )
        })?;
    certificate_thumbprint(&certificate)
}

fn certificate_thumbprint(certificate: &boring::x509::X509Ref) -> Result<String, AppError> {
    certificate
        .digest(boring::hash::MessageDigest::sha256())
        .map(hex::encode_upper)
        .map_err(|_| {
            AppError::new(
                ErrorCategory::InvalidInput,
                "The interception certificate fingerprint could not be read.",
                false,
            )
        })
}

fn key_protection_error(error: &std::io::Error) -> AppError {
    AppError::new(
        ErrorCategory::Unavailable,
        format!("Could not protect or open the interception CA private key: {error}"),
        true,
    )
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, AppError> {
    let metadata = std::fs::metadata(path)
        .map_err(|_| AppError::new(ErrorCategory::InvalidInput, "CA file is unavailable", false))?;
    if metadata.len() > MAX_CA_FILE_BYTES {
        return Err(AppError::new(
            ErrorCategory::Limit,
            "CA file exceeds the one MiB input limit",
            false,
        ));
    }
    std::fs::read(path)
        .map_err(|_| AppError::new(ErrorCategory::InvalidInput, "CA file is unreadable", false))
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), AppError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| {
            AppError::new(
                ErrorCategory::Conflict,
                "CA destination exists or is unavailable",
                false,
            )
        })?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| AppError::new(ErrorCategory::Unavailable, "CA file write failed", true))
}

const fn route_policy(route: ProxyRoute) -> RoutePolicy {
    match route {
        ProxyRoute::Auto => RoutePolicy::Auto,
        ProxyRoute::Http1 => RoutePolicy::Http1Only,
        ProxyRoute::Http2 => RoutePolicy::Http2Only,
        ProxyRoute::Http3 => RoutePolicy::Http3Only,
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    use std::sync::{Condvar, Mutex};
    use transmog_session::{HostIntegrationError, HostRestoreToken};

    struct DelayedHost {
        entered: tokio::sync::Notify,
        release: (Mutex<bool>, Condvar),
    }
    impl HostIntegration for DelayedHost {
        fn apply(&self, _: SocketAddr) -> Result<HostRestoreToken, HostIntegrationError> {
            self.entered.notify_one();
            let mut release = self.release.0.lock().unwrap();
            while !*release {
                release = self.release.1.wait(release).unwrap();
            }
            Ok(HostRestoreToken::new(()))
        }
        fn restore(&self, _: &HostRestoreToken) -> Result<(), HostIntegrationError> {
            Ok(())
        }
    }

    async fn create_fixture_ca(request: CaCreateRequest) {
        #[cfg(windows)]
        create_ca(request).await.unwrap();
        #[cfg(not(windows))]
        tokio::task::spawn_blocking(move || {
            // Proxy fixtures need no desktop credential service or trust changes.
            let ca = ProxyCa::generate(&request.common_name, request.validity_days).unwrap();
            write_new(&request.certificate_path, &ca.certificate_pem().unwrap()).unwrap();
            write_new(
                &request.private_key_path,
                &ca.private_key_pem_pkcs8().unwrap(),
            )
            .unwrap();
        })
        .await
        .unwrap();
    }

    async fn read_http_head(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            assert!(head.len() < 32 * 1024);
            head.push(socket.read_u8().await.unwrap());
        }
        head
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn upstream_disconnect_preserves_the_complete_client_post_body() {
        let root = tempfile::tempdir().unwrap();
        let ca = CaCreateRequest {
            certificate_path: root.path().join("ca.pem"),
            private_key_path: root.path().join("ca.key"),
            common_name: "Failed POST test CA".into(),
            validity_days: 2,
        };
        create_fixture_ca(ca.clone()).await;
        let application = crate::Application::new(crate::AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                root.path().join("bodies"),
            )),
            ..crate::AppConfig::default()
        })
        .unwrap();
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_task = tokio::spawn(async move {
            let (mut socket, _) = origin.accept().await.unwrap();
            read_http_head(&mut socket).await;
            let mut body = [0; 629];
            socket.read_exact(&mut body).await.unwrap();
            assert_eq!(body, [b'x'; 629]);
            // Close after receiving the full POST without sending a response.
        });
        application
            .start_proxy(
                ProxyStartRequest {
                    ca_certificate_path: ca.certificate_path,
                    ca_private_key_path: ca.private_key_path,
                    route: ProxyRoute::Http1,
                    ..ProxyStartRequest::default()
                },
                None,
            )
            .await
            .unwrap();
        let mut client = tokio::net::TcpStream::connect(application.status().listener.unwrap())
            .await
            .unwrap();
        let mut request = format!(
            "POST http://{origin_addr}/failed HTTP/1.1\r\nHost: {origin_addr}\r\nContent-Type: application/json\r\nContent-Length: 629\r\nConnection: close\r\n\r\n"
        ).into_bytes();
        request.extend_from_slice(&[b'x'; 629]);
        client.write_all(&request).await.unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_to_end(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        origin_task.await.unwrap();
        application.shutdown().await.unwrap();
        let page = application
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap();
        let row = &page.sessions[0];
        assert_eq!(row.terminal, "failed");
        assert_eq!(row.status, None);
        let detail = application.session_detail(&row.id).unwrap();
        assert_eq!(detail.terminal_state, "failed");
        assert!(
            detail.terminal.starts_with("failed at Upstream:"),
            "{}",
            detail.terminal
        );
        let body = detail
            .stored_bodies
            .iter()
            .find(|body| body.boundary == "client-request")
            .unwrap();
        assert_eq!(
            body.availability,
            crate::BodyAvailability::Complete,
            "{body:?}"
        );
        assert_eq!(body.observed_bytes, 629);
        assert_eq!(body.retained_bytes, 629);
        assert_eq!(body.wire_body_bytes, Some(629));
        assert_eq!(body.reason, None);
        let inspection = application
            .inspect_body(crate::BodyInspectionRequest {
                session_id: row.id.clone(),
                boundary: "client-request".into(),
                representation: crate::BodyRepresentation::OriginalText,
                decode_content: true,
                offset: 0,
                max_bytes: None,
            })
            .await
            .unwrap();
        assert_eq!(inspection.display, "x".repeat(629));
        let saved_path = root.path().join("failed-post.tmcap");
        application
            .save_traffic_trace(saved_path.clone(), crate::TraceSaveOptions::default())
            .await
            .unwrap();
        let saved = transmog_capture::recover(
            std::fs::File::open(&saved_path).unwrap(),
            transmog_capture::CaptureLimits::default(),
        )
        .unwrap();
        for variant in ["current", "wrong-length"] {
            let path = root.path().join(format!("{variant}.tmcap"));
            let mut writer = transmog_capture::CaptureWriter::new(
                std::fs::File::create(&path).unwrap(),
                transmog_capture::CaptureLimits::default(),
            )
            .unwrap();
            for mut record in saved.records.clone() {
                if matches!(
                    record.kind,
                    transmog_capture::CaptureRecordKind::Seal { .. }
                ) {
                    continue;
                }
                if let transmog_capture::CaptureRecordKind::Unknown { kind, payload } =
                    &mut record.kind
                    && kind == "body-representation"
                    && payload["boundary"] == "client-request"
                    && variant == "wrong-length"
                {
                    payload["retainedBytes"] = serde_json::json!(630);
                }
                writer.append(&record).unwrap();
            }
            writer.seal().unwrap();
            drop(writer);
            let reopened = crate::Application::new(crate::AppConfig {
                body_store: Some(crate::BodyStoreConfig::product_default(
                    root.path().join(format!("{variant}-bodies")),
                )),
                ..crate::AppConfig::default()
            })
            .unwrap();
            reopened
                .import_trace(
                    crate::TraceImportRequest {
                        password: None,
                        path,
                        operation_id: variant.into(),
                        max_file_bytes: u64::MAX,
                    },
                    std::sync::Arc::new(|_| {}),
                )
                .await
                .unwrap();
            let rows = reopened
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap();
            let detail = reopened.session_detail(&rows.sessions[0].id).unwrap();
            assert_eq!(detail.terminal_state, "failed");
            let body = detail
                .stored_bodies
                .iter()
                .find(|body| body.boundary == "client-request")
                .unwrap();
            assert_eq!(body.retained_bytes, 629);
            if variant == "wrong-length" {
                assert_eq!(body.availability, crate::BodyAvailability::Lost, "{body:?}");
            } else {
                assert_eq!(
                    body.availability,
                    crate::BodyAvailability::Complete,
                    "{body:?}"
                );
                assert_eq!(body.wire_body_bytes, Some(629));
                let inspection = reopened
                    .inspect_body(crate::BodyInspectionRequest {
                        session_id: rows.sessions[0].id.clone(),
                        boundary: "client-request".into(),
                        representation: crate::BodyRepresentation::OriginalText,
                        decode_content: true,
                        offset: 0,
                        max_bytes: None,
                    })
                    .await
                    .unwrap();
                assert_eq!(inspection.display, "x".repeat(629));
            }
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn restart_retains_distinct_exchanges_and_complete_compressed_bodies() {
        let root = std::env::temp_dir().join(format!(
            "transmog-app-restart-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let ca = CaCreateRequest {
            certificate_path: root.join("ca.pem"),
            private_key_path: root.join("ca.key"),
            common_name: "Restart test CA".to_owned(),
            validity_days: 2,
        };
        create_fixture_ca(ca.clone()).await;
        let application = crate::Application::new(crate::AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(root.join("bodies"))),
            ..crate::AppConfig::default()
        })
        .unwrap();
        let request = ProxyStartRequest {
            ca_certificate_path: ca.certificate_path,
            ca_private_key_path: ca.private_key_path,
            route: ProxyRoute::Http1,
            ..ProxyStartRequest::default()
        };
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let encoded =
            crate::inspector::encode_content(&["gzip".to_owned()], b"retained response".to_vec())
                .await
                .unwrap();
        let body_length = encoded.len();
        let origin_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = origin.accept().await.unwrap();
                read_http_head(&mut socket).await;
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n", encoded.len()).as_bytes()).await.unwrap();
                socket.write_all(&encoded).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });
        let mut ids = Vec::new();
        for run in 1..=2 {
            application
                .start_proxy(request.clone(), None)
                .await
                .unwrap();
            let mut client = tokio::net::TcpStream::connect(application.status().listener.unwrap())
                .await
                .unwrap();
            client
                .write_all(
                    format!(
                        "GET http://{origin_addr}/{run} HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let response = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let head = read_http_head(&mut client).await;
                let mut body = vec![0; body_length];
                client.read_exact(&mut body).await.unwrap();
                head
            })
            .await
            .unwrap();
            assert!(response.starts_with(b"HTTP/1.1 200"));
            drop(client);
            application.shutdown().await.unwrap();
            let page = application
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap();
            assert_eq!(page.sessions.len(), run, "restart reused an exchange ID");
            let row = page
                .sessions
                .iter()
                .find(|row| row.path == format!("/{run}"))
                .unwrap();
            let detail = application.session_detail(&row.id).unwrap();
            let body = detail
                .stored_bodies
                .iter()
                .find(|body| body.boundary == "client-response")
                .unwrap();
            assert_eq!(
                body.availability,
                crate::BodyAvailability::Complete,
                "{body:?}"
            );
            ids.push(row.id.clone());
        }
        assert_ne!(ids[0], ids[1]);
        for id in ids {
            let inspection = application
                .inspect_body(crate::BodyInspectionRequest {
                    session_id: id,
                    boundary: "client-response".to_owned(),
                    representation: crate::BodyRepresentation::Auto,
                    decode_content: true,
                    offset: 0,
                    max_bytes: None,
                })
                .await
                .unwrap();
            assert_eq!(inspection.display, "retained response");
        }
        origin_task.await.unwrap();
        drop(application);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn ca_creation_is_create_new_and_round_trips() {
        let root = std::env::temp_dir().join(format!("transmog-app-ca-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let request = CaCreateRequest {
            certificate_path: root.join("ca.pem"),
            private_key_path: root.join("ca.key"),
            common_name: "Transmog test CA".to_owned(),
            validity_days: 2,
        };
        let identity = create_ca(request.clone()).await.unwrap();
        assert_eq!(identity.sha256.len(), 64);
        assert!(transmog_key_protection::is_protected(
            &std::fs::read(&request.private_key_path).unwrap()
        ));
        assert!(
            ProxyCa::from_pem(
                &std::fs::read(&request.certificate_path).unwrap(),
                &transmog_key_protection::read(&request.private_key_path, &SystemKeyProtection)
                    .unwrap()
            )
            .is_ok()
        );
        assert!(create_ca(request).await.is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn legacy_key_migration_preserves_identity_and_rejects_mismatched_certificates() {
        let root = tempfile::tempdir().unwrap();
        let certificate = root.path().join("ca.pem");
        let key = root.path().join("ca.key");
        let ca = ProxyCa::generate("Migration fixture", 2).unwrap();
        let plaintext = ca.private_key_pem_pkcs8().unwrap();
        let public = ca.certificate_pem().unwrap();
        std::fs::write(&certificate, &public).unwrap();
        std::fs::write(&key, &plaintext).unwrap();
        protect_ca_private_key(&certificate, &key).unwrap();
        assert_eq!(std::fs::read(&certificate).unwrap(), public);
        assert!(transmog_key_protection::is_protected(
            &std::fs::read(&key).unwrap()
        ));
        let loaded = ProxyCa::from_pem(
            &public,
            &transmog_key_protection::read(&key, &SystemKeyProtection).unwrap(),
        )
        .unwrap();
        assert_eq!(
            loaded.sha256_thumbprint().unwrap(),
            ca.sha256_thumbprint().unwrap()
        );
        let other = ProxyCa::generate("Other fixture", 2).unwrap();
        std::fs::write(&key, other.private_key_pem_pkcs8().unwrap()).unwrap();
        let original = std::fs::read(&key).unwrap();
        assert!(protect_ca_private_key(&certificate, &key).is_err());
        assert_eq!(std::fs::read(&key).unwrap(), original);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn captured_autoresponse_survives_source_loss_and_replays_encoded_edits() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        async fn request(listener: String, url: &str, length: usize) -> (String, Vec<u8>) {
            request_with_ua(listener, url, length, "Placeholder/1").await
        }
        async fn request_with_ua(
            listener: String,
            url: &str,
            length: usize,
            ua: &str,
        ) -> (String, Vec<u8>) {
            let mut client = tokio::net::TcpStream::connect(listener).await.unwrap();
            client
                .write_all(
                    format!(
                        "GET {url} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {ua}\r\nConnection: close\r\n\r\n",
                        url.strip_prefix("http://")
                            .unwrap()
                            .split('/')
                            .next()
                            .unwrap()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let head = read_http_head(&mut client).await;
                let mut body = vec![0; length];
                client.read_exact(&mut body).await.unwrap();
                (String::from_utf8(head).unwrap(), body)
            })
            .await
            .unwrap()
        }

        let root = tempfile::tempdir().unwrap();
        let config = crate::AppConfig {
            body_store: Some(crate::BodyStoreConfig::product_default(
                root.path().join("bodies"),
            )),
            response_asset_root: Some(root.path().join("assets")),
            automation_path: Some(root.path().join("automation")),
            ..crate::AppConfig::default()
        };
        let application = crate::Application::new(config.clone()).unwrap();
        let ca = CaCreateRequest {
            certificate_path: root.path().join("ca.pem"),
            private_key_path: root.path().join("ca.key"),
            common_name: "Autoresponse test CA".to_owned(),
            validity_days: 2,
        };
        create_fixture_ca(ca.clone()).await;
        let start = ProxyStartRequest {
            ca_certificate_path: ca.certificate_path,
            ca_private_key_path: ca.private_key_path,
            route: ProxyRoute::Http1,
            ..ProxyStartRequest::default()
        };
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/account", origin.local_addr().unwrap());
        let encoded = crate::inspector::encode_content(
            &["gzip".to_owned(), "br".to_owned()],
            b"original response".to_vec(),
        )
        .await
        .unwrap();
        let origin_body = encoded.clone();
        let origin_task = tokio::spawn(async move {
            let (mut socket, _) = origin.accept().await.unwrap();
            read_http_head(&mut socket).await;
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nVary: User-Agent\r\nContent-Encoding: gzip\r\nContent-Encoding: br\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", origin_body.len()).as_bytes()).await.unwrap();
            socket.write_all(&origin_body).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        application.start_proxy(start.clone(), None).await.unwrap();
        let (_, original) =
            request(application.status().listener.unwrap(), &url, encoded.len()).await;
        assert_eq!(original, encoded);
        origin_task.await.unwrap(); // The origin is closed for every subsequent request.
        application.shutdown().await.unwrap();
        let source_id = application
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions[0]
            .id
            .clone();
        let input = crate::SessionResponseAsset {
            id: "captured".to_owned(),
            revision: 1,
            exchange_id: source_id.clone(),
            boundary: "client-response".to_owned(),
            decoded_body: None,
            body_path: None,
            body_file_mode: crate::ResponseBodyFileMode::Copy,
            preserve_content_encoding: true,
        };
        let batch = application
            .create_autoresponse_batch(crate::AutoResponseBatchInput {
                ids: vec![source_id.clone()],
                generation: 0,
            })
            .await
            .unwrap();
        assert_eq!(batch.created_ids.len(), 1);
        let before = application.response_assets().len();
        assert!(
            application
                .create_autoresponse_batch(crate::AutoResponseBatchInput {
                    ids: vec![source_id.clone(), format!("{:032x}", u128::MAX)],
                    generation: batch.status.generation
                })
                .await
                .is_err()
        );
        assert_eq!(application.response_assets().len(), before);
        assert_eq!(application.automation_status().rules, batch.status.rules);
        let asset = application
            .create_response_asset_from_session(input.clone())
            .await
            .unwrap();
        let mut rule = transmog_automation::Rule {
            id: "captured-rule".to_owned(),
            display_name: Some("Captured account".to_owned()),
            enabled: true,
            revision: 1,
            priority: -1_000_000,
            matcher: transmog_automation::RuleMatcher {
                path_prefix: Some("/account".to_owned()),
                ..Default::default()
            },
            request: transmog_automation::RequestActions {
                response_asset: Some(asset.asset_ref()),
                ..Default::default()
            },
            response: transmog_automation::ResponseActions::default(),
        };
        let candidate = application
            .validate_automation(crate::AutomationRuleSet {
                rules: vec![rule.clone()],
                generation: application.automation_status().generation,
                ..Default::default()
            })
            .unwrap();
        application
            .activate_automation(&candidate.candidate_id)
            .unwrap();
        application.start_proxy(start.clone(), None).await.unwrap();
        let (head, replayed) =
            request(application.status().listener.unwrap(), &url, encoded.len()).await;
        assert!(head.starts_with("HTTP/1.1 200"));
        assert_eq!(replayed, encoded);
        application.shutdown().await.unwrap();
        application
            .remove_traffic_entries(std::slice::from_ref(&source_id), false)
            .await
            .unwrap();
        assert!(application.session_detail(&source_id).is_err());
        let preview = application
            .inspect_response_asset(&asset.asset_ref())
            .await
            .unwrap();
        assert_eq!(preview.display, "original response");
        let edited = application
            .edit_response_asset(crate::ResponseAssetEdit {
                asset_reference: asset.asset_ref(),
                status: 200,
                headers: asset.headers.clone(),
                media_type: asset.media_type.clone(),
                decoded_body: Some(b"edited response".to_vec()),
                body_path: None,
                body_file_mode: crate::ResponseBodyFileMode::Copy,
                preserve_content_encoding: true,
            })
            .await
            .unwrap();
        rule.revision += 1;
        rule.request.response_asset = Some(edited.asset_ref());
        let candidate = application
            .validate_automation(crate::AutomationRuleSet {
                rules: vec![rule],
                generation: application.automation_status().generation,
                ..Default::default()
            })
            .unwrap();
        application
            .activate_automation(&candidate.candidate_id)
            .unwrap();
        drop(application);

        let restarted = crate::Application::new(config).unwrap();
        assert!(restarted.session_detail(&source_id).is_err());
        assert_eq!(restarted.response_assets().len(), 3);
        restarted.start_proxy(start.clone(), None).await.unwrap();
        let (head, _) = request(
            restarted.status().listener.unwrap(),
            &url,
            usize::try_from(edited.body_bytes).unwrap(),
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 200"));
        assert!(
            head.to_ascii_lowercase()
                .contains("content-encoding: gzip, br")
        );
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-length: {}\r\n", edited.body_bytes))
        );
        let (_, second_ua) = request_with_ua(
            restarted.status().listener.unwrap(),
            &url,
            usize::try_from(edited.body_bytes).unwrap(),
            "Placeholder/2",
        )
        .await;
        let decoded =
            crate::inspector::decode_content(&["gzip".to_owned(), "br".to_owned()], second_ua)
                .await
                .unwrap();
        assert_eq!(decoded, b"edited response");
        restarted.shutdown().await.unwrap();
        let row = &restarted
            .query_sessions(crate::SessionQueryInput::default())
            .unwrap()
            .sessions[0];
        let detail = restarted.session_detail(&row.id).unwrap();
        assert_eq!(detail.auto_response.unwrap().rule_id, "captured-rule");
        let inspection = restarted
            .inspect_body(crate::BodyInspectionRequest {
                session_id: row.id.clone(),
                boundary: "client-response".to_owned(),
                representation: crate::BodyRepresentation::OriginalText,
                decode_content: true,
                offset: 0,
                max_bytes: None,
            })
            .await
            .unwrap();
        assert_eq!(inspection.display, "edited response");
        let identity_body = "updated response: café".as_bytes().to_vec();
        let headers = transmog_core::HeaderBlock::from_fields(vec![
            transmog_core::HeaderField::try_new("Content-Length", "999").unwrap(),
            transmog_core::HeaderField::try_new("content-length", "1").unwrap(),
            transmog_core::HeaderField::try_new("Content-Encoding", "gzip").unwrap(),
        ]);
        let identity = restarted
            .edit_response_asset(crate::ResponseAssetEdit {
                asset_reference: edited.asset_ref(),
                status: 201,
                headers: headers.clone(),
                media_type: edited.media_type.clone(),
                decoded_body: Some(identity_body.clone()),
                body_path: None,
                body_file_mode: crate::ResponseBodyFileMode::Copy,
                preserve_content_encoding: false,
            })
            .await
            .unwrap();
        let activate = |asset: &crate::ResponseAsset| {
            let mut document = restarted.automation_status();
            let mut rule = document.rules.pop().unwrap();
            rule.revision += 1;
            rule.request.response_asset = Some(asset.asset_ref());
            let candidate = restarted
                .validate_automation(crate::AutomationRuleSet {
                    rules: vec![rule],
                    generation: document.generation,
                    ..Default::default()
                })
                .unwrap();
            restarted
                .activate_automation(&candidate.candidate_id)
                .unwrap();
        };
        activate(&identity);
        restarted.start_proxy(start.clone(), None).await.unwrap();
        let (head, body) = request(
            restarted.status().listener.unwrap(),
            &url,
            identity_body.len(),
        )
        .await;
        assert_eq!(body, identity_body);
        assert!(head.starts_with("HTTP/1.1 201"));
        assert!(!head.to_ascii_lowercase().contains("content-encoding:"));
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-length: {}\r\n", body.len()))
        );
        let file = root.path().join("replacement.bin");
        let replacement_body = b"replacement file bytes";
        std::fs::write(&file, replacement_body).unwrap();
        let replacement = restarted
            .edit_response_asset(crate::ResponseAssetEdit {
                asset_reference: edited.asset_ref(),
                status: 200,
                headers,
                media_type: edited.media_type.clone(),
                decoded_body: None,
                body_path: Some(file),
                body_file_mode: crate::ResponseBodyFileMode::Copy,
                preserve_content_encoding: true,
            })
            .await
            .unwrap();
        activate(&replacement);
        let (head, body) = request(
            restarted.status().listener.unwrap(),
            &url,
            usize::try_from(replacement.body_bytes).unwrap(),
        )
        .await;
        assert_eq!(
            crate::inspector::decode_content(&["gzip".into(), "br".into()], body.clone())
                .await
                .unwrap(),
            replacement_body
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("content-encoding: gzip, br")
        );
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-length: {}\r\n", body.len()))
        );
        restarted.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn start_rejects_remote_listener_without_acknowledgement() {
        let service =
            ApplicationSessionService::new(transmog_session::ServiceConfig::default()).unwrap();
        let request = ProxyStartRequest {
            listen: "192.0.2.1:0".parse().unwrap(),
            ..ProxyStartRequest::default()
        };
        let assets = crate::response_assets::ResponseAssetStore::load(None).unwrap();
        let error = start_proxy(
            ProxyStartResources {
                upstream_trust: None,
                client_certificate_resolver: None,
                service: &service,
                runtime_ids: Arc::new(AtomicRuntimeIdGenerator::new()),
                runtime_limits: None,
                body_store: None,
                automation: AutomationRegistry::load(None, Arc::new(assets.clone())).unwrap(),
                scripts: ScriptRegistry::load(None, None, Arc::new(assets)).unwrap(),
                preferences: crate::ProductPreferences::default(),
            },
            request,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidInput);
    }

    #[tokio::test]
    async fn generated_ca_starts_and_stops_a_real_loopback_proxy() {
        let root = std::env::temp_dir().join(format!("transmog-app-proxy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let ca = CaCreateRequest {
            certificate_path: root.join("ca.pem"),
            private_key_path: root.join("ca.key"),
            common_name: "Transmog lifecycle test CA".to_owned(),
            validity_days: 2,
        };
        create_fixture_ca(ca.clone()).await;
        let application = crate::Application::new(crate::AppConfig::default()).unwrap();
        let request = ProxyStartRequest {
            ca_certificate_path: ca.certificate_path,
            ca_private_key_path: ca.private_key_path,
            ..ProxyStartRequest::default()
        };
        application
            .start_proxy(request.clone(), None)
            .await
            .unwrap();
        assert_eq!(application.status().lifecycle, crate::AppLifecycle::Running);
        assert_eq!(
            application
                .start_proxy(request, None)
                .await
                .unwrap_err()
                .category,
            ErrorCategory::Conflict
        );
        application.shutdown().await.unwrap();
        assert_eq!(application.status().lifecycle, crate::AppLifecycle::Stopped);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn startup_checks_the_loaded_ca_fingerprint_before_binding() {
        let directory = tempfile::tempdir().unwrap();
        let application = crate::Application::new(crate::AppConfig::default()).unwrap();
        let fixture = CaCreateRequest {
            certificate_path: directory.path().join("ca.pem"),
            private_key_path: directory.path().join("ca.key"),
            common_name: "Certificate identity fixture".into(),
            validity_days: 1,
        };
        create_fixture_ca(fixture.clone()).await;
        let expected = interception_certificate_thumbprint(&fixture.certificate_path).unwrap();
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let request = ProxyStartRequest {
            listen: reservation.local_addr().unwrap(),
            ca_certificate_path: fixture.certificate_path,
            ca_private_key_path: fixture.private_key_path,
            ..ProxyStartRequest::default()
        };
        let error = application
            .start_proxy_with_expected_ca(request.clone(), None, &"00".repeat(32))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidInput);
        assert!(error.message.contains("expected SHA-256 fingerprint"));
        assert_eq!(application.status().lifecycle, crate::AppLifecycle::Stopped);

        let request = ProxyStartRequest {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..request
        };
        let status = application
            .start_proxy_with_expected_ca(request, None, &expected)
            .await
            .unwrap();
        assert_eq!(status.https_decryption, Some(true));
        application.shutdown().await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // Verify active visibility and saved/reopened context for selected and excluded callers together.
    async fn tunnel_only_proxy_starts_without_loading_interception_files() {
        let all_requests = transmog_session::BreakpointRule {
            id: "all-requests".into(),
            name: "All requests".into(),
            enabled: true,
            mode: transmog_session::BreakpointMode::Every,
            direction: transmog_session::BreakpointDirection::Request,
            capture: transmog_session::BreakpointCapture::Head,
            filter: transmog_session::BreakpointFilter::default(),
        };
        for excluded in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let application = crate::Application::new(crate::AppConfig {
                body_store: Some(crate::BodyStoreConfig::product_default(
                    root.path().join("bodies"),
                )),
                ..crate::AppConfig::default()
            })
            .unwrap();
            let mut state = application.product_state();
            let baseline = state.preferences.process_inspection.clone();
            state.preferences.decrypt_https = false;
            if excluded {
                state.preferences.process_inspection = crate::ProcessInspectionPolicy {
                    mode: crate::ProcessInspectionMode::Only,
                    include: vec!["transmog-nonexistent-fixture.exe".into()],
                    exclude: vec![],
                };
            }
            application
                .save_product_state_with_process_inspection(state, &baseline)
                .unwrap();
            let request = ProxyStartRequest {
                ca_certificate_path: "/missing/certificate.pem".into(),
                ca_private_key_path: "/missing/private.key".into(),
                ..ProxyStartRequest::default()
            };
            application.start_proxy(request, None).await.unwrap();
            assert_eq!(application.status().lifecycle, crate::AppLifecycle::Running);
            let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let destination = origin.local_addr().unwrap();
            let origin_task = tokio::spawn(async move {
                let (mut socket, _) = origin.accept().await.unwrap();
                let mut bytes = [0; 3];
                socket.read_exact(&mut bytes).await.unwrap();
                socket.write_all(&bytes).await.unwrap();
                socket.shutdown().await.unwrap();
            });
            let mut client = tokio::net::TcpStream::connect(application.status().listener.unwrap())
                .await
                .unwrap();
            client
            .write_all(
                format!("CONNECT {destination} HTTP/1.1\r\nHost: {destination}\r\nSecret: not-retained-for-excluded-callers\r\n\r\n").as_bytes(),
            )
            .await
            .unwrap();
            assert!(
                read_http_head(&mut client)
                    .await
                    .starts_with(b"HTTP/1.1 200")
            );
            // Open relays must already be visible, before any tunnel bytes or close.
            let rows = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    let rows = application
                        .query_sessions(crate::SessionQueryInput::default())
                        .unwrap();
                    if rows.sessions.first().is_some_and(|row| row.opaque_connect) {
                        break rows;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(rows.sessions.len(), 1);
            assert_eq!(rows.sessions[0].terminal, "active");
            let preview = application
                .preview_breakpoint_rule(all_requests.clone())
                .await
                .unwrap();
            assert_eq!((preview.matched, preview.unavailable), (0, 0));
            client.write_all(&[0xff, 0x00, 0x80]).await.unwrap();
            client.shutdown().await.unwrap();
            let mut echoed = Vec::new();
            client.read_to_end(&mut echoed).await.unwrap();
            assert_eq!(echoed, [0xff, 0x00, 0x80]);
            origin_task.await.unwrap();
            application.shutdown().await.unwrap();
            let path = root.path().join("opaque.tmcap");
            application
                .save_traffic_trace(path.clone(), crate::TraceSaveOptions::default())
                .await
                .unwrap();
            let reopened = crate::Application::new(crate::AppConfig {
                body_store: Some(crate::BodyStoreConfig::product_default(
                    root.path().join("reopened-bodies"),
                )),
                ..crate::AppConfig::default()
            })
            .unwrap();
            reopened
                .import_trace(
                    crate::TraceImportRequest {
                        path,
                        password: None,
                        operation_id: "opaque".into(),
                        max_file_bytes: u64::MAX,
                    },
                    Arc::new(|_| {}),
                )
                .await
                .unwrap();
            let rows = reopened
                .query_sessions(crate::SessionQueryInput::default())
                .unwrap();
            assert_eq!(rows.sessions.len(), 1);
            assert!(rows.sessions[0].opaque_connect);
            let preview = reopened
                .preview_breakpoint_rule(all_requests.clone())
                .await
                .unwrap();
            assert_eq!((preview.matched, preview.unavailable), (0, 0));
            let detail = reopened.session_detail(&rows.sessions[0].id).unwrap();
            assert_eq!(detail.requests[0].method.as_deref(), Some("CONNECT"));
            assert_eq!(detail.terminal_state, "completed");
            if excluded {
                assert!(detail.requests.iter().all(|head| head.headers.is_empty()));
                assert!(
                    detail
                        .route_selection
                        .as_deref()
                        .unwrap()
                        .starts_with("process-bypass-tunnel:")
                );
            }
            let transport = &detail.performance.transports[0];
            assert_eq!(
                transport.tunnel_destination.as_deref(),
                Some(destination.to_string().as_str())
            );
            assert_eq!(transport.bytes_read, Some(3));
            assert_eq!(transport.bytes_written, Some(3));
            assert!(
                detail
                    .performance
                    .protocols
                    .iter()
                    .any(|protocol| protocol.boundary == "client-request"
                        && protocol.version == "HTTP/1.1")
            );
        }
    }

    #[tokio::test]
    async fn process_policy_publication_is_ordered_with_startup_and_persistence() {
        use transmog_core::process_inspection::{ProcessInspectionMode, ProcessInspectionPolicy};

        let root = tempfile::tempdir().unwrap();
        let settings_dir = root.path().join("settings");
        let app = crate::Application::new(crate::AppConfig {
            product_state_path: Some(settings_dir.join("preferences")),
            ..Default::default()
        })
        .unwrap();
        let original = app.product_state();
        let baseline = original.preferences.process_inspection.clone();
        let mut settings = original;
        settings.preferences.process_inspection = ProcessInspectionPolicy {
            mode: ProcessInspectionMode::Only,
            include: vec!["chrome.exe".into()],
            exclude: vec![],
        };
        app.save_product_state_with_process_inspection(settings, &baseline)
            .unwrap();
        let saved = app.product_state();
        let host = Arc::new(DelayedHost {
            entered: tokio::sync::Notify::new(),
            release: (Mutex::new(false), Condvar::new()),
        });
        let worker_app = app.clone();
        let worker_host = host.clone();
        let start = tokio::spawn(async move {
            worker_app
                .start_https_tunnels(
                    ProxyStartRequest {
                        ca_certificate_path: "/missing/ca.pem".into(),
                        ca_private_key_path: "/missing/ca.key".into(),
                        ..Default::default()
                    },
                    Some(worker_host),
                )
                .await
        });
        host.entered.notified().await;
        assert!(!app.product_state().preferences.decrypt_https);
        let mut during_start = saved.clone();
        during_start.preferences.decrypt_https = true;
        during_start.preferences.process_inspection = ProcessInspectionPolicy {
            mode: ProcessInspectionMode::Except,
            include: vec![],
            exclude: vec!["helper.exe".into()],
        };
        let error = app
            .save_product_state_with_process_inspection(
                during_start.clone(),
                &saved.preferences.process_inspection,
            )
            .unwrap_err();
        assert!(error.retryable);
        assert!(!app.product_state().preferences.decrypt_https);
        *host.release.0.lock().unwrap() = true;
        host.release.1.notify_one();
        let status = start.await.unwrap().unwrap();
        assert_eq!(
            status.process_inspection,
            saved.preferences.process_inspection
        );
        assert_eq!(status.https_decryption, Some(false));
        during_start.preferences.decrypt_https = false;
        let updated = app
            .save_product_state_with_process_inspection(
                during_start,
                &saved.preferences.process_inspection,
            )
            .unwrap();
        assert_eq!(
            app.status().process_inspection,
            updated.preferences.process_inspection
        );
        assert_eq!(app.status().https_decryption, Some(false));
        // A failed durable write must leave the effective runtime policy intact.
        std::fs::remove_dir_all(&settings_dir).unwrap();
        std::fs::write(&settings_dir, "blocked").unwrap();
        let mut failed = updated.clone();
        failed.preferences.process_inspection = baseline;
        assert!(
            app.save_product_state_with_process_inspection(
                failed,
                &updated.preferences.process_inspection
            )
            .is_err()
        );
        assert_eq!(
            app.status().process_inspection,
            updated.preferences.process_inspection
        );
        app.shutdown().await.unwrap();
        assert!(!root.path().join("ca.pem").exists());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // Exercise live settings, run identity, capture continuity and all failure boundaries together.
    async fn live_https_settings_preserve_recording_and_custom_certificate_paths() {
        let root = tempfile::tempdir().unwrap();
        let app = crate::Application::new(crate::AppConfig {
            product_state_path: Some(root.path().join("settings/preferences")),
            ..Default::default()
        })
        .unwrap();
        let mut initial = app.product_state();
        initial.preferences.configure_system_proxy = false;
        app.save_product_state(initial).unwrap();
        let request = ProxyStartRequest {
            ca_certificate_path: root.path().join("custom.pem"),
            ca_private_key_path: root.path().join("custom.key"),
            ..Default::default()
        };
        app.start_https_tunnels(request.clone(), None)
            .await
            .unwrap();
        let listener = app.status().listener;
        let capture_path = root.path().join("live.tmcap");
        app.start_capture(crate::CaptureStartRequest {
            password: None,
            include_network_context: false,
            path: capture_path.clone(),
            max_file_bytes: u64::MAX,
            retain_body_samples: true,
            redact_sensitive_headers: false,
        })
        .await
        .unwrap();
        let fallback = ProxyStartRequest {
            ca_certificate_path: root.path().join("wrong.pem"),
            ca_private_key_path: root.path().join("wrong.key"),
            ..Default::default()
        };
        let mut enabled = app.product_state();
        enabled.preferences.decrypt_https = true;
        // This integration setting applies on a later start; the current run stays manual.
        enabled.preferences.configure_system_proxy = true;
        let error = app
            .save_product_settings_with_https_validation(
                enabled.clone(),
                None,
                Some(false),
                &fallback,
                |_, _, _| panic!("missing CA reached trust validation"),
            )
            .unwrap_err();
        assert!(error.message.contains("Settings → Connection"));
        assert!(!app.product_state().preferences.decrypt_https);
        assert_eq!(app.status().https_decryption, Some(false));
        assert!(app.proxy_certificate.lock().unwrap().is_none());
        let ca = CaCreateRequest {
            certificate_path: request.ca_certificate_path.clone(),
            private_key_path: request.ca_private_key_path.clone(),
            common_name: "Live HTTPS settings CA".into(),
            validity_days: 2,
        };
        create_fixture_ca(ca.clone()).await;
        let rejected = app
            .save_product_settings_with_https_validation(
                enabled.clone(),
                None,
                Some(false),
                &fallback,
                |thumbprint, integrated, actual| {
                    assert_eq!(thumbprint.len(), 64);
                    assert!(
                        !integrated,
                        "draft integration choice replaced the active run"
                    );
                    assert_eq!(actual.ca_certificate_path, request.ca_certificate_path);
                    Err("Trust the interception certificate first.".into())
                },
            )
            .unwrap_err();
        assert!(
            rejected
                .message
                .contains("Trust the interception certificate")
        );
        assert!(!app.product_state().preferences.decrypt_https);
        assert_eq!(app.status().https_decryption, Some(false));
        assert!(app.proxy_certificate.lock().unwrap().is_none());
        app.save_product_settings_with_https_validation(
            enabled,
            None,
            Some(false),
            &fallback,
            |_, integrated, actual| {
                assert!(!integrated);
                assert_eq!(actual.ca_private_key_path, request.ca_private_key_path);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(app.status().https_decryption, Some(true));
        assert!(app.proxy_certificate.lock().unwrap().is_some());
        let stale = app.product_state();
        std::fs::remove_file(&request.ca_certificate_path).unwrap();
        std::fs::remove_file(&request.ca_private_key_path).unwrap();
        let mut disabled = stale.clone();
        disabled.preferences.decrypt_https = false;
        app.save_product_settings_with_https_validation(
            disabled,
            None,
            Some(true),
            &fallback,
            |_, _, _| panic!("disabling inspected certificate material"),
        )
        .unwrap();
        assert_eq!(app.status().https_decryption, Some(false));
        assert!(app.proxy_certificate.lock().unwrap().is_none());
        app.save_product_settings_with_https_validation(
            stale,
            None,
            Some(true),
            &fallback,
            |_, _, _| panic!("stale unchanged choice reloaded certificate material"),
        )
        .unwrap();
        assert!(!app.product_state().preferences.decrypt_https);
        assert_eq!(app.status().https_decryption, Some(false));
        create_fixture_ca(ca).await;
        let mut headless_enabled = app.product_state();
        headless_enabled.preferences.decrypt_https = true;
        app.save_product_state(headless_enabled).unwrap();
        assert_eq!(app.status().https_decryption, Some(true));
        assert_eq!(app.status().listener, listener);
        assert!(
            matches!(app.capture_status(), crate::CaptureReadModel::Active { ref path, .. } if path == &capture_path)
        );
        assert!(
            matches!(app.stop_capture().await.unwrap(), crate::CaptureReadModel::Sealed { ref path, .. } if path == &capture_path)
        );
        app.shutdown().await.unwrap();
        let reopened = crate::Application::new(crate::AppConfig {
            product_state_path: Some(root.path().join("settings/preferences")),
            ..Default::default()
        })
        .unwrap();
        assert!(reopened.product_state().preferences.decrypt_https);
    }

    #[tokio::test]
    async fn live_https_settings_require_trust_for_the_owned_host_integration() {
        let root = tempfile::tempdir().unwrap();
        let app = crate::Application::new(crate::AppConfig::default()).unwrap();
        let ca = CaCreateRequest {
            certificate_path: root.path().join("ca.pem"),
            private_key_path: root.path().join("ca.key"),
            common_name: "Integrated live HTTPS CA".into(),
            validity_days: 2,
        };
        create_fixture_ca(ca.clone()).await;
        let request = ProxyStartRequest {
            ca_certificate_path: ca.certificate_path,
            ca_private_key_path: ca.private_key_path,
            ..Default::default()
        };
        let host = Arc::new(DelayedHost {
            entered: tokio::sync::Notify::new(),
            release: (Mutex::new(true), Condvar::new()),
        });
        app.start_https_tunnels(request.clone(), Some(host))
            .await
            .unwrap();
        let mut enabled = app.product_state();
        enabled.preferences.decrypt_https = true;
        enabled.preferences.configure_system_proxy = false;
        assert!(
            app.save_product_settings_with_https_validation(
                enabled,
                None,
                Some(false),
                &request,
                |_, integrated, _| {
                    assert!(
                        integrated,
                        "draft manual-routing setting bypassed active trust validation"
                    );
                    Err("The active run requires a trusted interception certificate.".into())
                }
            )
            .is_err()
        );
        assert!(!app.product_state().preferences.decrypt_https);
        assert_eq!(app.status().https_decryption, Some(false));
        app.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn live_https_settings_publish_nothing_after_a_failed_durable_save() {
        let root = tempfile::tempdir().unwrap();
        let settings_dir = root.path().join("settings");
        let app = crate::Application::new(crate::AppConfig {
            product_state_path: Some(settings_dir.join("preferences")),
            ..Default::default()
        })
        .unwrap();
        let ca = CaCreateRequest {
            certificate_path: root.path().join("custom.pem"),
            private_key_path: root.path().join("custom.key"),
            common_name: "Failed settings save CA".into(),
            validity_days: 2,
        };
        create_fixture_ca(ca.clone()).await;
        app.start_https_tunnels(
            ProxyStartRequest {
                ca_certificate_path: ca.certificate_path,
                ca_private_key_path: ca.private_key_path,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let listener = app.status().listener;
        std::fs::remove_dir_all(&settings_dir).unwrap();
        std::fs::write(settings_dir, "blocked").unwrap();
        let mut enabled = app.product_state();
        enabled.preferences.decrypt_https = true;
        assert!(app.save_product_state(enabled).is_err());
        assert!(!app.product_state().preferences.decrypt_https);
        assert_eq!(app.status().https_decryption, Some(false));
        assert_eq!(app.status().listener, listener);
        assert!(app.proxy_certificate.lock().unwrap().is_none());
        app.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn invalid_interception_ca_blocks_start_and_live_enable_but_allows_tunnels() {
        use boring::{
            asn1::Asn1Time,
            hash::MessageDigest,
            pkey::PKey,
            x509::{
                X509,
                extension::{BasicConstraints, KeyUsage},
            },
        };
        let root = tempfile::tempdir().unwrap();
        let request = ProxyStartRequest {
            ca_certificate_path: root.path().join("ca.pem"),
            ca_private_key_path: root.path().join("ca.key"),
            ..Default::default()
        };
        let ca = ProxyCa::generate("Preparation test CA", 2).unwrap();
        let leaf = ca
            .issue(
                transmog_tls::EndpointIdentity::parse("example.test").unwrap(),
                1,
            )
            .unwrap();
        let key_pem = ca.private_key_pem_pkcs8().unwrap();
        let key = PKey::private_key_from_pem(&key_pem).unwrap();
        let mut expired = X509::builder().unwrap();
        expired.set_version(2).unwrap();
        expired
            .set_serial_number(ca.certificate().serial_number())
            .unwrap();
        expired
            .set_subject_name(ca.certificate().subject_name())
            .unwrap();
        expired
            .set_issuer_name(ca.certificate().subject_name())
            .unwrap();
        expired.set_pubkey(&key).unwrap();
        expired
            .set_not_before(&Asn1Time::from_unix(1).unwrap())
            .unwrap();
        expired
            .set_not_after(&Asn1Time::from_unix(2).unwrap())
            .unwrap();
        expired
            .append_extension(
                BasicConstraints::new()
                    .critical()
                    .ca()
                    .build()
                    .unwrap()
                    .as_ref(),
            )
            .unwrap();
        expired
            .append_extension(KeyUsage::new().key_cert_sign().build().unwrap().as_ref())
            .unwrap();
        expired.sign(&key, MessageDigest::sha256()).unwrap();

        let application = crate::Application::new(crate::AppConfig::default()).unwrap();
        for (certificate, key, reason) in [
            (leaf.certificate, leaf.private_key, "certificate authority"),
            (expired.build(), key, "expired"),
        ] {
            std::fs::write(&request.ca_certificate_path, certificate.to_pem().unwrap()).unwrap();
            std::fs::write(
                &request.ca_private_key_path,
                key.private_key_to_pem_pkcs8().unwrap(),
            )
            .unwrap();
            let error = application
                .start_proxy(request.clone(), None)
                .await
                .expect_err(reason);
            assert_eq!(error.category, ErrorCategory::InvalidInput);
            assert!(error.message.contains(reason));
            assert_eq!(application.status().lifecycle, crate::AppLifecycle::Stopped);
            assert!(application.status().listener.is_none());
            assert!(application.product_state().preferences.decrypt_https);
            assert!(
                validate_ca_private_key(&request.ca_certificate_path, &request.ca_private_key_path)
                    .is_err()
            );
            assert!(prepare_https_interception(&request).is_err());
        }

        let status = application
            .start_https_tunnels(request, None)
            .await
            .unwrap();
        assert_eq!(status.lifecycle, crate::AppLifecycle::Running);
        assert_eq!(status.https_decryption, Some(false));
        assert!(!application.product_state().preferences.decrypt_https);
        application.shutdown().await.unwrap();
    }
}
