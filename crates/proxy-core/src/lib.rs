#![deny(missing_docs)]

//! Protocol-neutral data model, interception engine, and translation policy.
//!
//! Stable APIs in this crate deliberately do not expose Hyper or quiche types.

mod body;
/// Explicit authorization policies for server-requested TLS client certificates.
pub mod client_authentication;
/// Outbound connection partition and protocol admission policies.
pub mod connection_policy;
mod extensions;
mod header;
pub mod intercept;
mod message;
pub mod network_profile;
/// Bounded, immutable, redacted lifecycle observation.
pub mod observe;
/// Measured local timings and physical transport facts.
pub mod performance;
mod policy;
/// Caller-process selection for inspection, independent of traffic authorization.
pub mod process_inspection;
mod protocol;
pub mod route;
mod session;
pub mod stream;
mod task;
mod tls_evidence;
mod translation;
pub mod upstream;

pub use body::{
    BodyChannelClosed, BodyFrame, BodyLimitError, BodyStream, BodyStreamError, BodyStreamSender,
    BoundedBodyBuffer, content_type_charset, decode_body_text,
};
pub use extensions::ExchangeExtensions;
pub use header::{HeaderBlock, HeaderError, HeaderField, SENSITIVE_HEADER_NAMES};
pub use message::{
    CanonicalRequest, CanonicalResponse, LocalStreamingResponse, RequestHead, ResponseHead,
    StreamingRequest, StreamingResponse, Target,
};
pub use policy::{FallbackDecision, Replayability, RoutePolicy};
pub use protocol::{HttpLegVersion, TlsSummary, VerificationResult};
pub use session::{ClientIdentity, ConnectionId, SessionId, SessionMetadata, StreamId};
pub use tls_evidence::{
    AlpsEvidence, Http2AlpsEvidence, Http3AlpsEvidence, PublicCertificate, TlsEvidence,
};
pub use translation::{
    BodySemantics, MessageKind, TranslationError, TranslationOptions, body_semantics,
    connection_nominations, prepare_headers,
};
