//! Runtime orchestration with safe listener defaults.

use std::{
    borrow::Cow,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use transmog_core::RequestHead;
use transmog_core::intercept::HookLimits;

use thiserror::Error;

mod activity;
mod provider;
mod proxy;
mod streams;

pub use activity::ProxyActivity;

pub use provider::{
    AtomicRuntimeIdGenerator, RuntimeClock, RuntimeIdGenerator, RuntimeIdKind, SystemRuntimeClock,
};
pub use proxy::{
    ExchangeEvidence, PreparedNetworkProfile, ProxyComponents, ProxyConfig, ProxyControl,
    ProxyRuntimeError, ProxyServer, RouteAttemptEvidence, WebSocketSessionEvidence,
    WebSocketSessionOutcome, client_requested_http1_close,
};
pub use transmog_client_identity::{
    ClientIdentityResolver, SystemClientIdentityResolver, current_process_identity,
    process_instance_id,
};

/// Process birth identity captured at downstream connection admission.
#[derive(Clone, Debug)]
pub struct ClientProcessInstance(
    /// PID qualified by the observed birth identity.
    pub std::sync::Arc<str>,
);

/// Exact downstream HTTP version, including the minor version for HTTP/1.
#[derive(Clone, Copy, Debug)]
pub struct ClientHttpVersion(
    /// Observed protocol token, such as `HTTP/1.0`.
    pub &'static str,
);

/// The upstream response body was known to be empty when its head arrived.
pub struct UpstreamResponseEndedAtHeaders;

/// The local downstream transport supports deliberately body-bearing test responses.
pub struct BreakpointTestResponseAllowed;

/// A breakpoint explicitly selected test delivery for this response status.
pub struct BreakpointTestResponse {
    status: u16,
    inherited_validators: transmog_core::HeaderBlock,
}

impl BreakpointTestResponse {
    /// Tracks the validators that belonged to the original response.
    pub fn new(status: u16, original_headers: &transmog_core::HeaderBlock) -> Self {
        let inherited_validators = transmog_core::HeaderBlock::from_fields(
            original_headers
                .iter()
                .filter(|header| header.name_eq("etag") || header.name_eq("last-modified"))
                .cloned()
                .collect(),
        );
        Self {
            status,
            inherited_validators,
        }
    }

    fn remove_inherited_validators(&self, headers: &mut transmog_core::HeaderBlock) {
        if self.inherited_validators.iter().next().is_some() {
            *headers = transmog_core::HeaderBlock::from_fields(
                headers
                    .iter()
                    .filter(|field| {
                        !["etag", "last-modified"].iter().any(|name| {
                            field.name_eq(name)
                                && self
                                    .inherited_validators
                                    .values(name)
                                    .any(|value| value == field.value())
                        })
                    })
                    .cloned()
                    .collect(),
            );
        }
    }
}

/// Application policy for masking retained HTTP credential headers.
#[derive(Debug)]
pub struct SensitiveHeaderRedaction(AtomicU64);

impl Default for SensitiveHeaderRedaction {
    fn default() -> Self {
        Self(AtomicU64::new(1))
    }
}

impl SensitiveHeaderRedaction {
    /// Updates the policy and advances its revision if the setting changed.
    pub fn set_enabled(&self, enabled: bool) {
        let _ = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |revision| {
                (Self::redacts(revision) != enabled).then_some(revision.wrapping_add(1))
            });
    }

    /// Whether newly retained credential header values are masked.
    pub fn enabled(&self) -> bool {
        Self::redacts(self.revision())
    }

    fn revision(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    const fn redacts(revision: u64) -> bool {
        revision % 2 == 1
    }
}

/// Exchange-local request evidence enabled by the live breakpoint controller.
pub struct BreakpointSentRequest {
    head: OnceLock<(RequestHead, u64)>,
    redact_sensitive: Arc<SensitiveHeaderRedaction>,
}

impl BreakpointSentRequest {
    /// Enables the snapshot using the same redaction policy as live Traffic.
    pub fn new(redact_sensitive: Arc<SensitiveHeaderRedaction>) -> Self {
        Self {
            head: OnceLock::new(),
            redact_sensitive,
        }
    }

    /// Returns the observed upstream request head, if the exchange reached that boundary.
    pub fn head(&self) -> Option<Cow<'_, RequestHead>> {
        let (head, revision) = self.head.get()?;
        // Traffic observes this boundary asynchronously. Mask the copy if a preference
        // change could have caused Traffic to redact its copy while the response was pending.
        if !SensitiveHeaderRedaction::redacts(*revision)
            && *revision != self.redact_sensitive.revision()
        {
            let mut head = head.clone();
            head.headers.redact_sensitive();
            return Some(Cow::Owned(head));
        }
        Some(Cow::Borrowed(head))
    }

    fn record(&self, head: &RequestHead) {
        self.head.get_or_init(|| {
            let revision = self.redact_sensitive.revision();
            let mut head = head.clone();
            if SensitiveHeaderRedaction::redacts(revision) {
                head.headers.redact_sensitive();
            }
            (head, revision)
        });
    }
}

/// The interactive breakpoint generated the exchange's local reply.
pub struct BreakpointLocalResponse;

pub use transmog_network::{HappyEyeballsConfig, HappyEyeballsConfigError};

/// Network exposure configuration.
#[derive(Clone, Debug)]
pub struct ListenerConfig {
    /// Address for the explicit proxy listener.
    pub listen_addr: SocketAddr,
    /// Must be explicitly true before a non-loopback bind is accepted.
    pub allow_remote_clients: bool,
}

/// Complete runtime policy for the explicit proxy.
#[derive(Clone, Debug)]
pub struct RuntimeLimits {
    /// Maximum request-body bytes accepted by streaming and buffered adapters.
    pub max_request_body_bytes: usize,
    /// Maximum request bytes materialized by non-streaming adapters.
    pub max_buffered_request_body_bytes: usize,
    /// Maximum response-body bytes accepted by streaming and buffered adapters.
    pub max_response_body_bytes: usize,
    /// Maximum bytes accepted from an application-owned streaming local response.
    pub max_local_response_body_bytes: usize,
    /// Maximum body frames queued between independently scheduled adapters.
    pub body_channel_capacity: usize,
    /// Maximum simultaneous downstream TCP connections.
    pub max_connections: usize,
    /// Maximum concurrent streams advertised on each downstream HTTP/2 connection.
    pub max_h2_streams: u32,
    /// Maximum number of fields accepted in one downstream HTTP/1 header block.
    pub max_header_count: usize,
    /// Maximum downstream header-buffer or HTTP/2 header-list bytes.
    pub max_header_bytes: usize,
    /// Maximum time allowed to receive a complete downstream HTTP/1 header block.
    pub header_read_timeout: std::time::Duration,
    /// Maximum idle gap while receiving any request or response body frame.
    pub body_idle_timeout: std::time::Duration,
    /// Maximum duration of a downstream TLS handshake.
    pub tls_handshake_timeout: std::time::Duration,
    /// Total grace period for physical connection cleanup after shutdown begins.
    pub shutdown_timeout: std::time::Duration,
    /// Maximum duration of one route-selector call.
    pub route_selection_timeout: std::time::Duration,
    /// Maximum duration allowed for an application-owned upstream attempt.
    pub application_upstream_timeout: std::time::Duration,
    /// Maximum generated leaf certificates retained in memory.
    pub leaf_cache_capacity: usize,
    /// Generated leaf validity in days.
    pub leaf_validity_days: u32,
    /// Hook callback concurrency and deadline policy.
    pub hooks: HookLimits,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_request_body_bytes: 4 * 1024 * 1024,
            max_buffered_request_body_bytes: 32 * 1024 * 1024,
            max_response_body_bytes: 16 * 1024 * 1024,
            max_local_response_body_bytes: 1024 * 1024 * 1024,
            body_channel_capacity: 8,
            max_connections: 1_024,
            max_h2_streams: 128,
            max_header_count: 128,
            max_header_bytes: 64 * 1024,
            header_read_timeout: std::time::Duration::from_secs(15),
            body_idle_timeout: std::time::Duration::from_secs(30),
            tls_handshake_timeout: std::time::Duration::from_secs(10),
            shutdown_timeout: std::time::Duration::from_secs(10),
            route_selection_timeout: std::time::Duration::from_secs(5),
            application_upstream_timeout: std::time::Duration::from_secs(30),
            leaf_cache_capacity: 1_024,
            leaf_validity_days: 2,
            hooks: HookLimits::default(),
        }
    }
}

impl Default for ListenerConfig {
    fn default() -> Self {
        Self {
            listen_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            allow_remote_clients: false,
        }
    }
}

impl ListenerConfig {
    /// Rejects accidental remote exposure.
    ///
    /// # Errors
    ///
    /// Returns [`ListenerConfigError`] for a non-loopback address unless
    /// `allow_remote_clients` explicitly acknowledges the exposure.
    pub fn validate(&self) -> Result<(), ListenerConfigError> {
        if !self.listen_addr.ip().is_loopback() && !self.allow_remote_clients {
            return Err(ListenerConfigError::RemoteBindRequiresOptIn(
                self.listen_addr,
            ));
        }
        Ok(())
    }
}

/// Unsafe listener configuration.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum ListenerConfigError {
    /// Non-loopback listener without explicit acknowledgement.
    #[error("remote listen address {0} requires allow_remote_clients=true")]
    RemoteBindRequiresOptIn(SocketAddr),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_request_masks_credentials_after_a_privacy_change() {
        let privacy = Arc::new(SensitiveHeaderRedaction::default());
        privacy.set_enabled(false);
        let sent = BreakpointSentRequest::new(Arc::clone(&privacy));
        let head = RequestHead {
            method: "GET".to_owned(),
            target: transmog_core::Target {
                scheme: "http".to_owned(),
                authority: "example.test".to_owned(),
                host: "example.test".to_owned(),
                port: 80,
                path: "/".to_owned(),
                query: None,
            },
            headers: transmog_core::HeaderBlock::from_fields(vec![
                transmog_core::HeaderField::try_new("Authorization", "fixture").unwrap(),
            ]),
            source_version: transmog_core::HttpLegVersion::Http1,
        };
        sent.record(&head);
        privacy.set_enabled(false);
        assert_eq!(
            sent.head().unwrap().headers.iter().next().unwrap().value(),
            b"fixture"
        );

        privacy.set_enabled(true);
        privacy.set_enabled(false);
        let head = sent.head().unwrap();
        let authorization = head.headers.iter().next().unwrap();
        assert!(authorization.is_redacted());
        assert_eq!(authorization.original_value_bytes(), Some(7));
        assert_eq!(authorization.value(), b"");
    }

    #[test]
    fn loopback_is_default_and_remote_requires_opt_in() {
        assert!(ListenerConfig::default().validate().is_ok());
        let proxy = ProxyConfig::default();
        assert_eq!(
            proxy.happy_eyeballs.attempt_delay(),
            std::time::Duration::from_millis(250)
        );
        let remote = ListenerConfig {
            listen_addr: "0.0.0.0:8080".parse().unwrap(),
            allow_remote_clients: false,
        };
        assert!(matches!(
            remote.validate(),
            Err(ListenerConfigError::RemoteBindRequiresOptIn(_))
        ));
    }
}
