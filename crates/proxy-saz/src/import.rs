use std::{
    collections::{BTreeMap, HashSet},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
};

use http::{Uri, uri::Authority};
use quick_xml::{
    Reader, XmlVersion,
    events::{BytesStart, Event},
};
use transmog_core::{
    HeaderBlock, HeaderField, HttpLegVersion, PublicCertificate, RequestHead, ResponseHead, Target,
};
use zip::{CompressionMethod, ZipArchive};

use crate::SazError;

pub(crate) const MAX_CAPTURED_HEADER_FIELDS: usize = 1024;
pub(crate) const GENERATED_UI_COMMENT_FLAG: &str = "x-transmog-ui-comment-note";
const MAX_ANNOTATION_BYTES: usize = 4096;
pub(crate) const ANNOTATION_FLAGS: [&str; 6] = [
    "ui-comments",
    "ui-hide",
    "ui-color",
    "ui-backcolor",
    "ui-bold",
    "ui-italic",
];
const MAX_CONVENTIONAL_FRAMING_BYTES: usize = "Content-Length: 18446744073709551615\r\n".len();

/// Finite bounds for an untrusted session archive.
#[derive(Clone, Copy, Debug)]
pub struct SazImportLimits {
    /// Maximum compressed input length.
    pub max_archive_bytes: u64,
    /// Maximum metadata-indexed sessions.
    pub max_sessions: usize,
    /// Maximum ZIP members, including unrecognized members.
    pub max_members: usize,
    /// Maximum central-directory bytes before ZIP parsing can allocate its index.
    pub max_directory_bytes: u64,
    /// Maximum uncompressed member size.
    pub max_member_bytes: u64,
    /// Maximum sum of declared uncompressed member sizes.
    pub max_total_bytes: u64,
    /// Maximum HTTP head length before its body.
    pub max_head_bytes: usize,
    /// Maximum total retained heads and per-session metadata in the index.
    pub max_index_bytes: usize,
    /// Maximum XML or namespaced JSON metadata length.
    pub max_metadata_bytes: usize,
}

impl SazImportLimits {
    /// Allow local archives up to the limits of ZIP and the platform.
    #[must_use]
    pub const fn format_maximum() -> Self {
        Self {
            max_archive_bytes: u64::MAX,
            max_sessions: usize::MAX,
            max_members: usize::MAX,
            max_directory_bytes: u64::MAX,
            max_member_bytes: u64::MAX,
            max_total_bytes: u64::MAX,
            max_head_bytes: usize::MAX,
            max_index_bytes: usize::MAX,
            max_metadata_bytes: usize::MAX,
        }
    }
}

impl Default for SazImportLimits {
    fn default() -> Self {
        Self {
            max_archive_bytes: 4 * 1024 * 1024 * 1024,
            max_sessions: 100_000,
            max_members: 500_000,
            max_directory_bytes: 64 * 1024 * 1024,
            max_member_bytes: 1024 * 1024 * 1024,
            max_total_bytes: 8 * 1024 * 1024 * 1024,
            max_head_bytes: 1024 * 1024,
            max_index_bytes: 256 * 1024 * 1024,
            max_metadata_bytes: 4 * 1024 * 1024,
        }
    }
}

/// Lazy body location inside one immutable ZIP member.
#[derive(Clone, Debug)]
pub struct ArchiveBody {
    /// Central-directory member index.
    pub member: usize,
    /// Exact byte offset immediately after the HTTP head.
    pub offset: u64,
    /// Remaining member bytes, before removing HTTP chunk framing.
    pub wire_bytes: u64,
    /// Whether the stored body uses HTTP chunk framing.
    pub chunked: bool,
    /// Compression layers still applied after removing chunk framing.
    pub transfer_codings: Vec<&'static str>,
    /// The saved transfer coding cannot be interpreted as an entity body.
    pub unsupported_transfer: bool,
    /// Whether source metadata explicitly declares omitted body bytes.
    pub dropped: bool,
    /// Stored bytes eligible for prefix verification, including any chunk framing.
    /// The copy operation returns the verified entity length without framing.
    pub stored_prefix_bytes: Option<u64>,
}

/// Parsed head with original bytes and a body which has not been materialized.
#[derive(Clone, Debug)]
pub struct ArchiveMessage {
    /// Original start line, including the source protocol and response reason.
    pub start_line: String,
    /// Ordered, duplicate-preserving header fields.
    pub headers: HeaderBlock,
    /// Recorded HTTP/2 or HTTP/3 control fields, separate from ordinary headers.
    pub pseudo_headers: BTreeMap<String, String>,
    /// Complete original head, including its terminal empty line.
    pub raw_head: Vec<u8>,
    /// Lazy original body reference.
    pub body: ArchiveBody,
}

impl ArchiveMessage {
    /// Resolves a captured request target, including classic origin-form SAZ.
    ///
    /// # Errors
    /// Returns malformed methods, targets, protocols, or ambiguous Host fields.
    pub fn request_head(&self, metadata: &ArchiveMetadata) -> Result<RequestHead, SazError> {
        let parts = self.start_line.split_ascii_whitespace().collect::<Vec<_>>();
        if parts.len() != 3 || http::Method::from_bytes(parts[0].as_bytes()).is_err() {
            return Err(SazError::InvalidArchive);
        }
        let protocol = protocol(parts[2])?;
        let target = if self.pseudo_headers.is_empty() {
            self.classic_target(parts[0], parts[1], metadata)?
        } else {
            self.modern_target(parts[0], parts[1], metadata)?
        };
        let mut headers = self.headers.clone();
        if metadata.flag(crate::metadata::GENERATED_HOST, 4) == Some("true") {
            if !self.valid_generated_host(parts[0], parts[1], parts[2], &target) {
                return Err(SazError::InvalidArchive);
            }
            headers.remove_all("host");
        }
        Ok(RequestHead {
            method: parts[0].into(),
            target,
            headers,
            source_version: protocol,
        })
    }

    fn valid_generated_host(
        &self,
        method: &str,
        wire_target: &str,
        version: &str,
        target: &Target,
    ) -> bool {
        let asterisk = method == "OPTIONS" && wire_target == "*";
        let valid_version = version == "HTTP/1.1" || asterisk && version == "HTTP/1.0";
        let projected = asterisk
            || if method == "CONNECT" {
                wire_target
                    .parse::<Authority>()
                    .is_ok_and(|authority| authority.port_u16().is_some())
            } else {
                wire_target.starts_with("http://") || wire_target.starts_with("https://")
            };
        valid_version
            && projected
            && self
                .raw_head
                .split(|&byte| byte == b'\n')
                .nth(1)
                .is_some_and(|line| {
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    line.get(..6)
                        .is_some_and(|name| name.eq_ignore_ascii_case(b"Host: "))
                        && line.get(6..) == Some(target.authority.as_bytes())
                })
    }

    fn classic_target(
        &self,
        method: &str,
        request_target: &str,
        metadata: &ArchiveMetadata,
    ) -> Result<Target, SazError> {
        let address =
            if request_target.starts_with("http://") || request_target.starts_with("https://") {
                request_target.to_owned()
            } else if method == "CONNECT" {
                format!("https://{request_target}/")
            } else {
                let hosts = self.headers.values("host").collect::<Vec<_>>();
                let asterisk = method == "OPTIONS" && request_target == "*";
                if hosts.len() != 1 || !(request_target.starts_with('/') || asterisk) {
                    return Err(SazError::InvalidArchive);
                }
                let host = std::str::from_utf8(hosts[0]).map_err(|_| SazError::InvalidArchive)?;
                let scheme = metadata.recorded_scheme().ok_or(SazError::InvalidArchive)?;
                if asterisk {
                    let target = asterisk_target(scheme, host)?;
                    if let Some(authority) =
                        metadata.flag(crate::metadata::ASTERISK_AUTHORITY, usize::MAX)
                        && let Ok(original) = asterisk_target(scheme, authority)
                        && same_host(&target.host, &original.host)
                        && target.port == original.port
                    {
                        return Ok(original);
                    }
                    return Ok(target);
                }
                format!("{scheme}://{host}{request_target}")
            };
        parse_target(&address)
    }

    fn modern_target(
        &self,
        method: &str,
        request_target: &str,
        metadata: &ArchiveMetadata,
    ) -> Result<Target, SazError> {
        let pseudo = |name| self.pseudo_headers.get(name).map(String::as_str);
        let extended_websocket = method == "CONNECT" && pseudo(":protocol") == Some("websocket");
        if pseudo(":method").is_some_and(|value| value != method)
            || pseudo(":protocol").is_some()
                && (!extended_websocket
                    || [":scheme", ":authority", ":path"]
                        .iter()
                        .any(|name| pseudo(name).is_none()))
            || request_target.contains('#')
            || pseudo(":path").is_some_and(|value| value.contains('#'))
            || (request_target == "*" && pseudo(":path").is_some_and(|value| value != "*"))
        {
            return Err(SazError::InvalidArchive);
        }
        let recorded = if request_target.starts_with('/') || request_target == "*" {
            None
        } else {
            Some(self.classic_target(method, request_target, &ArchiveMetadata::default())?)
        };
        let scheme = pseudo(":scheme")
            .or_else(|| recorded.as_ref().map(|target| target.scheme.as_str()))
            .or_else(|| metadata.recorded_scheme())
            .filter(|scheme| matches!(*scheme, "http" | "https"))
            .ok_or(SazError::InvalidArchive)?;
        let mut hosts = self.headers.values("host");
        let host = hosts
            .next()
            .map(|value| std::str::from_utf8(value).map_err(|_| SazError::InvalidArchive))
            .transpose()?;
        if hosts.next().is_some() {
            return Err(SazError::InvalidArchive);
        }
        let authority = pseudo(":authority")
            .or_else(|| recorded.as_ref().map(|target| target.authority.as_str()))
            .or(host)
            .ok_or(SazError::InvalidArchive)?;
        let authority = authority
            .parse::<Authority>()
            .map_err(|_| SazError::InvalidArchive)?;
        let port = modern_authority_port(&authority, scheme)?;
        let target = if let Some(path) =
            pseudo(":path").or_else(|| (request_target == "*").then_some("*"))
        {
            if path == "*" && method == "OPTIONS" {
                asterisk_target(scheme, authority.as_str())?
            } else if !path.starts_with('/') || method == "CONNECT" && !extended_websocket {
                return Err(SazError::InvalidArchive);
            } else {
                parse_target(&format!("{scheme}://{authority}{path}"))?
            }
        } else if let Some(recorded) = &recorded {
            let mut target = parse_target(&format!("{scheme}://{authority}/"))?;
            target.path.clone_from(&recorded.path);
            target.query.clone_from(&recorded.query);
            target
        } else {
            parse_target(&format!("{scheme}://{authority}{request_target}"))?
        };
        if let Some(recorded) = &recorded {
            let recorded_authority = recorded
                .authority
                .parse::<Authority>()
                .map_err(|_| SazError::InvalidArchive)?;
            if recorded.scheme != target.scheme
                || !same_host(&recorded.host, &target.host)
                || modern_authority_port(&recorded_authority, &recorded.scheme)? != port
            {
                return Err(SazError::InvalidArchive);
            }
        }
        if host.is_some_and(|host| {
            host.parse::<Authority>().ok().is_none_or(|authority| {
                !same_host(authority.host().trim_matches(['[', ']']), &target.host)
                    || modern_authority_port(&authority, &target.scheme).ok() != Some(port)
            })
        }) {
            return Err(SazError::InvalidArchive);
        }
        Ok(target)
    }

    /// Converts an HTTP response head without losing its original start line.
    ///
    /// # Errors
    /// Returns invalid protocol or status syntax.
    pub fn response_head(&self) -> Result<ResponseHead, SazError> {
        let mut parts = self.start_line.splitn(3, ' ');
        let version = protocol(parts.next().ok_or(SazError::InvalidArchive)?)?;
        let status = parts
            .next()
            .and_then(|status| status.parse::<u16>().ok())
            .filter(|status| (100..=999).contains(status))
            .ok_or(SazError::InvalidArchive)?;
        if self
            .pseudo_headers
            .get(":status")
            .is_some_and(|value| value.len() != 3 || value.parse::<u16>().ok() != Some(status))
        {
            return Err(SazError::InvalidArchive);
        }
        Ok(ResponseHead {
            status,
            headers: self.headers.clone(),
            source_version: version,
        })
    }
}

/// Original metadata, retained as data without executing or interpreting flags.
#[derive(Clone, Debug, Default)]
pub struct ArchiveMetadata {
    /// Fiddler's documented session bit flags.
    pub bit_flags: u64,
    /// Whether conventional metadata explicitly marks the exchange as aborted.
    pub aborted: bool,
    /// Whether metadata recorded the scheme bit, rather than leaving it unknown.
    pub scheme_recorded: bool,
    /// Duplicate-free `SessionFlag` name/value pairs.
    pub flags: BTreeMap<String, String>,
    /// Original `SessionTimers` fields; missing/sentinel values stay explicit.
    pub timers: BTreeMap<String, String>,
    /// Newer `SessionMetrics` attributes and scalar element values.
    pub metrics: BTreeMap<String, String>,
    /// An optional metric scalar exceeded its per-value limit.
    pub metrics_truncated: bool,
    /// Recorded CONNECT traffic totals, separate from diagnostic text lengths.
    pub tunnel_info: BTreeMap<String, String>,
    /// Fiddler's recorded client and server socket reuse fields.
    pub pipe_info: BTreeMap<String, String>,
    /// Server certificate chain summaries, in the order supplied by Fiddler.
    pub certificate_chain: Vec<PublicCertificate>,
    /// Policy result reported by Fiddler independently of Transmog's verifier.
    pub certificate_policy_errors: Option<String>,
}

impl ArchiveMetadata {
    /// Recorded display annotations, kept as inert metadata.
    #[must_use]
    pub fn annotations(&self) -> BTreeMap<String, String> {
        self.annotations_with_limit(MAX_ANNOTATION_BYTES)
    }

    /// Restore inert display notes within the caller's annotation allowance.
    #[must_use]
    pub fn annotations_with_limit(&self, limit: usize) -> BTreeMap<String, String> {
        ANNOTATION_FLAGS
            .into_iter()
            .filter_map(|name| {
                let value = if name == "ui-comments" {
                    let value = self.flag(name, limit.saturating_mul(2).saturating_add(1))?;
                    match self.flag(GENERATED_UI_COMMENT_FLAG, MAX_ANNOTATION_BYTES) {
                        Some(note) if value == note => return None,
                        Some(note) => value
                            .strip_suffix(note)
                            .and_then(|prefix| prefix.strip_suffix(' '))
                            .unwrap_or(value),
                        None if crate::metadata::legacy_generated_comment(self, value) => {
                            return None;
                        }
                        None => value,
                    }
                } else {
                    self.flag(name, limit)?
                };
                (value.len() <= limit).then(|| (name.into(), value.into()))
            })
            .collect()
    }

    fn recorded_scheme(&self) -> Option<&'static str> {
        self.scheme_recorded.then_some(if self.bit_flags & 1 != 0 {
            "https"
        } else {
            "http"
        })
    }

    /// Returns the source pipe's explicit reuse state, when recorded.
    #[must_use]
    pub fn pipe_reuse(&self, leg: &str) -> Option<bool> {
        let (key, bit) = match leg {
            "client" => ("CltReuse", 0x8),
            "upstream" => ("Reused", 0x10),
            _ => return None,
        };
        match self.pipe_info.get(key) {
            Some(value) if value.eq_ignore_ascii_case("true") => Some(true),
            Some(value) if value.eq_ignore_ascii_case("false") => Some(false),
            _ => (self.bit_flags & bit != 0).then_some(true),
        }
    }

    /// Reports a CONNECT explicitly marked as blind in the source archive.
    #[must_use]
    pub fn blind_tunnel(&self) -> bool {
        self.bit_flags & 0x3000 == 0x1000
    }

    /// Reports a CONNECT explicitly marked as decrypting in the source archive.
    #[must_use]
    pub fn decrypting_tunnel(&self) -> bool {
        self.bit_flags & 0x3000 == 0x2000
    }

    fn index_bytes(&self) -> usize {
        let map_bytes = |fields: &BTreeMap<String, String>| {
            fields
                .iter()
                .map(|(key, value)| key.len() + value.len())
                .sum::<usize>()
        };
        map_bytes(&self.flags)
            + map_bytes(&self.timers)
            + map_bytes(&self.metrics)
            + map_bytes(&self.tunnel_info)
            + map_bytes(&self.pipe_info)
            + self
                .certificate_policy_errors
                .as_ref()
                .map_or(0, String::len)
            + self
                .certificate_chain
                .iter()
                .map(|certificate| {
                    certificate.sha256.len() + map_bytes(&certificate.recorded_fields)
                })
                .sum::<usize>()
    }

    /// Returns the source CONNECT session number when Fiddler records a reference.
    #[must_use]
    pub fn fiddler_connect_session(&self) -> Option<u64> {
        self.flag(crate::ORIGINAL_FIDDLER_CONNECT_FLAG, 20)
            .or_else(|| self.flag("reused-connect-session-id", 20))?
            .parse()
            .ok()
    }

    /// Returns the CONNECT reference in the numbering of this archive.
    #[must_use]
    pub fn archive_connect_session(&self) -> Option<u64> {
        self.flag("reused-connect-session-id", 20)?.parse().ok()
    }

    /// Returns a case-insensitively unique flag within its caller's length limit.
    #[must_use]
    pub fn flag(&self, name: &str, limit: usize) -> Option<&str> {
        let mut values = self
            .flags
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str());
        let value = values.next()?;
        (value.len() <= limit && values.all(|other| other == value)).then_some(value)
    }

    /// Reads the recorded name and PID from the conventional process flag.
    /// Missing or malformed values do not imply a process on the current host.
    pub fn client_identity(&self) -> Option<transmog_core::ClientIdentity> {
        self.client_identity_with_limits(SazImportLimits::default())
    }

    /// Reads the recorded process identity under the archive's metadata limits.
    pub fn client_identity_with_limits(
        &self,
        limits: SazImportLimits,
    ) -> Option<transmog_core::ClientIdentity> {
        let value = self
            .flags
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-processinfo"))?
            .1;
        let (name, pid) = value.rsplit_once(':')?;
        if limits.max_metadata_bytes != usize::MAX && name.len() > 4096 {
            return None;
        }
        let pid = pid.parse::<u32>().ok().filter(|pid| *pid != 0)?;
        Some(transmog_core::ClientIdentity::LocalProcess {
            pid,
            name: (!name.is_empty()).then(|| name.to_owned()),
        })
    }
}

/// One saved session with independently optional message evidence.
#[derive(Clone, Debug)]
pub struct ArchiveSession {
    /// Original archive session number, independent of viewer IDs.
    pub source_id: String,
    /// Request, if present and parseable.
    pub request: Option<ArchiveMessage>,
    /// Response, if present and parseable.
    pub response: Option<ArchiveMessage>,
    /// Optional central-directory location of the saved WebSocket frame list.
    pub websocket_member: Option<usize>,
    /// Original metadata, including latency evidence and client information.
    pub metadata: ArchiveMetadata,
    /// Bounded namespaced Transmog evidence, if provided by an extended exporter.
    pub evidence: Option<crate::SessionEvidence>,
    /// Serialized evidence bytes plus any certificate fields restored from XML.
    pub evidence_bytes: usize,
}

/// Complete observations recovered from a saved WebSocket frame list.
#[derive(Debug)]
pub struct ArchiveWebSocket {
    /// Decoded messages and control frames, in archive order.
    pub history: transmog_core::stream::StreamHistory,
    /// Fragmented messages still in progress at ZIP EOF, counted per direction.
    pub unfinished_messages: u64,
}

/// An actionable per-session issue without captured credentials or bodies.
#[derive(Clone, Debug)]
pub struct SazIssue {
    /// Original session number, or archive-wide context.
    pub source_id: String,
    /// Bounded diagnosis.
    pub message: &'static str,
}

/// Lightweight result of indexing heads and metadata without extracting bodies.
#[derive(Clone, Debug)]
pub struct SazIndex {
    /// Parsed sessions, including incomplete ones.
    pub sessions: Vec<ArchiveSession>,
    /// Missing or malformed evidence; capped independently of archive size.
    pub issues: Vec<SazIssue>,
    /// Count of issues omitted from the bounded issue list.
    pub additional_issues: usize,
    /// Optional Transmog trace context, preserved independently of this machine.
    pub trace_metadata: Option<serde_json::Value>,
    /// Original merged source records, from an extended archive.
    pub trace_sources: Vec<serde_json::Value>,
}

/// Seekable, cloneable archive handle. Its reader must clone an independent
/// cursor over the same immutable bytes. No archive member is extracted by name.
#[derive(Clone, Debug)]
pub struct SazArchive<R> {
    archive: ZipArchive<R>,
    limits: SazImportLimits,
    password: Option<transmog_capture::CapturePassword>,
}

#[derive(Default)]
struct Parts {
    request: Option<usize>,
    response: Option<usize>,
    websocket: Option<usize>,
    metadata: Option<usize>,
    evidence: Option<usize>,
}

impl<R: Read + Seek + Clone> SazArchive<R> {
    /// Opens a ZIP/ZIP64 archive using finite directory and inflated-size bounds.
    ///
    /// # Errors
    /// Returns invalid ZIPs, resource overflow, unsafe/duplicate names,
    /// encryption, or unsupported compression. Never extracts arbitrary paths.
    pub fn open(reader: R, limits: SazImportLimits) -> Result<Self, SazError> {
        Self::with_password(reader, limits, None)
    }

    /// Opens an archive with a transient password; supports `ZipCrypto` and `WinZip` AES variants.
    ///
    /// # Errors
    /// Returns missing/wrong passwords, unsupported schemes, malformed ZIPs or bounds.
    pub fn with_password(
        mut reader: R,
        limits: SazImportLimits,
        password: Option<transmog_capture::CapturePassword>,
    ) -> Result<Self, SazError> {
        if limits.max_archive_bytes == 0
            || limits.max_sessions == 0
            || limits.max_members == 0
            || limits.max_directory_bytes == 0
            || limits.max_head_bytes == 0
            || limits.max_metadata_bytes == 0
            || limits.max_member_bytes == 0
            || limits.max_total_bytes == 0
        {
            return Err(SazError::InvalidLimits);
        }
        if reader.seek(SeekFrom::End(0))? > limits.max_archive_bytes {
            return Err(SazError::ImportLimitExceeded);
        }
        check_directory_bounds(&mut reader, limits)?;
        reader.rewind()?;
        // SAZ is a ZIP file, not an embedded/self-extracting archive. Avoid
        // searching body payloads to infer an offset for prepended data.
        let mut archive = ZipArchive::with_config(
            zip::read::Config {
                archive_offset: zip::read::ArchiveOffset::Known(0),
            },
            reader,
        )?;
        if archive.len() > limits.max_members {
            return Err(SazError::ImportLimitExceeded);
        }
        // Validate the same entry identity in both ZIP header views before
        // accepting names or indexing lazy body locations from this archive.
        archive.validate_header_consistency()?;
        let mut names = HashSet::new();
        let mut total = 0_u64;
        for index in 0..archive.len() {
            let member = archive.by_index_raw(index)?;
            let name = safe_name(&member.name()?, limits.max_members == usize::MAX)?;
            if !names.insert(name) {
                return Err(SazError::UnsafeMember);
            }
            if member.encrypted() && password.is_none() {
                return Err(SazError::PasswordRequired);
            }
            if !matches!(
                member.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            ) {
                return Err(SazError::UnsupportedMember);
            }
            total = total
                .checked_add(member.size())
                .ok_or(SazError::ImportLimitExceeded)?;
            if member.size() > limits.max_member_bytes || total > limits.max_total_bytes {
                return Err(SazError::ImportLimitExceeded);
            }
        }
        Ok(Self {
            archive,
            limits,
            password,
        })
    }

    fn member(&mut self, index: usize) -> Result<zip::read::ZipFile<'_, R>, SazError> {
        let result = if let Some(password) = &self.password {
            self.archive.by_index_decrypt(index, password.bytes())
        } else {
            self.archive.by_index(index)
        };
        result.map_err(|error| match error {
            zip::result::ZipError::InvalidPassword => SazError::InvalidPassword,
            other => SazError::Zip(other),
        })
    }

    /// Indexes requests, responses and metadata with progress and cancellation.
    ///
    /// # Errors
    /// Returns archive/resource/cancellation errors. Malformed individual
    /// sessions are reported while the rest remain usable.
    #[allow(clippy::too_many_lines)]
    pub fn index(
        &mut self,
        mut progress: impl FnMut(usize, usize),
        canceled: impl Fn() -> bool,
    ) -> Result<SazIndex, SazError> {
        let mut parts: BTreeMap<u64, Parts> = BTreeMap::new();
        let mut trace_metadata = None;
        let mut trace_sources: Vec<serde_json::Value> = Vec::new();
        let mut metadata_bytes = 0_usize;
        let mut certificates = std::collections::HashMap::<String, std::sync::Arc<[u8]>>::new();
        let members = self.archive.len();
        for index in 0..members {
            if canceled() {
                return Err(SazError::Canceled);
            }
            let member = self.archive.by_index_raw(index)?;
            let name = safe_name(&member.name()?, self.limits.max_members == usize::MAX)?;
            let encrypted = member.encrypted();
            let expected = member.size();
            drop(member);
            if encrypted {
                // Verify each complete member before publishing its heads. ZIP authentication
                // covers a whole member, unlike native per-frame AEAD; no bytes are extracted.
                let bound = self.limits.max_member_bytes;
                let mut member = self.member(index)?.take(bound.saturating_add(1));
                let mut sink = std::io::sink();
                let count = copy_bounded(&mut member, &mut sink, expected, &canceled)?;
                if count > bound {
                    return Err(SazError::ImportLimitExceeded);
                }
            }
            if let Some(digest) = name
                .strip_prefix("transmog/certificates/")
                .and_then(|name| name.strip_suffix(".json"))
            {
                let bytes = self.read_metadata(index)?;
                metadata_bytes = metadata_bytes.saturating_add(bytes.len());
                if metadata_bytes > self.limits.max_index_bytes {
                    return Err(SazError::ImportLimitExceeded);
                }
                let definition: transmog_capture::CertificateDefinition =
                    serde_json::from_slice(&bytes)?;
                definition
                    .validate_for_capture(self.limits.max_metadata_bytes == usize::MAX)
                    .map_err(|_| SazError::InvalidArchive)?;
                if digest != definition.sha256
                    || certificates
                        .insert(definition.sha256, definition.der.into())
                        .is_some()
                {
                    return Err(SazError::UnsafeMember);
                }
            } else if name == "transmog/trace-metadata.json" {
                let bytes = self.read_metadata(index)?;
                metadata_bytes += bytes.len();
                trace_metadata = Some(serde_json::from_slice(&bytes)?);
            } else if name == "transmog/trace-sources.json" {
                let bytes = self.read_metadata(index)?;
                metadata_bytes += bytes.len();
                trace_sources = match serde_json::from_slice(&bytes) {
                    Ok(sources) => sources,
                    Err(_) if self.limits.max_metadata_bytes == usize::MAX => {
                        // The list wrapper must not reduce the available JSON
                        // nesting depth of a source retained from another file.
                        serde_json::from_slice::<Vec<&serde_json::value::RawValue>>(&bytes)?
                            .into_iter()
                            .map(|raw| transmog_capture::decode_trace_source(raw.get()))
                            .collect::<Result<_, _>>()?
                    }
                    Err(error) => return Err(error.into()),
                };
                if trace_sources.len() > self.limits.max_sessions {
                    return Err(SazError::ImportLimitExceeded);
                }
            } else if let Some(id) = name
                .strip_prefix("transmog/session-")
                .and_then(|name| name.strip_suffix(".json"))
                .and_then(|id| id.parse::<u64>().ok())
            {
                if parts
                    .entry(id)
                    .or_default()
                    .evidence
                    .replace(index)
                    .is_some()
                {
                    return Err(SazError::UnsafeMember);
                }
                if parts.len() > self.limits.max_sessions {
                    return Err(SazError::ImportLimitExceeded);
                }
            } else if let Some((id, kind)) = session_member(&name) {
                let session = parts.entry(id).or_default();
                let slot = match kind {
                    'c' => &mut session.request,
                    's' => &mut session.response,
                    'w' => &mut session.websocket,
                    'm' => &mut session.metadata,
                    _ => continue,
                };
                if slot.replace(index).is_some() {
                    return Err(SazError::UnsafeMember);
                }
                if parts.len() > self.limits.max_sessions {
                    return Err(SazError::ImportLimitExceeded);
                }
            }
            progress(index + 1, members + parts.len());
        }
        let count = parts.len();
        let mut result = SazIndex {
            sessions: Vec::with_capacity(count),
            issues: Vec::new(),
            additional_issues: 0,
            trace_metadata,
            trace_sources,
        };
        let mut index_bytes = metadata_bytes;
        for (position, (id, parts)) in parts.into_iter().enumerate() {
            if canceled() {
                return Err(SazError::Canceled);
            }
            let source_id = id.to_string();
            let before_evidence = index_bytes;
            let mut evidence = parts
                .evidence
                .map(|index| {
                    let bytes = self.read_metadata(index)?;
                    index_bytes = index_bytes.saturating_add(bytes.len());
                    let mut evidence: crate::SessionEvidence = serde_json::from_slice(&bytes)?;
                    if !evidence.valid(self.limits.max_metadata_bytes) {
                        return Err(SazError::InvalidArchive);
                    }
                    for certificate in evidence
                        .performance
                        .transports
                        .iter_mut()
                        .filter_map(|transport| transport.tls.as_mut())
                        .flat_map(|tls| tls.server_chain.iter_mut().chain(&mut tls.client_chain))
                    {
                        if let Some(der) = certificates.get(&certificate.sha256) {
                            certificate.der = der.clone();
                        }
                    }
                    Ok(evidence)
                })
                .transpose()?;
            if index_bytes > self.limits.max_index_bytes {
                return Err(SazError::ImportLimitExceeded);
            }
            let encoded_evidence_bytes = index_bytes - before_evidence;
            let metadata = parts
                .metadata
                .map(|index| {
                    self.read_metadata(index).and_then(|bytes| {
                        parse_metadata_with_limits(
                            &bytes,
                            self.limits.max_metadata_bytes == usize::MAX,
                        )
                    })
                })
                .transpose();
            let metadata = if let Ok(metadata) = metadata {
                metadata.unwrap_or_default()
            } else {
                issue(
                    &mut result,
                    &source_id,
                    "Session metadata could not be parsed",
                );
                ArchiveMetadata::default()
            };
            let certificate_bytes = if let Some(evidence) = &mut evidence
                && !metadata.certificate_chain.is_empty()
            {
                evidence.recover_conventional_certificate_properties(&metadata.certificate_chain)
            } else {
                0
            };
            index_bytes = index_bytes.saturating_add(certificate_bytes);
            let request = self.message_or_issue(
                parts.request,
                &metadata,
                true,
                None,
                &source_id,
                &mut result,
            );
            let request_method = request
                .as_ref()
                .and_then(|message| message.start_line.split_ascii_whitespace().next());
            let response = self.message_or_issue(
                parts.response,
                &metadata,
                false,
                request_method,
                &source_id,
                &mut result,
            );
            if request.is_some()
                || response.is_some()
                || metadata.aborted
                || metadata.bit_flags & 0x40000 != 0
            {
                index_bytes = index_bytes.saturating_add(metadata.index_bytes());
                // Parsed fields duplicate head strings; budget both copies.
                index_bytes = index_bytes.saturating_add(
                    request
                        .iter()
                        .chain(response.iter())
                        .map(|message| message.raw_head.len().saturating_mul(2))
                        .sum::<usize>(),
                );
                if index_bytes > self.limits.max_index_bytes {
                    return Err(SazError::ImportLimitExceeded);
                }
                result.sessions.push(ArchiveSession {
                    source_id,
                    request,
                    response,
                    websocket_member: parts.websocket,
                    metadata,
                    evidence,
                    evidence_bytes: encoded_evidence_bytes.saturating_add(certificate_bytes),
                });
            }
            progress(members + position + 1, members + count);
        }
        Ok(result)
    }

    /// Streams original content bytes on demand, removing HTTP chunk framing.
    /// Remaining compression is described by `transfer_codings` and the captured
    /// Content-Encoding fields. Reading through EOF verifies ZIP CRC.
    ///
    /// # Errors
    /// Returns missing/dropped body, framing, checksum, cancellation or limits.
    pub fn copy_body(
        &mut self,
        body: &ArchiveBody,
        output: &mut impl Write,
        canceled: impl Fn() -> bool,
    ) -> Result<u64, SazError> {
        self.copy_body_with_trailers(body, output, canceled)
            .map(|(bytes, _)| bytes)
    }

    /// Reads a session's saved WebSocket frames into bounded observed history.
    ///
    /// # Errors
    /// Returns archive, frame, cancellation or retention errors.
    pub fn read_websocket(
        &mut self,
        index: usize,
        response: Option<&HeaderBlock>,
        history_limit: usize,
        canceled: impl Fn() -> bool,
    ) -> Result<ArchiveWebSocket, SazError> {
        let member = self.member(index)?;
        let member_size = member.size();
        crate::websocket_import::read(
            BufReader::new(member),
            member_size,
            response,
            history_limit,
            canceled,
        )
    }

    /// Streams entity bytes and returns validated original trailers.
    ///
    /// # Errors
    /// Returns the same framing, checksum, cancellation and resource errors as `copy_body`.
    pub fn copy_body_with_trailers(
        &mut self,
        body: &ArchiveBody,
        output: &mut impl Write,
        canceled: impl Fn() -> bool,
    ) -> Result<(u64, HeaderBlock), SazError> {
        if body.dropped {
            return Err(SazError::InvalidArchive);
        }
        self.copy_stored_body(body, output, canceled)
    }

    /// Streams a retained incomplete entity prefix, removing any chunk framing.
    ///
    /// # Errors
    /// Rejects ambiguous framing, unavailable, corrupt, oversized or canceled reads.
    pub fn copy_retained_prefix(
        &mut self,
        body: &ArchiveBody,
        output: &mut impl Write,
        canceled: impl Fn() -> bool,
    ) -> Result<u64, SazError> {
        self.copy_retained_prefix_with_trailers(body, output, canceled)
            .map(|(length, _)| length)
    }

    /// Streams an incomplete entity prefix and returns any validated trailers.
    /// A correctly terminated member can still represent a partial capture.
    ///
    /// # Errors
    /// Discard all output on framing, integrity, limit, cancellation or I/O errors.
    pub fn copy_retained_prefix_with_trailers(
        &mut self,
        body: &ArchiveBody,
        output: &mut impl Write,
        canceled: impl Fn() -> bool,
    ) -> Result<(u64, HeaderBlock), SazError> {
        if !body.dropped
            || body.unsupported_transfer
            || body.stored_prefix_bytes != Some(body.wire_bytes)
        {
            return Err(SazError::InvalidArchive);
        }
        self.copy_stored_body(body, output, canceled)
    }

    fn copy_stored_body(
        &mut self,
        body: &ArchiveBody,
        output: &mut impl Write,
        canceled: impl Fn() -> bool,
    ) -> Result<(u64, HeaderBlock), SazError> {
        let bound = self.limits.max_member_bytes;
        let member = self.member(body.member)?;
        if body.offset > member.size() || member.size() - body.offset != body.wire_bytes {
            return Err(SazError::InvalidArchive);
        }
        let mut reader = BufReader::new(member);
        let skipped = std::io::copy(&mut reader.by_ref().take(body.offset), &mut std::io::sink())?;
        if skipped != body.offset {
            return Err(SazError::InvalidArchive);
        }
        if body.chunked {
            copy_chunked(&mut reader, output, bound, canceled)
        } else {
            copy_bounded(&mut reader, output, body.wire_bytes, canceled)
                .map(|bytes| (bytes, HeaderBlock::new()))
        }
    }

    fn read_metadata(&mut self, index: usize) -> Result<Vec<u8>, SazError> {
        let bound = self.limits.max_metadata_bytes;
        let member = self.member(index)?;
        if member.size() > bound as u64 {
            return Err(SazError::ImportLimitExceeded);
        }
        let mut bytes = Vec::new();
        member
            .take((bound as u64).saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() > self.limits.max_metadata_bytes {
            return Err(SazError::ImportLimitExceeded);
        }
        Ok(bytes)
    }

    fn message_or_issue(
        &mut self,
        index: Option<usize>,
        metadata: &ArchiveMetadata,
        request: bool,
        request_method: Option<&str>,
        source_id: &str,
        result: &mut SazIndex,
    ) -> Option<ArchiveMessage> {
        let Some(index) = index.filter(|&index| {
            self.archive
                .by_index_raw(index)
                .map_or(true, |member| member.size() != 0)
        }) else {
            issue(
                result,
                source_id,
                if request {
                    "Request was not saved"
                } else {
                    "Response was not saved"
                },
            );
            return None;
        };
        let message = self
            .read_message(index, metadata, request, request_method)
            .and_then(|message| {
                if request {
                    message.request_head(metadata)?;
                } else {
                    message.response_head()?;
                }
                Ok(message)
            });
        if let Ok(message) = message {
            if message.body.unsupported_transfer {
                issue(
                    result,
                    source_id,
                    if request {
                        "Request body uses unsupported transfer framing"
                    } else {
                        "Response body uses unsupported transfer framing"
                    },
                );
            }
            Some(message)
        } else {
            issue(
                result,
                source_id,
                if request {
                    "Request head could not be parsed"
                } else {
                    "Response head could not be parsed"
                },
            );
            None
        }
    }

    fn read_message(
        &mut self,
        index: usize,
        metadata: &ArchiveMetadata,
        request: bool,
        request_method: Option<&str>,
    ) -> Result<ArchiveMessage, SazError> {
        let captured_bound = self.limits.max_head_bytes;
        let member = self.member(index)?;
        let size = member.size();
        read_archive_message(
            member,
            size,
            index,
            captured_bound,
            metadata,
            request,
            request_method,
        )
    }
}

fn read_archive_message(
    member: impl Read,
    size: u64,
    index: usize,
    captured_bound: usize,
    metadata: &ArchiveMetadata,
    request: bool,
    request_method: Option<&str>,
) -> Result<ArchiveMessage, SazError> {
    let size_policy = HeadSizePolicy::new(metadata, captured_bound, request);
    let (bytes, line, fields_start) = read_wire_head(member, size_policy.wire_bound())?;
    let version = if request {
        line.split_ascii_whitespace().last()
    } else {
        line.split_ascii_whitespace().next()
    };
    let fields = &bytes[fields_start..];
    let (pseudo_headers, fields) = if matches!(
        version.map(protocol),
        Some(Ok(HttpLegVersion::Http2 | HttpLegVersion::Http3))
    ) {
        split_pseudo_headers(fields, request)?
    } else {
        (BTreeMap::new(), fields)
    };
    let regular_fields = fields;
    let capacity = if captured_bound == usize::MAX {
        fields.split_inclusive(|&byte| byte == b'\n').count()
    } else {
        size_policy.wire_field_bound()
    };
    let mut raw_headers = vec![httparse::EMPTY_HEADER; capacity];
    let httparse::Status::Complete((_, fields)) =
        httparse::parse_headers(fields, &mut raw_headers).map_err(|_| SazError::InvalidArchive)?
    else {
        return Err(SazError::InvalidArchive);
    };
    size_policy.check(&bytes, &line, version, fields, regular_fields)?;
    let headers = HeaderBlock::from_fields(
        fields
            .iter()
            .map(|field| {
                HeaderField::from_recorded(field.name.as_bytes(), field.value)
                    .map_err(|_| SazError::InvalidArchive)
            })
            .collect::<Result<Vec<_>, _>>()?,
    );
    let offset = bytes.len() as u64;
    let wire_bytes = size.checked_sub(offset).ok_or(SazError::InvalidArchive)?;
    // An empty HEAD or successful CONNECT response has no HTTP entity.
    // Preserve the recorded headers even if they describe another length.
    let empty_without_entity = !request
        && wire_bytes == 0
        && line
            .split_ascii_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .is_some_and(|status| {
                super::response_has_no_entity(request_method.unwrap_or_default(), status)
            });
    let transfer = if empty_without_entity {
        Ok((false, Vec::new()))
    } else {
        transfer_codings(&headers, request, captured_bound == usize::MAX)
    };
    let unsupported_transfer = transfer.is_err();
    let (chunked, transfer_codings) = transfer.unwrap_or_default();
    let content_length = declared_content_length(&headers);
    let dropped = unsupported_transfer
        || body_explicitly_dropped(metadata, request)
        || !empty_without_entity
            && declared_body_mismatch(
                &content_length,
                wire_bytes,
                chunked || !transfer_codings.is_empty(),
                &line,
                request,
            );
    let stored_prefix_bytes = (dropped
        && !unsupported_transfer
        && !empty_without_entity
        && wire_bytes != 0
        && content_length.as_ref().is_ok_and(|length| {
            length.is_none_or(|length| {
                !chunked && transfer_codings.is_empty() && length >= wire_bytes
            })
        }))
    .then_some(wire_bytes);
    Ok(ArchiveMessage {
        start_line: line,
        headers,
        pseudo_headers,
        raw_head: bytes,
        body: ArchiveBody {
            member: index,
            offset,
            wire_bytes,
            chunked,
            transfer_codings,
            unsupported_transfer,
            dropped,
            stored_prefix_bytes,
        },
    })
}

struct HeadSizePolicy<'a> {
    captured_bound: usize,
    request: bool,
    generated_host: bool,
    projected_protocol: Option<&'a str>,
    projection: HeadProjection,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum HeadProjection {
    Recorded,
    Conventional,
    WebSocket,
}

impl<'a> HeadSizePolicy<'a> {
    fn new(metadata: &'a ArchiveMetadata, captured_bound: usize, request: bool) -> Self {
        let protocol_flag = if request {
            "x-transmog-original-request-protocol"
        } else {
            "x-transmog-original-response-protocol"
        };
        let projected_protocol = metadata.flag(protocol_flag, 8).filter(|version| {
            matches!(
                protocol(version),
                Ok(HttpLegVersion::Http2 | HttpLegVersion::Http3)
            )
        });
        let projection = if metadata.bit_flags & 0x40000 != 0
            && metadata.flag("x-transmog-websocket-framing", 512).is_some()
            || request && metadata.flag(crate::WEBSOCKET_REQUEST_PROJECTION_FLAG, 4) == Some("true")
        {
            HeadProjection::WebSocket
        } else if projected_protocol.is_some()
            || matches!(
                metadata.flag("x-transmog-terminal", 9),
                Some("active" | "completed" | "failed")
            )
        {
            HeadProjection::Conventional
        } else {
            HeadProjection::Recorded
        };
        Self {
            captured_bound,
            request,
            generated_host: request
                && metadata.flag(crate::metadata::GENERATED_HOST, 4) == Some("true"),
            projected_protocol,
            projection,
        }
    }

    fn wire_bound(&self) -> usize {
        // The conventional format can repeat the authority in the absolute target
        // and Host line. Measure the repeated bytes after parsing the head.
        let may_repeat_authority =
            self.generated_host || (self.request && self.projection != HeadProjection::Recorded);
        self.captured_bound
            .saturating_add(if may_repeat_authority {
                self.captured_bound
            } else {
                0
            })
            .saturating_add(if self.projection == HeadProjection::Recorded {
                0
            } else {
                2 * MAX_CAPTURED_HEADER_FIELDS + 5 + MAX_CONVENTIONAL_FRAMING_BYTES
            })
            .saturating_add(if self.projection == HeadProjection::WebSocket {
                160
            } else {
                0
            })
    }

    fn wire_field_bound(&self) -> usize {
        MAX_CAPTURED_HEADER_FIELDS
            + usize::from(self.generated_host)
            + usize::from(self.projection != HeadProjection::Recorded)
            + 3 * usize::from(self.projection == HeadProjection::WebSocket)
    }

    fn check(
        &self,
        bytes: &[u8],
        line: &str,
        version: Option<&str>,
        fields: &[httparse::Header<'_>],
        regular_fields: &[u8],
    ) -> Result<(), SazError> {
        let host_overhead = if self.generated_host {
            generated_host_overhead(
                fields,
                regular_fields,
                line.split_ascii_whitespace().nth(1) == Some("*"),
            )?
        } else {
            0
        };
        let base_size = bytes.len().saturating_sub(host_overhead);
        let captured_fields = fields
            .len()
            .saturating_sub(usize::from(self.generated_host));
        if self.captured_bound == usize::MAX
            || (base_size <= self.captured_bound && captured_fields <= MAX_CAPTURED_HEADER_FIELDS)
        {
            return Ok(());
        }
        let Some(version @ ("HTTP/1.0" | "HTTP/1.1")) =
            version.filter(|_| self.projection != HeadProjection::Recorded)
        else {
            return Err(SazError::InvalidArchive);
        };
        let framing_overhead = conventional_framing_overhead(fields);
        let (websocket_fields, websocket_overhead) = if self.projection == HeadProjection::WebSocket
        {
            websocket_projection_overhead(fields, self.request)
        } else {
            (0, 0)
        };
        if captured_fields.saturating_sub(usize::from(framing_overhead > 0) + websocket_fields)
            > MAX_CAPTURED_HEADER_FIELDS
        {
            return Err(SazError::InvalidArchive);
        }
        let target_overhead = if self.request {
            conventional_absolute_target_overhead(line, fields, self.generated_host)
        } else {
            0
        };
        let formatting_overhead = conventional_head_overhead(
            bytes,
            version,
            self.projected_protocol,
            self.generated_host,
        );
        let websocket_reason =
            if websocket_fields != 0 && !self.request && line == "HTTP/1.1 101 Switching Protocols"
            {
                "Switching Protocols".len()
            } else {
                0
            };
        if base_size.saturating_sub(
            formatting_overhead
                + target_overhead
                + framing_overhead
                + websocket_overhead
                + websocket_reason,
        ) > self.captured_bound
        {
            return Err(SazError::InvalidArchive);
        }
        Ok(())
    }
}

fn websocket_projection_overhead(fields: &[httparse::Header<'_>], request: bool) -> (usize, usize) {
    // Only the fixed trailing fields emitted by WebSocket projection receive a
    // credit. Account for the canonical ':' and newline here; the conventional
    // formatting allowance already credits the space and carriage return.
    let mut suffix = fields.iter().rev().peekable();
    let (name, value) = if request {
        ("Sec-WebSocket-Key", b"dGhlIHNhbXBsZSBub25jZQ==".as_slice())
    } else {
        (
            "Sec-WebSocket-Accept",
            b"s3pPLMBiTxaQ9kYGzzhZRbK+xOo=".as_slice(),
        )
    };
    let key = suffix.next_if(|field| field.name == name && field.value == value);
    let Some(upgrade) =
        suffix.next_if(|field| field.name == "Upgrade" && field.value == b"websocket")
    else {
        return (0, 0);
    };
    let Some(connection) =
        suffix.next_if(|field| field.name == "Connection" && field.value == b"Upgrade")
    else {
        return (0, 0);
    };
    let bytes = [Some(connection), Some(upgrade), key]
        .into_iter()
        .flatten()
        .map(|field| field.name.len() + field.value.len() + 2)
        .sum();
    (2 + usize::from(key.is_some()), bytes)
}

pub(crate) fn check_rendered_response_head(
    response: &[u8],
    metadata: &str,
    method: &str,
) -> Result<(), SazError> {
    let bound = SazImportLimits::default().max_head_bytes;
    let prefix = &response[..response.len().min(bound)];
    let byte_limit =
        response.len() > bound && !prefix.windows(4).any(|window| window == b"\r\n\r\n");
    let field_limit = prefix
        .split(|&byte| byte == b'\n')
        .skip(1)
        .take_while(|line| !line.is_empty() && *line != b"\r")
        .nth(MAX_CAPTURED_HEADER_FIELDS)
        .is_some();
    if byte_limit || field_limit {
        let metadata = parse_metadata(metadata.as_bytes())?;
        read_archive_message(
            response,
            response.len() as u64,
            0,
            bound,
            &metadata,
            false,
            Some(method),
        )?
        .response_head()?;
    }
    Ok(())
}

fn body_explicitly_dropped(metadata: &ArchiveMetadata, request: bool) -> bool {
    let (bit, flag) = if request {
        (1_048_576, "log-drop-request-body")
    } else {
        (131_072, "log-drop-response-body")
    };
    metadata.bit_flags & bit != 0
        || metadata
            .flags
            .get(flag)
            .is_some_and(|value| !value.eq_ignore_ascii_case("false"))
}

fn read_wire_head(member: impl Read, bound: usize) -> Result<(Vec<u8>, String, usize), SazError> {
    let mut reader = BufReader::new(member.take((bound as u64).saturating_add(1)));
    let mut bytes = Vec::new();
    loop {
        let before = bytes.len();
        if reader.read_until(b'\n', &mut bytes)? == 0 || bytes.len() > bound {
            return Err(SazError::InvalidArchive);
        }
        if matches!(&bytes[before..], b"\r\n" | b"\n") {
            break;
        }
    }
    let line_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or(SazError::InvalidArchive)?;
    let line = std::str::from_utf8(&bytes[..line_end])
        .map_err(|_| SazError::InvalidArchive)?
        .trim_end_matches('\r')
        .to_owned();
    Ok((bytes, line, line_end + 1))
}

fn conventional_head_overhead(
    bytes: &[u8],
    wire_protocol: &str,
    original_protocol: Option<&str>,
    generated_host: bool,
) -> usize {
    // The conventional projection adds a CR to each LF-only line. The Host
    // allowance already includes the separator and ending of that field.
    let newlines = bytes.windows(2).filter(|pair| *pair == b"\r\n").count();
    let header_separators = bytes
        .split(|&byte| byte == b'\n')
        .skip(1 + usize::from(generated_host))
        .filter(|line| {
            line.splitn(2, |&byte| byte == b':')
                .nth(1)
                .is_some_and(|value| value.starts_with(b" "))
        })
        .count();
    let response_separator = bytes.starts_with(wire_protocol.as_bytes())
        && bytes
            .split(|&byte| byte == b'\n')
            .next()
            .is_some_and(|line| line.split(|&byte| byte == b' ').nth(2).is_some());
    let protocol_growth = original_protocol.map_or(0, |original| {
        wire_protocol.len().saturating_sub(original.len())
    });
    newlines.saturating_sub(usize::from(generated_host))
        + protocol_growth
        + header_separators
        + usize::from(response_separator)
}

fn conventional_absolute_target_overhead(
    line: &str,
    fields: &[httparse::Header<'_>],
    generated_host: bool,
) -> usize {
    let Some((scheme, rest)) = line
        .split_ascii_whitespace()
        .nth(1)
        .and_then(|target| target.split_once("://"))
    else {
        return 0;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return 0;
    };
    if !matches!(scheme, "http" | "https") {
        return 0;
    }
    // A saved absolute target can gain a slash if its original path was empty.
    let root_slash = usize::from(path.is_empty() || path.starts_with('?'));
    if generated_host {
        return root_slash;
    }
    let mut hosts = fields
        .iter()
        .filter(|field| field.name.eq_ignore_ascii_case("host"));
    if hosts
        .next()
        .is_some_and(|host| host.value.eq_ignore_ascii_case(authority.as_bytes()))
        && hosts.next().is_none()
    {
        scheme.len() + "://".len() + authority.len() + root_slash
    } else {
        root_slash
    }
}

fn conventional_framing_overhead(fields: &[httparse::Header<'_>]) -> usize {
    fields
        .iter()
        .find(|field| {
            (field.name.eq_ignore_ascii_case("content-length")
                && field.value.len() <= 20
                && field.value.iter().all(u8::is_ascii_digit)
                && std::str::from_utf8(field.value).is_ok_and(|value| value.parse::<u64>().is_ok()))
                || (field.name.eq_ignore_ascii_case("transfer-encoding")
                    && field.value == b"chunked")
        })
        .map_or(0, |field| {
            // The space and CR are already credited by conventional_head_overhead.
            field.name.len() + field.value.len() + 2
        })
}

fn generated_host_overhead(
    fields: &[httparse::Header<'_>],
    raw_fields: &[u8],
    asterisk: bool,
) -> Result<usize, SazError> {
    let (host, rest) = fields.split_first().ok_or(SazError::InvalidArchive)?;
    if !host.name.eq_ignore_ascii_case("host")
        || rest
            .iter()
            .any(|field| field.name.eq_ignore_ascii_case("host"))
    {
        return Err(SazError::InvalidArchive);
    }
    let host_bytes = raw_fields
        .iter()
        .position(|&byte| byte == b'\n')
        .ok_or(SazError::InvalidArchive)?
        + 1;
    // In asterisk form the field value contains the only wire authority.
    Ok(if asterisk {
        host_bytes.saturating_sub(host.value.len())
    } else {
        host_bytes
    })
}

fn split_pseudo_headers(
    mut fields: &[u8],
    request: bool,
) -> Result<(BTreeMap<String, String>, &[u8]), SazError> {
    let allowed: &[&str] = if request {
        &[":method", ":scheme", ":authority", ":path", ":protocol"]
    } else {
        &[":status"]
    };
    let mut pseudo = BTreeMap::new();
    while fields.starts_with(b":") {
        let end = fields
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or(SazError::InvalidArchive)?;
        let line = &fields[..end];
        fields = &fields[end + 1..];
        let line = std::str::from_utf8(line.strip_suffix(b"\r").unwrap_or(line))
            .map_err(|_| SazError::InvalidArchive)?;
        let end = line[1..].find(':').ok_or(SazError::InvalidArchive)? + 1;
        let (name, value) = (&line[..end], line[end + 1..].trim_matches([' ', '\t']));
        if !allowed.contains(&name)
            || value.is_empty()
            || value.bytes().any(|byte| byte.is_ascii_control())
            || pseudo.insert(name.into(), value.into()).is_some()
        {
            return Err(SazError::InvalidArchive);
        }
    }
    Ok((pseudo, fields))
}

fn safe_name(name: &str, local: bool) -> Result<String, SazError> {
    let name = name.replace('\\', "/").to_ascii_lowercase();
    if (!local && name.len() > 1024)
        || name.starts_with('/')
        || name.contains(':')
        || name.contains('\0')
        || name.split('/').any(|part| part == ".." || part == ".")
    {
        return Err(SazError::UnsafeMember);
    }
    Ok(name)
}

// Bound allocations before ZipArchive constructs an index from untrusted counts.
fn check_directory_bounds(
    reader: &mut (impl Read + Seek),
    limits: SazImportLimits,
) -> Result<(), SazError> {
    let length = reader.seek(SeekFrom::End(0))?;
    let tail_length =
        usize::try_from(length.min(65_557 + 20)).map_err(|_| SazError::ImportLimitExceeded)?;
    reader.seek(SeekFrom::Start(length - tail_length as u64))?;
    let mut tail = vec![0_u8; tail_length];
    reader.read_exact(&mut tail)?;
    let end = tail
        .windows(4)
        .enumerate()
        .rev()
        .find_map(|(position, window)| {
            if window != b"PK\x05\x06" || position + 22 > tail.len() {
                return None;
            }
            let comment = u16::from_le_bytes([tail[position + 20], tail[position + 21]]) as usize;
            (position + 22 + comment == tail.len()).then_some(position)
        })
        .ok_or(SazError::InvalidArchive)?;
    let comment = u16::from_le_bytes(
        tail[end + 20..end + 22]
            .try_into()
            .map_err(|_| SazError::InvalidArchive)?,
    ) as usize;
    if end + 22 + comment != tail.len() || tail[end + 4..end + 8] != [0, 0, 0, 0] {
        return Err(SazError::InvalidArchive);
    }
    let mut entries = u64::from(u16::from_le_bytes(
        tail[end + 10..end + 12]
            .try_into()
            .map_err(|_| SazError::InvalidArchive)?,
    ));
    let mut directory_bytes = u64::from(u32::from_le_bytes(
        tail[end + 12..end + 16]
            .try_into()
            .map_err(|_| SazError::InvalidArchive)?,
    ));
    // The maximum classic count is also a ZIP64 sentinel. At exactly
    // 65,535 members our writer still uses the classic directory. Include
    // space for the locator even when the archive comment is full length.
    let has_locator = end >= 20 && &tail[end - 20..end - 16] == b"PK\x06\x07";
    if has_locator && (entries == u64::from(u16::MAX) || directory_bytes == u64::from(u32::MAX)) {
        let offset = u64::from_le_bytes(
            tail[end - 12..end - 4]
                .try_into()
                .map_err(|_| SazError::InvalidArchive)?,
        );
        if offset.saturating_add(56) > length {
            return Err(SazError::InvalidArchive);
        }
        reader.seek(SeekFrom::Start(offset))?;
        let mut record = [0_u8; 56];
        reader.read_exact(&mut record)?;
        if &record[..4] != b"PK\x06\x06" || record[16..24] != [0; 8] {
            return Err(SazError::InvalidArchive);
        }
        entries = u64::from_le_bytes(
            record[32..40]
                .try_into()
                .map_err(|_| SazError::InvalidArchive)?,
        );
        directory_bytes = u64::from_le_bytes(
            record[40..48]
                .try_into()
                .map_err(|_| SazError::InvalidArchive)?,
        );
    }
    if entries > limits.max_members as u64
        || directory_bytes > limits.max_directory_bytes
        || directory_bytes > length
    {
        return Err(SazError::ImportLimitExceeded);
    }
    // Even an empty filename requires a 46-byte central directory record.
    if entries > directory_bytes / 46 {
        return Err(SazError::InvalidArchive);
    }
    Ok(())
}

fn session_member(name: &str) -> Option<(u64, char)> {
    let raw = name.strip_prefix("raw/")?;
    let (number, suffix) = raw.split_once('_')?;
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let kind = match suffix {
        "c.txt" => 'c',
        "s.txt" => 's',
        "w.txt" => 'w',
        "m.xml" => 'm',
        _ => return None,
    };
    Some((number.parse().ok()?, kind))
}

fn protocol(value: &str) -> Result<HttpLegVersion, SazError> {
    match value {
        "HTTP/1.0" | "HTTP/1.1" => Ok(HttpLegVersion::Http1),
        "HTTP/2" | "HTTP/2.0" => Ok(HttpLegVersion::Http2),
        "HTTP/3" | "HTTP/3.0" => Ok(HttpLegVersion::Http3),
        _ => Err(SazError::InvalidArchive),
    }
}

// http::Uri stores its query offset in a u16. Validate long recorded paths and
// queries separately, retaining the authority parser and exact original spelling.
fn long_target(value: &str) -> Result<(Uri, &str, Option<&str>), SazError> {
    let bad_target = || SazError::InvalidArchive;
    let (scheme, address) = value.split_once("://").ok_or_else(bad_target)?;
    if value.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return Err(bad_target());
    }
    let scheme = if scheme.eq_ignore_ascii_case("https") {
        http::uri::Scheme::HTTPS
    } else if scheme.eq_ignore_ascii_case("http") {
        http::uri::Scheme::HTTP
    } else {
        return Err(bad_target());
    };
    let (authority, suffix) =
        address.split_at(address.find(['/', '?', '#']).unwrap_or(address.len()));
    // Parsing the whole origin as Uri would reapply the same length check to
    // the host. Keep Authority's syntax checks and build from validated parts.
    let authority = authority.parse::<Authority>().map_err(|_| bad_target())?;
    let origin = Uri::builder()
        .scheme(scheme)
        .authority(authority)
        .path_and_query("/")
        .build()
        .map_err(|_| bad_target())?;
    let suffix = suffix.split('#').next().unwrap_or_default();
    let (path, query) = suffix
        .split_once('?')
        .map_or((suffix, None), |(path, query)| (path, Some(query)));
    // Apply the same URI character rules to each component without normalizing
    // escapes, dot segments, repeated query keys or an empty query.
    for (prefix, mut value) in [("/", path), ("/?", query.unwrap_or_default())] {
        while !value.is_empty() {
            let (part, rest) = value.split_at(value.floor_char_boundary(32 * 1024));
            format!("{prefix}{part}")
                .parse::<http::uri::PathAndQuery>()
                .map_err(|_| bad_target())?;
            value = rest;
        }
    }
    Ok((origin, if path.is_empty() { "/" } else { path }, query))
}

pub(crate) fn request_uri(value: &str) -> Result<Uri, SazError> {
    if value.len() >= usize::from(u16::MAX) {
        return long_target(value).map(|(origin, _, _)| origin);
    }
    value.parse().map_err(|_| SazError::InvalidArchive)
}

fn parse_target(value: &str) -> Result<Target, SazError> {
    let (uri, suffix) = if value.len() >= usize::from(u16::MAX) {
        let (uri, path, query) = long_target(value)?;
        (uri, Some((path, query)))
    } else {
        (request_uri(value)?, None)
    };
    let (path, query) = suffix.unwrap_or_else(|| (uri.path(), uri.query()));
    let scheme = uri
        .scheme_str()
        .filter(|scheme| matches!(*scheme, "http" | "https"))
        .ok_or(SazError::InvalidArchive)?;
    let authority = uri.authority().ok_or(SazError::InvalidArchive)?;
    if authority.as_str().contains('@') {
        return Err(SazError::InvalidArchive);
    }
    Ok(Target {
        scheme: scheme.into(),
        authority: authority.as_str().into(),
        host: authority.host().trim_matches(['[', ']']).into(),
        port: authority
            .port_u16()
            .unwrap_or(if scheme == "https" { 443 } else { 80 }),
        path: if path.is_empty() {
            "/".into()
        } else {
            path.into()
        },
        query: query.map(str::to_owned),
    })
}

// Native records reserve a fragment suffix. Fragments do not appear in HTTP
// request targets, so no actual absolute-form SAZ authority is reinterpreted.
pub(crate) fn saved_asterisk_target<'a>(
    method: &str,
    value: &'a str,
) -> Option<(&'a str, &'a str)> {
    if method != "OPTIONS" {
        return None;
    }
    let (scheme, authority) = value
        .strip_suffix(transmog_capture::ASTERISK_TARGET_SUFFIX)?
        .split_once("://")?;
    let parsed = authority.parse::<Authority>().ok()?;
    (matches!(scheme, "http" | "https") && authority_port(&parsed, scheme).is_ok())
        .then_some((scheme, authority))
}

/// Recovers a tagged native asterisk target or a legacy request target whose
/// authority agrees with the separately recorded exchange-start authority.
#[must_use]
pub fn recorded_asterisk_target(
    method: &str,
    value: &str,
    legacy_authority: Option<&str>,
) -> Option<Target> {
    let (scheme, authority) = saved_asterisk_target(method, value).or_else(|| {
        let (scheme, authority) = value.strip_suffix('*')?.split_once("://")?;
        (method == "OPTIONS"
            && matches!(scheme, "http" | "https")
            && legacy_authority == Some(authority))
        .then_some((scheme, authority))
    })?;
    asterisk_target(scheme, authority).ok()
}

fn asterisk_target(scheme: &str, authority: &str) -> Result<Target, SazError> {
    let parsed = authority
        .parse::<Authority>()
        .map_err(|_| SazError::InvalidArchive)?;
    authority_port(&parsed, scheme)?;
    let mut target = parse_target(&format!("{scheme}://{authority}/"))?;
    target.path = "*".into();
    Ok(target)
}

fn authority_port(authority: &Authority, scheme: &str) -> Result<u16, SazError> {
    let host = authority.host();
    if host.trim_matches(['[', ']']).is_empty() || authority.as_str().contains('@') {
        return Err(SazError::InvalidArchive);
    }
    if authority.as_str() == host {
        Ok(if scheme == "https" { 443 } else { 80 })
    } else {
        authority.port_u16().ok_or(SazError::InvalidArchive)
    }
}

fn modern_authority_port(authority: &Authority, scheme: &str) -> Result<u16, SazError> {
    let port = authority_port(authority, scheme)?;
    if port == 0 {
        Err(SazError::InvalidArchive)
    } else {
        Ok(port)
    }
}

fn same_host(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
        || left
            .parse::<std::net::Ipv6Addr>()
            .ok()
            .zip(right.parse::<std::net::Ipv6Addr>().ok())
            .is_some_and(|(left, right)| left == right)
}

fn issue(result: &mut SazIndex, source_id: &str, message: &'static str) {
    if result.issues.len() < 256 {
        result.issues.push(SazIssue {
            source_id: source_id.into(),
            message,
        });
    } else {
        result.additional_issues = result.additional_issues.saturating_add(1);
    }
}

struct MetadataElement {
    name: String,
    in_metrics: bool,
    metric: Option<String>,
}

fn parse_metadata(bytes: &[u8]) -> Result<ArchiveMetadata, SazError> {
    parse_metadata_with_limits(bytes, false)
}

fn parse_metadata_with_limits(bytes: &[u8], local: bool) -> Result<ArchiveMetadata, SazError> {
    let mut reader = Reader::from_reader(bytes);
    let mut result = ArchiveMetadata::default();
    let mut stack: Vec<MetadataElement> = Vec::new();
    let mut count = 0_usize;
    let mut version = XmlVersion::default();
    let mut projected = false;
    let mut certificate = BTreeMap::new();
    loop {
        match reader.read_event().map_err(|_| SazError::InvalidArchive)? {
            event @ (Event::Start(_) | Event::Empty(_)) => {
                let (element, empty) = match event {
                    Event::Start(element) => (element, false),
                    Event::Empty(element) => (element, true),
                    _ => unreachable!(),
                };
                count += 1;
                if !local && (count > 8192 || stack.len() > 64) {
                    return Err(SazError::ImportLimitExceeded);
                }
                let name = element.name().as_ref().to_owned();
                let mut attributes = metadata_attributes(&element, version, local)?;
                restore_metadata_attributes(
                    &name,
                    &mut attributes,
                    stack.is_empty(),
                    &mut projected,
                    local,
                )?;
                if name == "CertificateInfo" && in_certificate(&stack) {
                    record_certificate_field(&mut certificate, attributes, local);
                } else {
                    apply_metadata_attributes(&mut result, &name, attributes, local)?;
                }
                if !empty {
                    let in_metrics = stack
                        .last()
                        .is_some_and(|parent| parent.name == "SessionMetrics" || parent.in_metrics);
                    stack.push(MetadataElement {
                        name,
                        in_metrics,
                        metric: in_metrics.then(String::new),
                    });
                }
            }
            Event::End(_) => {
                if in_certificate(&stack) {
                    let fields = std::mem::take(&mut certificate);
                    if (local || result.certificate_chain.len() < 32)
                        && let Some(summary) = certificate_summary(fields, local)
                    {
                        result.certificate_chain.push(summary);
                    }
                }
                let element = stack.pop().ok_or(SazError::InvalidArchive)?;
                if let Some(value) = element.metric {
                    let value = value.trim_matches([' ', '\t', '\r', '\n']);
                    if !value.is_empty() {
                        result.metrics.insert(element.name, value.to_owned());
                    }
                }
            }
            Event::Text(value) => {
                result.metrics_truncated |=
                    append_metric(&mut stack, local, || value.xml_content(version));
            }
            Event::CData(value) => {
                result.metrics_truncated |=
                    append_metric(&mut stack, local, || value.xml_content(version));
            }
            Event::DocType(_) => return Err(SazError::InvalidArchive),
            Event::Decl(declaration) => {
                version = declaration
                    .xml_version()
                    .map_err(|_| SazError::InvalidArchive)?;
            }
            Event::GeneralRef(reference) => {
                let value = if let Some(character) = reference
                    .resolve_char_ref()
                    .map_err(|_| SazError::InvalidArchive)?
                {
                    character.to_string()
                } else {
                    quick_xml::escape::resolve_xml_entity(reference.as_ref())
                        .ok_or(SazError::InvalidArchive)?
                        .to_owned()
                };
                result.metrics_truncated |= append_metric(&mut stack, local, || value.into());
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !stack.is_empty() || projected != crate::xml_text::marked(&result.flags) {
        return Err(SazError::InvalidArchive);
    }
    Ok(result)
}

fn metadata_attributes(
    element: &BytesStart<'_>,
    version: XmlVersion,
    local: bool,
) -> Result<BTreeMap<String, String>, SazError> {
    let mut attributes = BTreeMap::new();
    for attribute in element.attributes() {
        let attribute = attribute.map_err(|_| SazError::InvalidArchive)?;
        let key = attribute.key.as_ref();
        if !local && (key.len() > 255 || attributes.len() >= MAX_XML_METADATA_ATTRIBUTES) {
            return Err(SazError::ImportLimitExceeded);
        }
        let value = attribute
            .normalized_value(version)
            .map_err(|_| SazError::InvalidArchive)?
            .into_owned();
        attributes.insert(key.to_owned(), value);
    }
    Ok(attributes)
}

fn append_metric<'a>(
    stack: &mut [MetadataElement],
    local: bool,
    value: impl FnOnce() -> std::borrow::Cow<'a, str>,
) -> bool {
    let Some(element) = stack.last_mut() else {
        return false;
    };
    let Some(metric) = &mut element.metric else {
        return false;
    };
    let value = value();
    if !local && metric.len().saturating_add(value.len()) > MAX_XML_ATTRIBUTE_BYTES {
        element.metric = None;
        return true;
    }
    metric.push_str(&value);
    false
}

fn in_certificate(stack: &[MetadataElement]) -> bool {
    stack.iter().map(|element| element.name.as_str()).eq([
        "Session",
        "CertificateChainInfo",
        "Certificate",
    ])
}

fn record_certificate_field(
    fields: &mut BTreeMap<String, String>,
    mut attributes: BTreeMap<String, String>,
    local: bool,
) {
    if let (Some(key), Some(value)) = (attributes.remove("Key"), attributes.remove("Value"))
        && !key.is_empty()
        && (local || key.len() <= 64 && value.len() <= 4096)
    {
        let key = key.to_ascii_lowercase();
        let allowance = 16 + usize::from(fields.contains_key("sha256thumbprint"));
        if local || key == "sha256thumbprint" || fields.len() < allowance {
            fields.entry(key).or_insert(value);
        }
    }
}

fn certificate_summary(
    mut recorded_fields: BTreeMap<String, String>,
    local: bool,
) -> Option<PublicCertificate> {
    let sha256 = recorded_fields
        .remove("sha256thumbprint")?
        .to_ascii_lowercase();
    let certificate = PublicCertificate {
        sha256,
        recorded_fields,
        ..Default::default()
    };
    certificate.valid_for_capture(local).then_some(certificate)
}

pub(crate) const MAX_XML_ATTRIBUTE_BYTES: usize = 16 * 1024;
// Earlier readers accepted 257 attributes. Both reader and writer use that limit.
pub(crate) const MAX_XML_METADATA_ATTRIBUTES: usize = 257;

fn validate_metadata_attribute_sizes(
    name: &str,
    attributes: &BTreeMap<String, String>,
    projected: bool,
) -> Result<(), SazError> {
    let failure_flag = name == "SessionFlag"
        && attributes.get("N").is_some_and(|name| {
            matches!(
                name.as_str(),
                "x-transmog-failure-category" | "x-transmog-failure-message"
            )
        });
    let maximum = MAX_XML_ATTRIBUTE_BYTES
        * if projected {
            crate::xml_text::MAX_EXPANSION
        } else {
            1
        };
    if attributes
        .iter()
        .any(|(key, value)| value.len() > maximum && !(failure_flag && key == "V"))
    {
        return Err(SazError::ImportLimitExceeded);
    }
    Ok(())
}

fn restore_metadata_attributes(
    name: &str,
    attributes: &mut BTreeMap<String, String>,
    root: bool,
    projected: &mut bool,
    local: bool,
) -> Result<(), SazError> {
    if name == "Session"
        && let Some(mode) = attributes.get(crate::xml_text::ATTRIBUTE)
    {
        if mode != crate::xml_text::MODE || !root {
            return Err(SazError::InvalidArchive);
        }
        *projected = true;
    }
    if !local {
        validate_metadata_attribute_sizes(name, attributes, *projected)?;
    }
    if *projected {
        for value in attributes.values_mut() {
            *value = crate::xml_text::restore(value)?;
        }
        if !local {
            validate_metadata_attribute_sizes(name, attributes, false)?;
        }
    }
    Ok(())
}

fn apply_metadata_attributes(
    result: &mut ArchiveMetadata,
    name: &str,
    mut attributes: BTreeMap<String, String>,
    local: bool,
) -> Result<(), SazError> {
    match name {
        "Session" => {
            result.aborted = attributes
                .get("Aborted")
                .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1");
            result.certificate_policy_errors = attributes
                .remove("ServerCertificatePolicyErrors")
                .filter(|value| !value.is_empty() && (local || value.len() <= 512));
            if let Some(value) = attributes.get("BitFlags") {
                result.bit_flags = u64::from_str_radix(
                    value
                        .strip_prefix("0x")
                        .or_else(|| value.strip_prefix("0X"))
                        .unwrap_or(value),
                    16,
                )
                .map_err(|_| SazError::InvalidArchive)?;
                result.scheme_recorded = true;
            }
        }
        "SessionTimers" => result.timers.extend(attributes),
        "TunnelInfo" => result.tunnel_info.extend(attributes),
        "PipeInfo" => result.pipe_info.extend(attributes),
        "SessionFlag" => {
            let key = attributes.remove("N").ok_or(SazError::InvalidArchive)?;
            let value = attributes.remove("V").ok_or(SazError::InvalidArchive)?;
            if result.flags.insert(key, value).is_some() {
                return Err(SazError::InvalidArchive);
            }
        }
        "SessionMetrics" => result.metrics.extend(attributes),
        _ => {}
    }
    Ok(())
}

fn transfer_codings(
    headers: &HeaderBlock,
    request: bool,
    local: bool,
) -> Result<(bool, Vec<&'static str>), SazError> {
    let mut fields = headers.values("transfer-encoding");
    let Some(first) = fields.next() else {
        return Ok((false, Vec::new()));
    };
    if first.eq_ignore_ascii_case(b"identity") && fields.next().is_none() {
        return Ok((false, Vec::new()));
    }
    let mut chunked = false;
    let mut codings = Vec::new();
    for token in headers
        .values("transfer-encoding")
        .flat_map(|value| value.split(|&byte| byte == b','))
    {
        if chunked {
            return Err(SazError::InvalidArchive);
        }
        let name = std::str::from_utf8(token.trim_ascii()).map_err(|_| SazError::InvalidArchive)?;
        match name.to_ascii_lowercase().as_str() {
            "chunked" => chunked = true,
            "gzip" | "x-gzip" => codings.push("gzip"),
            "deflate" => codings.push("deflate"),
            "br" => codings.push("br"),
            "zstd" => codings.push("zstd"),
            _ => return Err(SazError::InvalidArchive),
        }
    }
    if request && !chunked {
        return Err(SazError::InvalidArchive);
    }
    if !codings.is_empty() {
        let existing = headers
            .values("content-encoding")
            .flat_map(|value| value.split(|&byte| byte == b','))
            .map(<[u8]>::trim_ascii)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case(b"identity"))
            .count();
        if headers
            .values("content-encoding")
            .any(|value| std::str::from_utf8(value).is_err())
            || (!local
                && existing.saturating_add(codings.len())
                    > transmog_capture::MAX_SAVED_BODY_CONTENT_CODINGS)
        {
            return Err(SazError::InvalidArchive);
        }
    }
    Ok((chunked, codings))
}

/// Compression still applied to an entity after its saved transfer framing is removed.
#[must_use]
pub fn retained_transfer_codings(
    headers: &HeaderBlock,
    request: bool,
) -> Option<Vec<&'static str>> {
    let (_, codings) = transfer_codings(headers, request, true).ok()?;
    (!codings.is_empty()).then_some(codings)
}

fn declared_content_length(headers: &HeaderBlock) -> Result<Option<u64>, SazError> {
    let mut lengths = headers.values("content-length");
    let Some(first) = lengths.next() else {
        return Ok(None);
    };
    let parse = |value: &[u8]| {
        if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(value)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
    };
    let first = parse(first).ok_or(SazError::InvalidArchive)?;
    if lengths.any(|value| parse(value) != Some(first)) {
        return Err(SazError::InvalidArchive);
    }
    Ok(Some(first))
}

fn declared_body_mismatch(
    length: &Result<Option<u64>, SazError>,
    bytes: u64,
    chunked: bool,
    line: &str,
    request: bool,
) -> bool {
    let Ok(length) = length else {
        return true;
    };
    if chunked {
        return length.is_some();
    }
    // 304 and bodyless statuses may describe a cached entity's length.
    let status = line
        .split_ascii_whitespace()
        .nth(1)
        .and_then(|status| status.parse::<u16>().ok());
    if !request
        && status.is_some_and(|status| (100..200).contains(&status) || matches!(status, 204 | 304))
        && bytes == 0
    {
        return false;
    }
    length.is_some_and(|length| length != bytes)
}

fn copy_bounded(
    reader: &mut impl Read,
    writer: &mut impl Write,
    expected: u64,
    canceled: impl Fn() -> bool,
) -> Result<u64, SazError> {
    let mut total = 0_u64;
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        if canceled() {
            return Err(SazError::Canceled);
        }
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .filter(|total| *total <= expected)
            .ok_or(SazError::ImportLimitExceeded)?;
        writer.write_all(&buffer[..count])?;
    }
    if total != expected {
        return Err(SazError::InvalidArchive);
    }
    Ok(total)
}

fn copy_chunked(
    reader: &mut impl BufRead,
    output: &mut impl Write,
    limit: u64,
    canceled: impl Fn() -> bool,
) -> Result<(u64, HeaderBlock), SazError> {
    let mut total = 0_u64;
    let local = limit == u64::MAX;
    let trailer_limit = if local { usize::MAX } else { 64 * 1024 };
    let mut line = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        if canceled() {
            return Err(SazError::Canceled);
        }
        line.clear();
        append_bounded_line(reader, &mut line, if local { usize::MAX } else { 8192 })?;
        // Only SP and HTAB before a chunk extension can follow the hex digits.
        let mut parts = line[..line.len() - 2].splitn(2, |byte| *byte == b';');
        let length = std::str::from_utf8(parts.next().ok_or(SazError::InvalidArchive)?)
            .map_err(|_| SazError::InvalidArchive)?;
        let length = if parts.next().is_some() {
            length.trim_end_matches([' ', '\t'])
        } else {
            length
        };
        if length.is_empty() || !length.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(SazError::InvalidArchive);
        }
        let count = u64::from_str_radix(length, 16).map_err(|_| SazError::InvalidArchive)?;
        if count == 0 {
            let mut trailers = Vec::new();
            loop {
                if canceled() {
                    return Err(SazError::Canceled);
                }
                if append_bounded_line(reader, &mut trailers, trailer_limit)? == 2 {
                    break;
                }
            }
            let count = if local {
                trailers.split_inclusive(|&byte| byte == b'\n').count()
            } else {
                256
            };
            let mut fields = vec![httparse::EMPTY_HEADER; count];
            let Ok(httparse::Status::Complete((_, fields))) =
                httparse::parse_headers(&trailers, &mut fields)
            else {
                return Err(SazError::InvalidArchive);
            };
            let fields = fields
                .iter()
                .map(|field| {
                    HeaderField::from_recorded(field.name.as_bytes().to_vec(), field.value.to_vec())
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| SazError::InvalidArchive)?;
            let fields = HeaderBlock::from_fields(fields);
            let mut extra = [0_u8; 1];
            if reader.read(&mut extra)? != 0 {
                return Err(SazError::InvalidArchive);
            }
            return Ok((total, fields));
        }
        total = total
            .checked_add(count)
            .filter(|total| *total <= limit)
            .ok_or(SazError::ImportLimitExceeded)?;
        let mut remaining = count;
        while remaining > 0 {
            if canceled() {
                return Err(SazError::Canceled);
            }
            let count = usize::try_from(remaining.min(buffer.len() as u64))
                .map_err(|_| SazError::ImportLimitExceeded)?;
            reader.read_exact(&mut buffer[..count])?;
            output.write_all(&buffer[..count])?;
            remaining -= count as u64;
        }
        let mut ending = [0_u8; 2];
        reader.read_exact(&mut ending)?;
        if ending != *b"\r\n" {
            return Err(SazError::InvalidArchive);
        }
    }
}

fn append_bounded_line(
    reader: &mut impl BufRead,
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<usize, SazError> {
    let start = output.len();
    let bytes = reader
        .take((limit.saturating_sub(start) as u64).saturating_add(1))
        .read_until(b'\n', output)?;
    if output.len() > limit {
        return Err(SazError::ImportLimitExceeded);
    }
    if !output[start..].ends_with(b"\r\n") {
        return Err(SazError::InvalidArchive);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Cursor,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn zip(members: &[(&str, &[u8])], method: CompressionMethod) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in members {
            writer
                .start_file(
                    *name,
                    SimpleFileOptions::default().compression_method(method),
                )
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn index(bytes: Vec<u8>) -> (SazArchive<Cursor<Vec<u8>>>, SazIndex) {
        let mut archive = SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
        let result = archive.index(|_, _| {}, || false).unwrap();
        (archive, result)
    }

    #[test]
    fn multiplexed_requests_reject_unusable_control_fields() {
        for request in [
            "GET https://example.invalid/item HTTP/2\r\n:authority: example.invalid:65536\r\n\r\n",
            "GET /item HTTP/2\r\n:scheme: http://other.invalid/\r\n:authority: example.invalid\r\n\r\n",
            "GET https://example.invalid/item HTTP/2\r\n:authority: example.invalid\r\nHost: example.invalid:0\r\n\r\n",
            "GET https://example.invalid/item HTTP/2\r\n:authority: :443\r\n\r\n",
            "GET https://example.invalid/item HTTP/2\r\n:path: /item#red\r\n\r\n",
            "CONNECT https://example.invalid/socket HTTP/2\r\n:protocol: websocket\r\n:path: /socket\r\n\r\n",
        ] {
            let (_, result) = index(zip(
                &[
                    ("raw/1_c.txt", request.as_bytes()),
                    ("raw/1_s.txt", b"HTTP/2 204\r\n\r\n"),
                ],
                CompressionMethod::Stored,
            ));
            assert!(result.sessions[0].request.is_none());
            assert_eq!(result.issues[0].message, "Request head could not be parsed");
        }
        let (_, result) = index(zip(
            &[
                (
                    "raw/1_c.txt",
                    b"GET https://example.invalid/item%23red HTTP/2\r\n:path: /item%23red\r\n\r\n",
                ),
                ("raw/1_s.txt", b"HTTP/2 204\r\n\r\n"),
            ],
            CompressionMethod::Stored,
        ));
        assert_eq!(
            result.sessions[0]
                .request
                .as_ref()
                .unwrap()
                .request_head(&ArchiveMetadata::default())
                .unwrap()
                .target
                .path,
            "/item%23red"
        );
    }

    #[test]
    fn metric_scalars_preserve_internal_spacing_and_override_attributes() {
        let metadata = parse_metadata(
            br#"<Session><SessionMetrics Marker="attribute" Blank="kept">
                <Marker>  left &amp; right <![CDATA[<tag>]]>&#160;  </Marker>
                <Blank>   </Blank>
            </SessionMetrics></Session>"#,
        )
        .unwrap();
        assert_eq!(metadata.metrics.len(), 2);
        assert_eq!(metadata.metrics["Marker"], "left & right <tag>\u{a0}");
        assert_eq!(metadata.metrics["Blank"], "kept");
    }

    #[test]
    fn an_oversized_metric_scalar_keeps_the_request_and_other_metadata() {
        let scalar = "x".repeat(MAX_XML_ATTRIBUTE_BYTES);
        let metadata = format!(
            r#"<Session BitFlags="1"><SessionMetrics><Oversized>{scalar}<![CDATA[x]]>ignored</Oversized><Fixture>7</Fixture></SessionMetrics></Session>"#
        );
        let (_, result) = index(zip(
            &[
                (
                    "raw/1_c.txt",
                    b"GET /item HTTP/1.1\r\nHost: metrics.example.test\r\n\r\n",
                ),
                ("raw/1_s.txt", b"HTTP/1.1 204\r\n\r\n"),
                ("raw/1_m.xml", metadata.as_bytes()),
            ],
            CompressionMethod::Deflated,
        ));
        assert_eq!(result.issues.len(), 0);
        let session = &result.sessions[0];
        assert_eq!(
            session
                .request
                .as_ref()
                .unwrap()
                .request_head(&session.metadata)
                .unwrap()
                .target
                .scheme,
            "https"
        );
        assert!(session.metadata.metrics_truncated);
        assert!(!session.metadata.metrics.contains_key("Oversized"));
        assert_eq!(session.metadata.metrics["Fixture"], "7");
    }

    #[test]
    fn previously_accepted_timer_attribute_count_preserves_recorded_scheme() {
        use std::fmt::Write as _;

        let mut xml = String::from(r#"<Session BitFlags="1"><SessionTimers"#);
        for index in 0..MAX_XML_METADATA_ATTRIBUTES {
            write!(xml, " Optional{index}=\"1\"").unwrap();
        }
        xml.push_str("/></Session>");
        let (_, result) = index(zip(
            &[
                (
                    "raw/1_c.txt",
                    b"GET /path HTTP/1.1\r\nHost: fixture.example.test\r\n\r\n",
                ),
                ("raw/1_s.txt", b"HTTP/1.1 204 No Content\r\n\r\n"),
                ("raw/1_m.xml", xml.as_bytes()),
            ],
            CompressionMethod::Stored,
        ));
        assert_eq!(result.issues.len(), 0);
        let session = &result.sessions[0];
        let head = session
            .request
            .as_ref()
            .unwrap()
            .request_head(&session.metadata)
            .unwrap();
        assert_eq!(head.target.scheme, "https");
    }

    #[test]
    fn certificate_digest_is_retained_after_optional_properties_fill_the_limit() {
        use std::fmt::Write as _;

        let mut xml = String::from(
            r#"<Session><CertificateChainInfo><Certificate><CertificateInfo Key="Subject" Value="CN=Fixture"/>"#,
        );
        for n in 0..17 {
            write!(
                xml,
                r#"<CertificateInfo Key="Property{n}" Value="synthetic"/>"#
            )
            .unwrap();
        }
        let sha256 = "ab".repeat(32);
        write!(
            xml,
            r#"<CertificateInfo Key="SHA256Thumbprint" Value="{sha256}"/></Certificate></CertificateChainInfo></Session>"#,
        )
        .unwrap();
        let metadata = parse_metadata(xml.as_bytes()).unwrap();
        assert_eq!(metadata.certificate_chain.len(), 1);
        let certificate = &metadata.certificate_chain[0];
        assert_eq!(certificate.sha256, sha256);
        assert_eq!(certificate.recorded_fields.len(), 16);
        assert_eq!(certificate.recorded_fields["subject"], "CN=Fixture");
    }

    #[test]
    fn conventional_projection_budgets_an_http2_response_without_a_reason() {
        let max_head_bytes = 64;
        let original_prefix = "HTTP/2 200\nx-label: ";
        let value = "a".repeat(max_head_bytes - original_prefix.len() - 2);
        let original = format!("{original_prefix}{value}\n\n");
        let projected = format!("HTTP/1.1 200 \r\nx-label: {value}\r\n\r\n");
        for (response, metadata) in [
            (original, b"<Session/>".as_slice()),
            (
                projected,
                br#"<Session><SessionFlags><SessionFlag N="x-transmog-original-response-protocol" V="HTTP/2"/></SessionFlags></Session>"#.as_slice(),
            ),
        ] {
            let archive = zip(
                &[
                    ("raw/1_c.txt", b"GET https://edge.test/ HTTP/2\n:authority: edge.test\n\n"),
                    ("raw/1_s.txt", response.as_bytes()),
                    ("raw/1_m.xml", metadata),
                ],
                CompressionMethod::Stored,
            );
            let mut archive = SazArchive::open(
                Cursor::new(archive),
                SazImportLimits { max_head_bytes, ..SazImportLimits::default() },
            ).unwrap();
            let result = archive.index(|_, _| {}, || false).unwrap();
            assert_eq!(result.issues.len(), 0);
            assert_eq!(result.sessions[0].response.as_ref().unwrap().response_head().unwrap().status, 200);
        }
    }

    #[test]
    fn relative_http2_without_a_scheme_field_uses_recorded_saz_scheme() {
        let (_, result) = index(zip(
            &[
                (
                    "raw/1_c.txt",
                    b"GET /item HTTP/2\r\n:authority: fixture.example.test\r\n\r\n",
                ),
                ("raw/1_s.txt", b"HTTP/2 204\r\n\r\n"),
                ("raw/1_m.xml", br#"<Session BitFlags="1"/>"#),
            ],
            CompressionMethod::Stored,
        ));
        assert_eq!(result.issues.len(), 0);
        let session = &result.sessions[0];
        let head = session
            .request
            .as_ref()
            .unwrap()
            .request_head(&session.metadata)
            .unwrap();
        assert_eq!(head.target.scheme, "https");
        assert_eq!(head.target.authority, "fixture.example.test");
        assert_eq!(head.target.path, "/item");
    }

    #[test]
    fn modern_authorities_compare_ipv6_addresses_without_rewriting_spelling() {
        let (_, result) = index(zip(
            &[("raw/1_c.txt", b"GET https://[2001:db8::1]/item HTTP/2\r\n:authority: [2001:0db8:0:0:0:0:0:1]\r\nHost: [2001:db8::1]:443\r\n\r\n"),
              ("raw/1_s.txt", b"HTTP/2 204\r\n\r\n")],
            CompressionMethod::Stored,
        ));
        assert_eq!(result.issues.len(), 0);
        let head = result.sessions[0]
            .request
            .as_ref()
            .unwrap()
            .request_head(&ArchiveMetadata::default())
            .unwrap();
        assert_eq!(head.target.authority, "[2001:0db8:0:0:0:0:0:1]");
    }

    #[test]
    fn long_recorded_authority_preserves_host_and_validates_syntax() {
        let host = "a".repeat(70_000);
        let target = parse_target(&format!("HTTPS://{host}")).unwrap();
        assert_eq!(target.host, host);
        assert_eq!(target.path, "/");
        assert_eq!(target.port, 443);
        assert!(parse_target(&format!("https://name@{host}/")).is_err());
        assert!(parse_target(&format!("https://[{host}/")).is_err());
        assert!(parse_target(&format!("https://{host} bad/")).is_err());
    }

    #[test]
    fn legacy_saved_target_keeps_recorded_port_zero() {
        let (_, result) = index(zip(
            &[
                (
                    "raw/1_c.txt",
                    b"GET http://example.invalid:0/item HTTP/1.1\r\n\r\n",
                ),
                ("raw/1_s.txt", b"HTTP/1.1 502 Bad Gateway\r\n\r\n"),
            ],
            CompressionMethod::Stored,
        ));
        assert_eq!(result.issues.len(), 0);
        let head = result.sessions[0]
            .request
            .as_ref()
            .unwrap()
            .request_head(&ArchiveMetadata::default())
            .unwrap();
        assert_eq!(head.target.port, 0);
    }

    #[test]
    fn an_absolute_options_authority_with_a_star_stays_absolute() {
        let (_, result) = index(zip(
            &[
                (
                    "raw/1_c.txt",
                    b"OPTIONS http://example.invalid* HTTP/1.1\r\n\r\n",
                ),
                ("raw/1_s.txt", b"HTTP/1.1 204\r\n\r\n"),
            ],
            CompressionMethod::Stored,
        ));
        assert_eq!(result.issues.len(), 0);
        let head = result.sessions[0]
            .request
            .as_ref()
            .unwrap()
            .request_head(&ArchiveMetadata::default())
            .unwrap();
        assert_eq!(head.target.authority, "example.invalid*");
        assert_eq!(head.target.path, "/");
    }

    #[test]
    fn a_generated_host_leaves_room_for_the_full_captured_head() {
        let start = "GET http://example.invalid/item HTTP/1.1\r\n";
        let fields = "x-test: value\r\n".repeat(1024);
        let request = format!("{start}Host: example.invalid\r\n{fields}\r\n");
        let data = zip(
            &[
                ("raw/1_c.txt", request.as_bytes()),
                ("raw/1_s.txt", b"HTTP/1.1 204\r\n\r\n"),
                (
                    "raw/1_m.xml",
                    br#"<Session><SessionFlags>
                   <SessionFlag N="x-transmog-generated-request-host" V="true"/>
                   </SessionFlags></Session>"#,
                ),
            ],
            CompressionMethod::Stored,
        );
        let limits = SazImportLimits {
            max_head_bytes: start.len() + fields.len() + 2,
            ..Default::default()
        };
        let mut archive = SazArchive::open(Cursor::new(data), limits).unwrap();
        let result = archive.index(|_, _| {}, || false).unwrap();
        assert_eq!(result.issues.len(), 0);
        let session = &result.sessions[0];
        let head = session
            .request
            .as_ref()
            .unwrap()
            .request_head(&session.metadata)
            .unwrap();
        assert_eq!(head.headers.fields().len(), 1024);
    }

    #[test]
    fn a_generated_host_marker_cannot_hide_a_disagreeing_host() {
        for (target, host) in [
            ("http://example.invalid/item", "other.invalid"),
            ("http://example.invalid/item", " example.invalid"),
            ("/item", "example.invalid"),
        ] {
            let request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n");
            let (_, result) = index(zip(
                &[
                    ("raw/1_c.txt", request.as_bytes()),
                    ("raw/1_s.txt", b"HTTP/1.1 204\r\n\r\n"),
                    (
                        "raw/1_m.xml",
                        br#"<Session BitFlags="0"><SessionFlags>
                       <SessionFlag N="x-transmog-generated-request-host" V="true"/>
                       </SessionFlags></Session>"#,
                    ),
                ],
                CompressionMethod::Stored,
            ));
            assert!(result.sessions[0].request.is_none());
            assert_eq!(result.issues[0].message, "Request head could not be parsed");
        }
    }

    #[test]
    fn an_asterisk_request_charges_its_only_wire_authority_to_the_head_limit() {
        let data = zip(
            &[
                (
                    "raw/1_c.txt",
                    b"OPTIONS * HTTP/1.1\r\nHost: asterisk.example.invalid\r\n\r\n",
                ),
                ("raw/1_s.txt", b"HTTP/1.1 204\r\n\r\n"),
                (
                    "raw/1_m.xml",
                    br#"<Session BitFlags="1"><SessionFlags>
                   <SessionFlag N="x-transmog-generated-request-host" V="true"/>
                   </SessionFlags></Session>"#,
                ),
            ],
            CompressionMethod::Stored,
        );
        let limits = SazImportLimits {
            max_head_bytes: 31,
            ..Default::default()
        };
        let mut archive = SazArchive::open(Cursor::new(data), limits).unwrap();
        let result = archive.index(|_, _| {}, || false).unwrap();
        assert!(result.sessions[0].request.is_none());
        assert_eq!(result.issues[0].message, "Request head could not be parsed");
    }

    #[test]
    fn discarded_xml_does_not_consume_the_retained_index_budget() {
        let metadata = format!("<Session><!--{}--></Session>", "comment".repeat(128));
        let data = zip(
            &[
                (
                    "raw/1_c.txt",
                    b"GET http://example.invalid/item HTTP/1.1\r\n\r\n",
                ),
                ("raw/1_s.txt", b"HTTP/1.1 204\r\n\r\n"),
                ("raw/1_m.xml", metadata.as_bytes()),
            ],
            CompressionMethod::Stored,
        );
        let limits = SazImportLimits {
            max_index_bytes: 512,
            ..Default::default()
        };
        let mut archive = SazArchive::open(Cursor::new(data), limits).unwrap();
        let result = archive.index(|_, _| {}, || false).unwrap();
        assert_eq!(result.sessions.len(), 1);
        assert_eq!(result.issues.len(), 0);
    }

    #[test]
    fn stored_and_compressed_classic_archives_preserve_headers_binary_and_timings() {
        let request = b"POST /path?q=1 HTTP/1.1\r\nHost: example.invalid\r\nAuthorization: Bearer original\r\nX-Duplicate: one\r\nX-Duplicate: two\r\nContent-Length: 3\r\n\r\n\0\xffa";
        let response =
            b"HTTP/1.0 404 Custom reason\r\nContent-Encoding: gzip\r\n\r\n\x1f\x8b\0\xff";
        let metadata = br#"<Session SID="7" BitFlags="1"><SessionTimers ClientConnected="2026-10-08T23:23:35.338-07:00" DNSTime="12" ServerConnected="0001-01-01T00:00:00"/><SessionFlags><SessionFlag N="x-clientIP" V="192.0.2.25"/><SessionFlag N="ui-comments" V="&lt;script&gt;inert&lt;/script&gt;"/></SessionFlags><SessionMetrics RequestDuration="17"><TTFB>2&#48;</TTFB></SessionMetrics></Session>"#;
        for method in [CompressionMethod::Stored, CompressionMethod::Deflated] {
            let (mut archive, result) = index(zip(
                &[
                    ("raw/0007_c.txt", request),
                    ("raw/0007_s.txt", response),
                    ("raw/0007_m.xml", metadata),
                ],
                method,
            ));
            assert!(result.issues.is_empty());
            let session = &result.sessions[0];
            let head = session
                .request
                .as_ref()
                .unwrap()
                .request_head(&session.metadata)
                .unwrap();
            assert_eq!(head.target.scheme, "https");
            assert_eq!(head.target.query.as_deref(), Some("q=1"));
            assert_eq!(
                head.headers.values("x-duplicate").collect::<Vec<_>>(),
                [b"one".as_slice(), b"two".as_slice()]
            );
            assert_eq!(
                head.headers.values("authorization").next(),
                Some(b"Bearer original".as_slice())
            );
            assert_eq!(
                session.metadata.flags["ui-comments"],
                "<script>inert</script>"
            );
            assert_eq!(session.metadata.timers["DNSTime"], "12");
            assert_eq!(session.metadata.metrics["TTFB"], "20");
            assert_eq!(
                session.response.as_ref().unwrap().start_line,
                "HTTP/1.0 404 Custom reason"
            );
            let mut bytes = Vec::new();
            archive
                .copy_body(&session.request.as_ref().unwrap().body, &mut bytes, || {
                    false
                })
                .unwrap();
            assert_eq!(bytes, b"\0\xffa");
            bytes.clear();
            archive
                .copy_body(&session.response.as_ref().unwrap().body, &mut bytes, || {
                    false
                })
                .unwrap();
            assert_eq!(bytes, b"\x1f\x8b\0\xff");
        }
    }

    #[test]
    fn chunk_extensions_trailers_and_incomplete_framing_are_explicit() {
        let request = b"POST http://example.invalid/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2;example=yes\r\na\0\r\n1\r\n\xff\r\n0\r\nX-Trailer: captured\r\n\r\n";
        let (mut archive, result) = index(zip(
            &[("raw/1_c.txt", request)],
            CompressionMethod::Deflated,
        ));
        assert_eq!(result.issues[0].message, "Response was not saved");
        let mut bytes = Vec::new();
        assert_eq!(
            archive
                .copy_body(
                    &result.sessions[0].request.as_ref().unwrap().body,
                    &mut bytes,
                    || false
                )
                .unwrap(),
            3
        );
        assert_eq!(bytes, b"a\0\xff");
        for body in [
            b"2\r\nx\r\n".as_slice(),
            b"+2\r\nxx\r\n0\r\n\r\n".as_slice(),
            b"0\r\n\r\nextra".as_slice(),
        ] {
            let mut output = Vec::new();
            assert!(copy_chunked(&mut Cursor::new(body), &mut output, 1024, || false).is_err());
        }
        let metadata = br#"<Session BitFlags="100000"/>"#;
        let (mut archive, result) = index(zip(
            &[
                (
                    "raw/1_c.txt",
                    b"POST http://example.invalid/ HTTP/1.1\r\nContent-Length: 9\r\n\r\n",
                ),
                ("raw/1_m.xml", metadata),
            ],
            CompressionMethod::Stored,
        ));
        let body = &result.sessions[0].request.as_ref().unwrap().body;
        assert!(body.dropped);
        assert!(archive.copy_body(body, &mut Vec::new(), || false).is_err());
    }

    #[test]
    fn chunked_reader_rejects_invalid_size_whitespace_and_checks_trailer_cancellation() {
        for size in ["\u{a0}1", "1\u{a0}", "1\r", " 1"] {
            let input = format!("{size}\r\nx\r\n0\r\n\r\n");
            let result = copy_chunked(&mut Cursor::new(input), &mut Vec::new(), 1024, || false);
            assert!(result.is_err(), "{size:?}");
        }
        let mut input = Cursor::new(b"0\r\nX-Trailer: one\r\nX-Trailer: two\r\n\r\n");
        let polls = AtomicUsize::new(0);
        assert!(matches!(
            copy_chunked(&mut input, &mut Vec::new(), 1024, || polls
                .fetch_add(1, Ordering::Relaxed)
                > 0),
            Err(SazError::Canceled)
        ));
    }

    #[test]
    fn chunked_reader_handles_many_small_chunks_and_extensions() {
        let mut input = b"1\r\na\r\n2 ;id=1\r\nbc\r\n".repeat(16_384);
        input.extend_from_slice(b"0\r\nX-End: recorded\r\n\r\n");
        let mut output = Vec::new();
        let (bytes, trailers) =
            copy_chunked(&mut Cursor::new(input), &mut output, 49_152, || false).unwrap();
        assert_eq!(bytes, 49_152);
        assert_eq!(output, b"abc".repeat(16_384));
        assert_eq!(
            trailers.values("X-End").next(),
            Some(b"recorded".as_slice())
        );
    }

    #[test]
    fn dropped_chunked_prefix_requires_complete_unambiguous_framing() {
        let metadata = br#"<Session BitFlags="100000"/>"#;
        for (extra, chunks, eligible, readable) in [
            (
                "",
                "2\r\nab\r\n1\r\nc\r\n0\r\nX-End: yes\r\n\r\n",
                true,
                true,
            ),
            ("", "3\r\nabc\r\n", true, false),
            ("", "0\r\n\r\nextra", true, false),
            (
                "Content-Length: 3\r\n",
                "3\r\nabc\r\n0\r\n\r\n",
                false,
                false,
            ),
        ] {
            let request = format!(
                "POST http://example.invalid/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\n{extra}\r\n{chunks}"
            );
            let (mut archive, result) = index(zip(
                &[
                    ("raw/1_c.txt", request.as_bytes()),
                    ("raw/1_m.xml", metadata),
                ],
                CompressionMethod::Deflated,
            ));
            let body = &result.sessions[0].request.as_ref().unwrap().body;
            assert!(body.dropped);
            assert!(archive.copy_body(body, &mut Vec::new(), || false).is_err());
            assert_eq!(body.stored_prefix_bytes.is_some(), eligible);
            let mut prefix = Vec::new();
            let copied = archive.copy_retained_prefix(body, &mut prefix, || false);
            assert_eq!(copied.is_ok(), readable);
            if readable {
                assert_eq!(copied.unwrap(), 3);
                assert_eq!(prefix, b"abc");
                assert!(matches!(
                    archive.copy_retained_prefix(body, &mut Vec::new(), || true),
                    Err(SazError::Canceled)
                ));
            }
        }
    }

    #[test]
    fn bodyless_responses_are_complete_and_unknown_scheme_is_not_guessed() {
        let (_, result) = index(zip(
            &[
                (
                    "raw/1_c.txt",
                    b"HEAD https://example.invalid/ HTTP/1.1\r\n\r\n",
                ),
                (
                    "raw/1_s.txt",
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5000\r\n\r\n",
                ),
                (
                    "raw/2_c.txt",
                    b"GET / HTTP/1.1\r\nHost: example.invalid\r\n\r\n",
                ),
            ],
            CompressionMethod::Stored,
        ));
        assert!(!result.sessions[0].response.as_ref().unwrap().body.dropped);
        assert_eq!(result.sessions.len(), 1);
        assert!(result.issues.iter().any(|issue| issue.source_id == "2"));
    }

    #[test]
    fn malformed_metadata_and_members_do_not_erase_other_saved_sessions() {
        let metadata = br#"<!DOCTYPE Session [<!ENTITY steal SYSTEM "file:///private">]><Session BitFlags="1"/>"#;
        let (_, result) = index(zip(
            &[
                (
                    "raw/1_c.txt",
                    b"GET https://example.invalid/ HTTP/1.1\r\n\r\n",
                ),
                ("raw/1_m.xml", metadata),
                ("raw/2_c.txt", b"garbage"),
                ("raw/2_s.txt", b"HTTP/1.1 503 Not ready\r\n\r\n"),
            ],
            CompressionMethod::Stored,
        ));
        assert_eq!(result.sessions.len(), 2);
        assert!(result.sessions[1].request.is_none());
        assert!(result.sessions[1].response.is_some());
        assert!(
            result
                .issues
                .iter()
                .any(|issue| issue.message == "Session metadata could not be parsed")
        );
        assert!(parse_metadata(b"<Session><SessionFlags><SessionFlag N=\"x\" V=\"1\"/><SessionFlag N=\"x\" V=\"2\"/></SessionFlags></Session>").is_err());
    }

    #[test]
    fn marked_projection_expansion_does_not_relax_decoded_attribute_limits() {
        let metadata = |value: &str, marked: bool| {
            format!(
                "<Session{}><SessionTimers ClientConnected=\"{value}\"/><SessionFlags>{}</SessionFlags></Session>",
                if marked {
                    " TransmogXmlCharacterProjection=\"unicode-escapes\""
                } else {
                    ""
                },
                if marked {
                    "<SessionFlag N=\"x-transmog-xml-character-projection\" V=\"unicode-escapes\"/>"
                } else {
                    ""
                },
            )
        };
        let projected = "\\u{0000}".repeat(16 * 1024);
        let parsed = parse_metadata(metadata(&projected, true).as_bytes()).unwrap();
        assert_eq!(parsed.timers["ClientConnected"], "\0".repeat(16 * 1024));
        assert_eq!(parsed.timers["ClientConnected"].capacity(), 16 * 1024);
        assert!(matches!(
            parse_metadata(metadata(&projected, false).as_bytes()),
            Err(SazError::ImportLimitExceeded)
        ));
        assert!(matches!(
            parse_metadata(metadata(&"a".repeat(16 * 1024 + 1), true).as_bytes()),
            Err(SazError::ImportLimitExceeded)
        ));
        assert!(matches!(
            parse_metadata(metadata(&"\\u{0000}".repeat(16 * 1024 + 1), true).as_bytes()),
            Err(SazError::ImportLimitExceeded)
        ));
        assert!(
            parse_metadata(b"<Session TransmogXmlCharacterProjection=\"unicode-escapes\"/>")
                .is_err()
        );
        assert!(parse_metadata(b"<Session><SessionFlags><SessionFlag N=\"x-transmog-xml-character-projection\" V=\"unicode-escapes\"/></SessionFlags></Session>").is_err());
    }

    #[test]
    fn unsafe_names_directory_counts_and_cancellation_fail_before_processing() {
        for names in [
            vec!["../outside.txt"],
            vec!["raw/1_c.txt", "RAW/1_C.TXT"],
            vec!["C:/outside.txt"],
        ] {
            let members = names
                .iter()
                .map(|name| (*name, b"data".as_slice()))
                .collect::<Vec<_>>();
            assert!(matches!(
                SazArchive::open(
                    Cursor::new(zip(&members, CompressionMethod::Stored)),
                    SazImportLimits::default()
                ),
                Err(SazError::UnsafeMember)
            ));
        }
        let bytes = zip(
            &[(
                "raw/1_c.txt",
                b"GET http://example.invalid/ HTTP/1.1\r\n\r\n",
            )],
            CompressionMethod::Stored,
        );
        let mut changed = bytes.clone();
        let end = changed.len() - 22;
        changed[end + 10..end + 12].copy_from_slice(&1000_u16.to_le_bytes());
        assert!(matches!(
            SazArchive::open(
                Cursor::new(changed),
                SazImportLimits {
                    max_members: 10,
                    ..SazImportLimits::default()
                }
            ),
            Err(SazError::ImportLimitExceeded)
        ));
        let mut archive = SazArchive::open(Cursor::new(bytes), SazImportLimits::default()).unwrap();
        assert!(matches!(
            archive.index(|_, _| {}, || true),
            Err(SazError::Canceled)
        ));
    }

    #[test]
    fn inconsistent_local_headers_fail_before_indexing() {
        let bytes = zip(
            &[(
                "raw/1_c.txt",
                b"GET http://example.invalid/ HTTP/1.1\r\n\r\n",
            )],
            CompressionMethod::Stored,
        );
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        // A safe central-directory name must not hide a different local name
        // or conflicting compression, flags, timestamp, CRC or size metadata.
        for offset in [30, 8, 6, 10, 14, 18, 22] {
            let mut changed = bytes.clone();
            changed[offset] ^= 1;
            assert!(
                SazArchive::open(Cursor::new(changed), SazImportLimits::default()).is_err(),
                "accepted conflicting local header at byte {offset}"
            );
        }
    }

    #[derive(Clone)]
    struct CountedReader {
        bytes: Cursor<Arc<[u8]>>,
        read: Arc<AtomicUsize>,
    }
    impl Read for CountedReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let count = self.bytes.read(buffer)?;
            self.read.fetch_add(count, Ordering::Relaxed);
            Ok(count)
        }
    }
    impl Seek for CountedReader {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.bytes.seek(position)
        }
    }

    #[test]
    fn indexing_reads_headers_without_materializing_large_binary_bodies() {
        let body = vec![0xaa; 1024 * 1024];
        let mut message = b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n\r\n".to_vec();
        message.extend_from_slice(&body);
        let bytes = zip(&[("raw/1_s.txt", &message)], CompressionMethod::Stored);
        let read = Arc::new(AtomicUsize::new(0));
        let reader = CountedReader {
            bytes: Cursor::new(Arc::from(bytes)),
            read: read.clone(),
        };
        let mut archive = SazArchive::open(reader, SazImportLimits::default()).unwrap();
        let result = archive.index(|_, _| {}, || false).unwrap();
        let indexed_bytes = read.load(Ordering::Relaxed);
        assert!(
            indexed_bytes < 200 * 1024,
            "Indexing read {indexed_bytes} bytes"
        );
        let mut output = Vec::new();
        archive
            .copy_body(
                &result.sessions[0].response.as_ref().unwrap().body,
                &mut output,
                || false,
            )
            .unwrap();
        assert_eq!(output, body);
    }

    #[test]
    fn exact_classic_member_count_opens_without_a_zip64_locator() {
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer.start_file("raw/1_c.txt", options).unwrap();
        writer
            .write_all(b"GET http://example.invalid/ HTTP/1.1\r\n\r\n")
            .unwrap();
        for index in 1..u16::MAX {
            writer
                .start_file(format!("extras/{index}"), options)
                .unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        let end = bytes.len() - 22;
        assert_eq!(&bytes[end + 10..end + 12], &u16::MAX.to_le_bytes());
        assert_ne!(&bytes[end - 20..end - 16], b"PK\x06\x07");
        let mut reader = Cursor::new(&bytes);
        let limits = SazImportLimits::format_maximum();
        assert!(matches!(
            check_directory_bounds(
                &mut reader,
                SazImportLimits {
                    max_members: usize::from(u16::MAX) - 1,
                    ..limits
                }
            ),
            Err(SazError::ImportLimitExceeded)
        ));
        let mut archive = SazArchive::open(Cursor::new(bytes), limits).unwrap();
        assert_eq!(
            archive.index(|_, _| {}, || false).unwrap().sessions.len(),
            1
        );
    }

    #[test]
    fn zip64_directory_records_are_bounded_and_supported() {
        let mut bytes = zip(
            &[(
                "raw/1_c.txt",
                b"GET http://example.invalid/ HTTP/1.1\r\n\r\n",
            )],
            CompressionMethod::Stored,
        );
        let start = bytes.len() - 22;
        let mut end = bytes.split_off(start);
        let count = u64::from(u16::from_le_bytes([end[10], end[11]]));
        let size = u64::from(u32::from_le_bytes(end[12..16].try_into().unwrap()));
        let offset = u64::from(u32::from_le_bytes(end[16..20].try_into().unwrap()));
        bytes.extend_from_slice(b"PK\x06\x06");
        bytes.extend_from_slice(&44_u64.to_le_bytes());
        bytes.extend_from_slice(&45_u16.to_le_bytes());
        bytes.extend_from_slice(&45_u16.to_le_bytes());
        bytes.extend_from_slice(&[0; 8]);
        bytes.extend_from_slice(&count.to_le_bytes());
        bytes.extend_from_slice(&count.to_le_bytes());
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes.extend_from_slice(&offset.to_le_bytes());
        bytes.extend_from_slice(b"PK\x06\x07");
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(&(start as u64).to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        end[8..12].fill(0xff);
        end[12..20].fill(0xff);
        bytes.extend_from_slice(&end);
        let (_, result) = index(bytes.clone());
        assert_eq!(result.sessions.len(), 1);
        assert!(matches!(
            SazArchive::open(
                Cursor::new(bytes),
                SazImportLimits {
                    max_directory_bytes: 1,
                    ..SazImportLimits::default()
                }
            ),
            Err(SazError::ImportLimitExceeded)
        ));
    }

    #[test]
    fn body_crc_is_verified_when_a_lazy_body_is_read() {
        let mut message = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        message.extend_from_slice(&vec![0xaa; 100_000]);
        let mut bytes = zip(&[("raw/1_s.txt", &message)], CompressionMethod::Stored);
        // Damage body bytes past the header prefetch while keeping ZIP metadata.
        let position = bytes
            .windows(16)
            .position(|bytes| bytes == [0xaa; 16])
            .unwrap()
            + 50_000;
        bytes[position] ^= 1;
        let (mut archive, result) = index(bytes);
        assert!(result.sessions[0].response.is_some());
        assert!(
            archive
                .copy_body(
                    &result.sessions[0].response.as_ref().unwrap().body,
                    &mut Vec::new(),
                    || false
                )
                .is_err()
        );
    }
}
