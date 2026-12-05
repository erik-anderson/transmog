use std::{borrow::Cow, fmt, net::IpAddr, num::NonZeroUsize};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use transmog_control_model::BreakpointSkipKind;
use transmog_core::{
    BodySemantics, ClientIdentity, HeaderBlock, HeaderField, HttpLegVersion, RequestHead,
    ResponseHead, body_semantics, content_type_charset, decode_body_text,
    stream::{is_event_stream, is_websocket_upgrade_candidate},
};

/// A desktop rule, copied into the live controller only after validation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BreakpointRule {
    /// Stable saved rule identifier.
    pub id: String,
    /// Operator-facing rule name.
    pub name: String,
    /// Whether new exchanges may match this saved rule.
    pub enabled: bool,
    /// Frequency or group membership policy.
    pub mode: BreakpointMode,
    /// Stages to inspect.
    pub direction: BreakpointDirection,
    /// Parts of the message to edit.
    pub capture: BreakpointCapture,
    /// Conditions for a pause.
    pub filter: BreakpointFilter,
}

/// How often a matching rule can pause traffic.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointMode {
    /// Claim one matching transaction.
    Next,
    /// Pause every matching transaction.
    Every,
}

/// Request or response stage selected by the operator.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointDirection {
    /// Pause before forwarding the request.
    Request,
    /// Pause before returning the response.
    Response,
    /// Pause on both sides of matching traffic.
    Both,
}

/// Amount of message evidence available to edit.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointCapture {
    /// Edit the head without buffering the body.
    Head,
    /// Edit a head and complete bounded body together.
    Message,
}

/// How a filter group joins its members.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointFilterMode {
    /// Match when every member matches.
    #[default]
    All,
    /// Match when at least one member matches.
    Any,
}

/// Recursive live predicate group.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BreakpointFilter {
    /// Frequency or group membership policy.
    pub mode: BreakpointFilterMode,
    #[serde(default)]
    /// Immediate predicates.
    pub conditions: Vec<BreakpointCondition>,
    #[serde(default)]
    /// Nested groups.
    pub groups: Vec<Self>,
    #[serde(default)]
    /// Excludes an otherwise definite match.
    pub negate: bool,
}

/// One live filter criterion.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BreakpointCondition {
    /// Evidence field being compared.
    pub field: BreakpointField,
    /// Comparison to perform.
    pub op: BreakpointOperator,
    #[serde(default)]
    /// Operator-facing rule name.
    pub name: Option<String>,
    #[serde(default)]
    /// Comparison value.
    pub value: Option<String>,
    #[serde(default)]
    /// Inclusive end of a numeric range.
    pub upper: Option<String>,
    #[serde(default)]
    /// Excludes an otherwise definite match.
    pub negate: bool,
}

/// Available live evidence fields.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointField {
    /// Resolved local executable name.
    Executable,
    /// Running PID qualified by process birth identity.
    ProcessInstance,
    /// Observed downstream peer address.
    ClientIp,
    /// Original destination scheme.
    Scheme,
    /// Original destination host.
    Host,
    /// Original host or a proper subdomain.
    HostSubdomains,
    /// Original destination port.
    Port,
    /// Observed downstream HTTP version.
    HttpVersion,
    /// Single observed Sec-Fetch-Dest value.
    FetchDestination,
    /// Original request method token.
    Method,
    /// Full original destination URL.
    Url,
    /// Original request path without a query.
    Path,
    /// Original request path and query spelling.
    PathAndQuery,
    /// Named decoded query parameter.
    Query,
    /// Named request header occurrence.
    RequestHeader,
    /// Named request cookie.
    RequestCookie,
    /// Request media type without parameters.
    RequestContentType,
    /// Exact numeric response status or range.
    Status,
    /// Hundreds class of the response status.
    StatusClass,
    /// Named response header occurrence.
    ResponseHeader,
    /// Named Set-Cookie value.
    ResponseCookie,
    /// Response media type without parameters.
    ResponseContentType,
    /// Length of the complete decoded body.
    BodySize,
    /// Complete decodable body text.
    BodyText,
    /// Named operation in a GraphQL request envelope.
    GraphqlOperation,
    /// Copied Traffic condition lacking equivalent live evidence.
    TrafficUnavailable,
}

/// Comparison understood by a condition.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreakpointOperator {
    /// Matches a value exactly.
    Is,
    /// Matches a literal substring.
    Contains,
    /// Matches with wildcard characters.
    Wildcard,
    /// Matches a bounded regular expression.
    Regex,
    /// Matches when the field is present.
    Present,
    /// Matches values strictly above the threshold.
    GreaterThan,
    /// Matches values strictly below the threshold.
    LessThan,
    /// Matches a closed interval.
    Range,
}

/// Evidence available at one specific pause site or to a retained match preview.
#[derive(Clone, Copy, Debug)]
pub struct BreakpointEvidence<'a> {
    /// Client-facing request head.
    pub request: &'a RequestHead,
    /// Whether the client-facing method was observed.
    pub request_method_known: bool,
    /// Whether the client-facing header block was observed.
    pub request_headers_known: bool,
    /// Response head at the selected stage, when known.
    pub response: Option<&'a ResponseHead>,
    /// Observed IP address of the caller.
    pub client_addr: Option<IpAddr>,
    /// Local or remote caller attribution.
    pub caller: Option<&'a ClientIdentity>,
    /// Opaque live process instance token.
    pub process_instance: Option<&'a str>,
    /// Exact observed `HTTP` version, including the minor version for HTTP/1.
    pub http_version: Option<&'a str>,
    /// Complete decoded bytes for the current stage.
    pub body: Option<&'a [u8]>,
    /// Whether available body bytes establish the decoded size at the stop.
    pub body_size_known: bool,
    /// Effective body headers when they differ from the rule's head evidence.
    pub body_headers: Option<&'a HeaderBlock>,
}

impl<'a> BreakpointEvidence<'a> {
    /// Uses the stored body representation independently of the original response head.
    #[must_use]
    pub fn with_retained_response_body(
        self,
        body: &'a [u8],
        headers: &'a HeaderBlock,
        normalized_text: bool,
    ) -> Self {
        let body_size_known = !normalized_text
            && self
                .response
                .and_then(|head| body_charset(&head.headers).ok())
                .zip(body_charset(headers).ok())
                .is_some_and(|(original, retained)| match (original, retained) {
                    (Some(original), Some(retained)) => original.eq_ignore_ascii_case(&retained),
                    (None, None) => true,
                    _ => false,
                });
        Self {
            body: Some(body),
            body_size_known,
            body_headers: Some(headers),
            ..self
        }
    }
}

/// Missing evidence stays unknown under exclusions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BreakpointMatch {
    /// The condition or group definitely matches.
    Match,
    /// The condition or group definitely misses.
    NoMatch,
    /// The evidence needed to decide is unavailable.
    Unknown,
}

impl BreakpointMatch {
    fn negated(self, negate: bool) -> Self {
        match (self, negate) {
            (Self::Match, true) => Self::NoMatch,
            (Self::NoMatch, true) => Self::Match,
            _ => self,
        }
    }

    const fn known(matched: bool) -> Self {
        if matched { Self::Match } else { Self::NoMatch }
    }
}

/// A rule cannot be compiled for its chosen stop.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct BreakpointRuleError(String);

/// Validated bounded predicates shared by a live snapshot and preview.
#[derive(Clone, Debug)]
pub struct CompiledBreakpointRule {
    filter: CompiledGroup,
}

impl CompiledBreakpointRule {
    /// Evaluates this rule against evidence available at one stop.
    pub fn matches(&self, evidence: &BreakpointEvidence<'_>) -> BreakpointMatch {
        self.filter.matches(evidence)
    }

    /// Returns whether resolving unavailable body evidence could make this filter match.
    pub fn could_match_with_body(&self, evidence: &BreakpointEvidence<'_>) -> bool {
        self.filter.body_possibilities(evidence).0
    }
}

/// Returns a complete-message stop's skip reason when its head rules out editing the body.
pub fn breakpoint_message_skip(
    request: &RequestHead,
    response: Option<&ResponseHead>,
    headers: &HeaderBlock,
    observed_wire_size: Option<u64>,
    limit: NonZeroUsize,
) -> Option<BreakpointSkipKind> {
    if response.is_some_and(|head| breakpoint_can_add_response_body(request, head)) {
        return None;
    }
    if is_event_stream(headers)
        || request.method.eq_ignore_ascii_case("CONNECT")
        || response.is_none() && is_websocket_upgrade_candidate(headers)
        || response.is_some_and(|head| {
            body_semantics(&request.method, head.status) == BodySemantics::Forbidden
        })
    {
        return Some(BreakpointSkipKind::StreamingBody);
    }
    let length = breakpoint_content_length(headers).or(observed_wire_size);
    if length.is_none()
        && (response.is_some()
            || request.source_version != HttpLegVersion::Http1
            || headers
                .iter()
                .any(|field| field.name_eq("transfer-encoding")))
    {
        return Some(BreakpointSkipKind::StreamingBody);
    }
    if length.is_some_and(|length| length > limit.get() as u64) {
        return Some(BreakpointSkipKind::BodyTooLarge);
    }
    None
}

/// Whether an empty final response can be edited as a complete message at its head.
pub fn breakpoint_can_add_response_body(request: &RequestHead, response: &ResponseHead) -> bool {
    matches!(response.status, 204 | 205 | 304)
        && !request.method.eq_ignore_ascii_case("HEAD")
        && !request.method.eq_ignore_ascii_case("CONNECT")
}

fn breakpoint_content_length(headers: &HeaderBlock) -> Option<u64> {
    headers
        .iter()
        .find(|field| field.name_eq("content-length"))
        .and_then(|field| std::str::from_utf8(field.value()).ok())
        .and_then(|value| value.trim().parse().ok())
}

impl BreakpointRule {
    /// Validates the rule for the chosen stop and compiles bounded predicates.
    ///
    /// # Errors
    /// Returns a description of an invalid or unavailable condition.
    pub fn compile(&self) -> Result<CompiledBreakpointRule, BreakpointRuleError> {
        if self.id.is_empty()
            || self.id.len() > 128
            || !self
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return fail("A breakpoint rule needs a valid rule ID");
        }
        if self.name.trim().is_empty() || self.name.len() > 200 {
            return fail("Enter a rule name of up to 200 bytes");
        }
        let filter = CompiledGroup::compile(&self.filter, self, 0, &mut 0)?;
        Ok(CompiledBreakpointRule { filter })
    }
}

#[derive(Clone, Debug)]
struct CompiledGroup {
    mode: BreakpointFilterMode,
    negate: bool,
    conditions: Vec<CompiledCondition>,
    groups: Vec<Self>,
}

impl CompiledGroup {
    fn compile(
        filter: &BreakpointFilter,
        rule: &BreakpointRule,
        depth: usize,
        count: &mut usize,
    ) -> Result<Self, BreakpointRuleError> {
        *count += filter.conditions.len() + 1;
        if depth > 5 || *count > 128 {
            return fail(
                "A rule can have at most five nested levels and 128 groups and conditions",
            );
        }
        if filter.conditions.is_empty()
            && filter.groups.is_empty()
            && (depth != 0 || filter.mode != BreakpointFilterMode::All || filter.negate)
        {
            return fail("Add a condition to the empty filter group");
        }
        Ok(Self {
            mode: filter.mode,
            negate: filter.negate,
            conditions: filter
                .conditions
                .iter()
                .map(|item| CompiledCondition::compile(item, rule))
                .collect::<Result<_, _>>()?,
            groups: filter
                .groups
                .iter()
                .map(|group| Self::compile(group, rule, depth + 1, count))
                .collect::<Result<_, _>>()?,
        })
    }

    fn matches(&self, evidence: &BreakpointEvidence<'_>) -> BreakpointMatch {
        let wanted = BreakpointMatch::known(self.mode == BreakpointFilterMode::Any);
        let mut unknown = false;
        for result in self
            .conditions
            .iter()
            .map(|item| item.matches(evidence))
            .chain(self.groups.iter().map(|group| group.matches(evidence)))
        {
            if result == wanted {
                return wanted.negated(self.negate);
            }
            unknown |= result == BreakpointMatch::Unknown;
        }
        if unknown {
            BreakpointMatch::Unknown
        } else {
            wanted.negated(!self.negate)
        }
    }

    fn body_possibilities(&self, evidence: &BreakpointEvidence<'_>) -> (bool, bool) {
        let all = self.mode == BreakpointFilterMode::All;
        let mut yes = all;
        let mut no = !all;
        for (can_match, can_miss) in self
            .conditions
            .iter()
            .map(|condition| match condition.matches(evidence) {
                BreakpointMatch::Match => (true, false),
                BreakpointMatch::NoMatch => (false, true),
                BreakpointMatch::Unknown if condition.field.requires_body() => (true, true),
                BreakpointMatch::Unknown => (false, false),
            })
            .chain(
                self.groups
                    .iter()
                    .map(|group| group.body_possibilities(evidence)),
            )
        {
            if all {
                yes &= can_match;
                no |= can_miss;
            } else {
                yes |= can_match;
                no &= can_miss;
            }
        }
        if self.negate { (no, yes) } else { (yes, no) }
    }
}

#[derive(Clone, Debug)]
enum Predicate {
    Present,
    Exact(String),
    ExactHostIp(IpAddr),
    Contains(String),
    Pattern(Regex),
    ExactNumber(u64),
    GreaterThan(u64),
    LessThan(u64),
    Range(u64, u64),
}

#[derive(Clone, Debug)]
struct CompiledCondition {
    field: BreakpointField,
    name: Option<String>,
    predicate: Predicate,
    negate: bool,
}

impl CompiledCondition {
    fn compile(
        item: &BreakpointCondition,
        rule: &BreakpointRule,
    ) -> Result<Self, BreakpointRuleError> {
        use BreakpointField as Field;
        if item.field == Field::TrafficUnavailable {
            return fail(format!(
                "{} cannot be evaluated during a live breakpoint. Remove it or replace it with a live condition.",
                item.value.as_deref().unwrap_or("This Traffic condition")
            ));
        }
        if matches!(
            item.field,
            Field::Status
                | Field::StatusClass
                | Field::ResponseHeader
                | Field::ResponseCookie
                | Field::ResponseContentType
        ) && rule.direction != BreakpointDirection::Response
        {
            return fail(format!("{} requires a response-only stop", item.field));
        }
        if item.field == Field::GraphqlOperation
            && !matches!(
                (rule.direction, rule.mode),
                (BreakpointDirection::Request, _)
                    | (BreakpointDirection::Both, BreakpointMode::Next)
            )
        {
            return fail(
                "GraphQL operation matches the request. Choose Request, or Request and its response with Next match.",
            );
        }
        if item.field.requires_body() && rule.capture != BreakpointCapture::Message {
            return fail(format!("{} requires a complete-message stop", item.field));
        }
        Ok(Self {
            field: item.field,
            name: Self::compile_name(item)?,
            predicate: Predicate::compile(item)?,
            negate: item.negate,
        })
    }

    fn compile_name(item: &BreakpointCondition) -> Result<Option<String>, BreakpointRuleError> {
        use BreakpointField as Field;
        if !item.field.requires_name() {
            return Ok(None);
        }
        let name = item
            .name
            .as_deref()
            .filter(|name| !name.is_empty() && name.len() <= 512)
            .ok_or_else(|| BreakpointRuleError(format!("Enter a name for {}", item.field)))?;
        if matches!(item.field, Field::RequestHeader | Field::ResponseHeader)
            && http::header::HeaderName::from_bytes(name.as_bytes()).is_err()
        {
            return fail("Enter a valid HTTP header name");
        }
        if matches!(item.field, Field::RequestCookie | Field::ResponseCookie)
            && name
                .bytes()
                .any(|byte| !byte.is_ascii_graphic() || matches!(byte, b'=' | b';' | b','))
        {
            return fail("Enter a valid cookie name");
        }
        Ok(Some(name.to_owned()))
    }

    fn matches(&self, evidence: &BreakpointEvidence<'_>) -> BreakpointMatch {
        self.matches_value(evidence).negated(self.negate)
    }

    #[allow(clippy::too_many_lines)]
    fn matches_value(&self, evidence: &BreakpointEvidence<'_>) -> BreakpointMatch {
        use BreakpointField as Field;
        use BreakpointMatch::{Match, NoMatch, Unknown};
        let request = evidence.request;
        let target = &request.target;
        let name = self.name.as_deref().unwrap_or_default();
        match self.field {
            Field::Executable => match evidence.caller {
                Some(ClientIdentity::LocalProcess {
                    name: Some(name), ..
                }) => self.text(name),
                _ => Unknown,
            },
            Field::ProcessInstance => evidence
                .process_instance
                .map_or(Unknown, |value| self.text(value)),
            Field::ClientIp => evidence
                .client_addr
                .map_or(Unknown, |addr| self.text(&addr.to_string())),
            Field::Scheme => self.text(&target.scheme),
            Field::Host | Field::HostSubdomains => self.text(&target.host),
            Field::Port => self.number(u64::from(target.port)),
            Field::HttpVersion => evidence
                .http_version
                .filter(|version| !version.trim().is_empty())
                .map_or(Unknown, |version| self.text(version)),
            Field::Method if !evidence.request_method_known => Unknown,
            Field::FetchDestination
            | Field::RequestHeader
            | Field::RequestCookie
            | Field::RequestContentType
                if !evidence.request_headers_known =>
            {
                Unknown
            }
            Field::FetchDestination => {
                let mut fields = fields(&request.headers, "sec-fetch-dest");
                let Some(field) = fields.next() else {
                    return Unknown;
                };
                if field.is_redacted() || fields.next().is_some() {
                    return Unknown;
                }
                std::str::from_utf8(field.value().trim_ascii())
                    .ok()
                    .filter(|value| !value.is_empty() && value.len() <= 64)
                    .map_or(Unknown, |value| self.text(value))
            }
            Field::Method => self.text(&request.method),
            Field::Url | Field::PathAndQuery => {
                let mut url = if self.field == Field::Url {
                    format!("{}://{}{}", target.scheme, target.authority, target.path)
                } else {
                    target.path.clone()
                };
                if let Some(query) = &target.query {
                    url.push('?');
                    url.push_str(query);
                }
                self.text(&url)
            }
            Field::Path => self.text(&target.path),
            Field::Query => target.query.as_ref().map_or(NoMatch, |query| {
                Self::values(
                    url::form_urlencoded::parse(query.as_bytes())
                        .filter(|(key, _)| key == name)
                        .map(|(_, value)| self.text(&value))
                        .map(Some),
                )
            }),
            Field::RequestHeader => self.headers(&request.headers, name),
            Field::RequestCookie => self.cookies(&request.headers, "cookie", name),
            Field::RequestContentType => self.media_type(&request.headers),
            Field::Status => evidence
                .response
                .map_or(Unknown, |head| self.number(u64::from(head.status))),
            Field::StatusClass => evidence.response.map_or(Unknown, |head| {
                self.text(&format!("{}xx", head.status / 100))
            }),
            Field::ResponseHeader => evidence
                .response
                .map_or(Unknown, |head| self.headers(&head.headers, name)),
            Field::ResponseCookie => evidence.response.map_or(Unknown, |head| {
                self.cookies(&head.headers, "set-cookie", name)
            }),
            Field::ResponseContentType => evidence
                .response
                .map_or(Unknown, |head| self.media_type(&head.headers)),
            Field::BodySize => evidence
                .body
                .filter(|_| evidence.body_size_known)
                .map_or(Unknown, |body| self.number(body.len() as u64)),
            Field::BodyText => decoded_body_text(evidence).map_or(Unknown, |body| self.text(&body)),
            Field::GraphqlOperation if evidence.response.is_some() => Unknown,
            Field::GraphqlOperation => {
                let Some(body) = evidence.body else {
                    return Unknown;
                };
                if body.is_empty() {
                    return target.query.as_ref().map_or(NoMatch, |query| {
                        Self::values(
                            url::form_urlencoded::parse(query.as_bytes())
                                .filter(|(key, _)| key == "operationName")
                                .map(|(_, value)| Some(self.text(&value))),
                        )
                    });
                }
                let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
                    return Unknown;
                };
                let operation = |value: &serde_json::Value| {
                    value
                        .get("operationName")
                        .and_then(serde_json::Value::as_str)
                        .map_or(NoMatch, |value| self.text(value))
                };
                if let Some(batch) = json.as_array() {
                    BreakpointMatch::known(batch.iter().any(|value| operation(value) == Match))
                } else {
                    operation(&json)
                }
            }
            Field::TrafficUnavailable => Unknown,
        }
    }

    fn headers(&self, headers: &HeaderBlock, name: &str) -> BreakpointMatch {
        Self::values(fields(headers, name).map(|field| {
            (matches!(self.predicate, Predicate::Present))
                .then_some(BreakpointMatch::Match)
                .or_else(|| {
                    (!field.is_redacted())
                        .then(|| std::str::from_utf8(field.value()).ok())
                        .flatten()
                        .map(|value| self.text(value))
                })
        }))
    }

    fn media_type(&self, headers: &HeaderBlock) -> BreakpointMatch {
        Self::values(fields(headers, "content-type").map(|field| {
            (matches!(self.predicate, Predicate::Present))
                .then_some(BreakpointMatch::Match)
                .or_else(|| {
                    (!field.is_redacted())
                        .then(|| std::str::from_utf8(field.value()).ok())
                        .flatten()
                        .map(|value| self.text(value.split(';').next().unwrap_or_default().trim()))
                })
        }))
    }

    fn cookies(
        &self,
        headers: &HeaderBlock,
        header_name: &str,
        wanted_name: &str,
    ) -> BreakpointMatch {
        Self::values(fields(headers, header_name).map(|field| {
            if field.is_redacted() {
                return None;
            }
            let response = header_name == "set-cookie";
            Some(Self::values(
                field
                    .value()
                    .split(|byte| *byte == b';')
                    .take(if response { 1 } else { usize::MAX })
                    .filter_map(|pair| {
                        let pair = pair.trim_ascii();
                        let equal = pair.iter().position(|byte| *byte == b'=')?;
                        (pair[..equal].trim_ascii() == wanted_name.as_bytes()).then(|| {
                            if matches!(self.predicate, Predicate::Present) {
                                return Some(BreakpointMatch::Match);
                            }
                            std::str::from_utf8(pair[equal + 1..].trim_ascii())
                                .ok()
                                .map(|value| {
                                    self.text(
                                        value
                                            .strip_prefix('"')
                                            .and_then(|value| value.strip_suffix('"'))
                                            .unwrap_or(value),
                                    )
                                })
                        })
                    }),
            ))
        }))
    }

    fn values(values: impl Iterator<Item = Option<BreakpointMatch>>) -> BreakpointMatch {
        let mut unknown = false;
        for value in values {
            match value {
                Some(BreakpointMatch::Match) => return BreakpointMatch::Match,
                Some(BreakpointMatch::NoMatch) => {}
                _ => unknown = true,
            }
        }
        if unknown {
            BreakpointMatch::Unknown
        } else {
            BreakpointMatch::NoMatch
        }
    }

    fn text(&self, value: &str) -> BreakpointMatch {
        if self.field == BreakpointField::HostSubdomains
            && let Predicate::Exact(suffix) = &self.predicate
        {
            let host = self.field.normalized(value);
            return BreakpointMatch::known(
                host == *suffix
                    || host
                        .strip_suffix(suffix)
                        .and_then(|leading| leading.strip_suffix('.'))
                        .is_some_and(valid_host_labels),
            );
        }
        BreakpointMatch::known(match &self.predicate {
            Predicate::Present => true,
            Predicate::Exact(wanted) if self.field == BreakpointField::HttpVersion => {
                http_version_token(value).eq_ignore_ascii_case(wanted)
            }
            Predicate::Exact(wanted) if self.field == BreakpointField::Executable => {
                value.to_lowercase() == *wanted
            }
            Predicate::ExactHostIp(wanted) => host_ip(value) == Some(*wanted),
            Predicate::Exact(wanted) if self.field.ignore_case() => {
                let value = if self.field == BreakpointField::Host {
                    value.trim_end_matches('.')
                } else {
                    value
                };
                value.eq_ignore_ascii_case(wanted)
            }
            Predicate::Exact(wanted) => value == wanted,
            Predicate::Contains(wanted) => self.field.normalized(value).contains(wanted),
            Predicate::Pattern(regex) => regex.is_match(value),
            _ => false,
        })
    }

    fn number(&self, value: u64) -> BreakpointMatch {
        BreakpointMatch::known(match &self.predicate {
            Predicate::Present => true,
            Predicate::ExactNumber(wanted) => value == *wanted,
            Predicate::GreaterThan(min) => value > *min,
            Predicate::LessThan(max) => value < *max,
            Predicate::Range(lower, upper) => (*lower..=*upper).contains(&value),
            _ => false,
        })
    }
}

impl Predicate {
    fn compile(item: &BreakpointCondition) -> Result<Self, BreakpointRuleError> {
        if !item.field.supports(item.op) {
            return fail(format!("{} does not support this comparison", item.field));
        }
        if item.op == BreakpointOperator::Present {
            return Ok(Self::Present);
        }
        let value = item
            .value
            .as_deref()
            .ok_or_else(|| BreakpointRuleError(format!("Enter a value for {}", item.field)))?;
        if value.len() > 1024 {
            return fail("A condition value can be up to 1024 bytes");
        }
        if let Some(bounds) = item.field.numeric_bounds() {
            Self::numeric(item, value, bounds)
        } else {
            Self::text(item, value)
        }
    }

    fn numeric(
        item: &BreakpointCondition,
        value: &str,
        (floor, ceiling): (u64, u64),
    ) -> Result<Self, BreakpointRuleError> {
        use BreakpointOperator as Op;
        let parse = |value: &str| {
            value
                .parse::<u64>()
                .ok()
                .filter(|n| (floor..=ceiling).contains(n))
                .ok_or_else(|| {
                    BreakpointRuleError(format!(
                        "{} requires a number from {floor} to {ceiling}",
                        item.field
                    ))
                })
        };
        let lower = parse(value)?;
        match item.op {
            Op::Is => Ok(Self::ExactNumber(lower)),
            Op::GreaterThan => Ok(Self::GreaterThan(lower)),
            Op::LessThan => Ok(Self::LessThan(lower)),
            Op::Range => {
                let upper = parse(item.upper.as_deref().unwrap_or_default())?;
                if upper < lower {
                    return fail("The range end must be at or above its start");
                }
                Ok(Self::Range(lower, upper))
            }
            _ => fail(format!("{} requires a numeric comparison", item.field)),
        }
    }

    fn text(item: &BreakpointCondition, value: &str) -> Result<Self, BreakpointRuleError> {
        use BreakpointField as Field;
        use BreakpointOperator as Op;
        if value.is_empty() && item.op != Op::Is {
            return fail("Enter a condition value");
        }
        if item.field == Field::StatusClass
            && !matches!(value.as_bytes(), [b'1'..=b'9', b'x' | b'X', b'x' | b'X'])
        {
            return fail("Enter a status class such as 5xx");
        }
        if item.field == Field::ProcessInstance
            && !value.split_once(':').is_some_and(|(pid, birth)| {
                pid.parse::<u32>().is_ok_and(|pid| pid != 0)
                    && birth.parse::<u64>().is_ok_and(|birth| birth != 0)
            })
        {
            return fail("Select an exact running process identity in PID:birth form");
        }
        match item.op {
            Op::Is if item.field == Field::ClientIp => {
                let addr = value
                    .parse::<IpAddr>()
                    .map_err(|_| BreakpointRuleError("Enter a valid client IP address".into()))?;
                Ok(Self::Exact(addr.to_string()))
            }
            Op::Is if item.field == Field::Host => Ok(host_ip(value).map_or_else(
                || Self::Exact(item.field.normalized(value)),
                Self::ExactHostIp,
            )),
            Op::Is => Ok(Self::Exact(item.field.normalized(value))),
            Op::Contains => Ok(Self::Contains(item.field.normalized(value))),
            Op::Regex | Op::Wildcard => {
                let pattern = if item.op == Op::Wildcard {
                    wildcard(value)
                } else {
                    value.to_owned()
                };
                RegexBuilder::new(&pattern)
                    .case_insensitive(item.field.ignore_case())
                    .size_limit(128 * 1024)
                    .dfa_size_limit(256 * 1024)
                    .nest_limit(24)
                    .build()
                    .map(Self::Pattern)
                    .map_err(|error| {
                        BreakpointRuleError(format!("Invalid pattern for {}: {error}", item.field))
                    })
            }
            _ => fail(format!("{} requires a text comparison", item.field)),
        }
    }
}

impl BreakpointField {
    const fn requires_body(self) -> bool {
        matches!(
            self,
            Self::BodySize | Self::BodyText | Self::GraphqlOperation
        )
    }

    const fn requires_name(self) -> bool {
        matches!(
            self,
            Self::Query
                | Self::RequestHeader
                | Self::RequestCookie
                | Self::ResponseHeader
                | Self::ResponseCookie
        )
    }

    fn supports(self, op: BreakpointOperator) -> bool {
        use BreakpointOperator as Op;
        match op {
            Op::Is => true,
            Op::Present => self.requires_name(),
            Op::GreaterThan | Op::LessThan | Op::Range => self.numeric_bounds().is_some(),
            Op::Contains | Op::Wildcard | Op::Regex => {
                self.numeric_bounds().is_none()
                    && !matches!(
                        self,
                        Self::ProcessInstance
                            | Self::Scheme
                            | Self::HostSubdomains
                            | Self::HttpVersion
                            | Self::StatusClass
                            | Self::TrafficUnavailable
                    )
            }
        }
    }

    fn numeric_bounds(self) -> Option<(u64, u64)> {
        match self {
            Self::Status => Some((100, 999)),
            Self::Port => Some((1, u64::from(u16::MAX))),
            Self::BodySize => Some((0, u64::MAX)),
            _ => None,
        }
    }

    const fn ignore_case(self) -> bool {
        matches!(
            self,
            Self::Executable
                | Self::Scheme
                | Self::Host
                | Self::HostSubdomains
                | Self::HttpVersion
                | Self::Method
                | Self::RequestContentType
                | Self::ResponseContentType
                | Self::FetchDestination
                | Self::StatusClass
        )
    }

    fn normalized(self, text: &str) -> String {
        if self == Self::Executable {
            return text.to_lowercase();
        }
        if self == Self::HttpVersion {
            return http_version_token(text).to_ascii_lowercase();
        }
        let text = if matches!(self, Self::Host | Self::HostSubdomains) {
            text.trim_end_matches('.')
        } else {
            text
        };
        if self.ignore_case() {
            text.to_ascii_lowercase()
        } else {
            text.to_owned()
        }
    }
}

fn http_version_token(text: &str) -> &str {
    let text = text.trim();
    if text.eq_ignore_ascii_case("http/2.0") || text.eq_ignore_ascii_case("h2") {
        "http/2"
    } else if text.eq_ignore_ascii_case("http/3.0") || text.eq_ignore_ascii_case("h3") {
        "http/3"
    } else {
        text
    }
}

impl fmt::Display for BreakpointField {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Executable => "Local app",
            Self::ProcessInstance => "Running process instance",
            Self::ClientIp => "Client IP",
            Self::Scheme => "Scheme",
            Self::Host | Self::HostSubdomains => "Destination host",
            Self::Port => "Destination port",
            Self::HttpVersion => "HTTP version",
            Self::FetchDestination => "Fetch destination",
            Self::Method => "Request method",
            Self::Url => "Full URL",
            Self::Path => "Request path",
            Self::PathAndQuery => "Request path and query",
            Self::Query => "Query parameter",
            Self::RequestHeader => "Request header",
            Self::RequestCookie => "Request cookie",
            Self::RequestContentType => "Request content type",
            Self::Status => "Response status",
            Self::StatusClass => "Response status class",
            Self::ResponseHeader => "Response header",
            Self::ResponseCookie => "Response cookie",
            Self::ResponseContentType => "Response content type",
            Self::BodySize => "Decoded body size",
            Self::BodyText => "Decoded body text",
            Self::GraphqlOperation => "GraphQL operation",
            Self::TrafficUnavailable => "Unavailable Traffic condition",
        })
    }
}

fn fields<'a>(headers: &'a HeaderBlock, name: &'a str) -> impl Iterator<Item = &'a HeaderField> {
    headers
        .iter()
        .filter(move |field| field.name().eq_ignore_ascii_case(name.as_bytes()))
}

fn body_charset(headers: &HeaderBlock) -> Result<Option<Cow<'_, str>>, ()> {
    match fields(headers, "content-type").next() {
        Some(field) if field.is_redacted() => Err(()),
        Some(field) => std::str::from_utf8(field.value())
            .map(content_type_charset)
            .map_err(|_| ()),
        None => Ok(None),
    }
}

fn decoded_body_text(evidence: &BreakpointEvidence<'_>) -> Option<String> {
    let headers = evidence
        .body_headers
        .or_else(|| evidence.response.map(|head| &head.headers))
        .or_else(|| {
            evidence
                .request_headers_known
                .then_some(&evidence.request.headers)
        })?;
    decode_body_text(evidence.body?, body_charset(headers).ok()?.as_deref())
}

fn host_ip(host: &str) -> Option<IpAddr> {
    let host = host.trim_end_matches('.');
    host.strip_prefix('[')
        .and_then(|literal| literal.strip_suffix(']'))
        .unwrap_or(host)
        .parse()
        .ok()
}

fn valid_host_labels(labels: &str) -> bool {
    labels.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

fn wildcard(value: &str) -> String {
    let mut pattern = String::from("\\A");
    for character in value.chars() {
        match character {
            '*' => pattern.push_str("(?s:.*)"),
            '?' => pattern.push_str("(?s:.)"),
            literal => pattern.push_str(&regex::escape(literal.encode_utf8(&mut [0; 4]))),
        }
    }
    pattern.push_str("\\z");
    pattern
}

fn fail<T>(message: impl Into<String>) -> Result<T, BreakpointRuleError> {
    Err(BreakpointRuleError(message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use transmog_core::Target;

    fn request() -> RequestHead {
        RequestHead {
            method: "POST".into(),
            target: Target {
                scheme: "https".into(),
                authority: "api.example.test".into(),
                host: "api.example.test".into(),
                port: 443,
                path: "/graphql".into(),
                query: Some("x=%2f&x=/".into()),
            },
            headers: HeaderBlock::from_fields(vec![
                HeaderField::try_new("sec-fetch-dest", "empty").unwrap(),
                HeaderField::try_new("sec-fetch-dest", "document").unwrap(),
                HeaderField::from_redacted("authorization", Some(25)).unwrap(),
            ]),
            source_version: HttpLegVersion::Http2,
        }
    }

    fn rule(filter: &serde_json::Value) -> BreakpointRule {
        serde_json::from_value(serde_json::json!({
            "id": "scope", "name": "Selected caller", "enabled": true, "mode": "every",
            "direction": "request", "capture": "message", "filter": filter
        }))
        .unwrap()
    }

    fn evidence(request: &RequestHead) -> BreakpointEvidence<'_> {
        BreakpointEvidence {
            request,
            request_method_known: true,
            request_headers_known: true,
            response: None,
            client_addr: None,
            caller: None,
            process_instance: None,
            http_version: None,
            body: None,
            body_size_known: false,
            body_headers: None,
        }
    }

    #[test]
    fn executable_exact_and_contains_match_the_case_normalized_traffic_name() {
        let request = request();
        let caller = ClientIdentity::LocalProcess {
            pid: 14,
            name: Some("Éditeur.exe".into()),
        };
        let evidence = BreakpointEvidence {
            caller: Some(&caller),
            ..evidence(&request)
        };
        for (op, value) in [("is", "éditeur.exe"), ("contains", "édi")] {
            let compiled = rule(&serde_json::json!({
                "mode": "all", "conditions": [{"field": "executable", "op": op, "value": value}]
            }))
            .compile()
            .unwrap();
            assert_eq!(compiled.matches(&evidence), BreakpointMatch::Match);
        }
    }

    #[test]
    fn exact_host_matches_bracketed_traffic_and_expanded_authored_ipv6() {
        let mut request = request();
        for value in ["[::1]", "0:0:0:0:0:0:0:1"] {
            let compiled = rule(&serde_json::json!({"mode":"all","conditions":[
                {"field":"host","op":"is","value":value}
            ]}))
            .compile()
            .unwrap();
            for (host, expected) in [
                ("::1", BreakpointMatch::Match),
                ("[0:0:0:0:0:0:0:1]", BreakpointMatch::Match),
                ("::2", BreakpointMatch::NoMatch),
            ] {
                request.target.host = host.into();
                assert_eq!(compiled.matches(&evidence(&request)), expected);
            }
        }
    }

    #[test]
    fn exclusions_keep_missing_or_redacted_evidence_unknown() {
        let request = request();
        for condition in [
            serde_json::json!({"field":"executable","op":"is","value":"app.exe","negate":true}),
            serde_json::json!({"field":"request-header","name":"authorization","op":"contains","value":"Bearer","negate":true}),
            serde_json::json!({"field":"fetch-destination","op":"is","value":"document","negate":true}),
            serde_json::json!({"field":"body-text","op":"contains","value":"ignore","negate":true}),
        ] {
            let compiled = rule(&serde_json::json!({"mode":"all","conditions":[condition]}))
                .compile()
                .unwrap();
            assert_eq!(
                compiled.matches(&evidence(&request)),
                BreakpointMatch::Unknown
            );
        }
        let present = rule(&serde_json::json!({"mode":"all","conditions":[
            {"field":"request-header","name":"authorization","op":"present"}
        ]}))
        .compile()
        .unwrap();
        assert_eq!(present.matches(&evidence(&request)), BreakpointMatch::Match);
    }

    #[test]
    fn body_text_matches_supported_charsets_for_request_and_response() {
        let cases: &[(&str, &[u8])] = &[
            ("text/plain", b"hi"),
            ("text/plain; charset=us-ascii", b"hi"),
            ("text/plain; charset=utf-8", b"\xef\xbb\xbfhi"),
            (
                r#"text/plain; name="draft;charset=utf-16le;.txt"; charset=utf-8"#,
                b"hi",
            ),
            (
                r#"text/plain; name="draft\";charset=utf-8;.txt"; CHARSET = "UTF-16LE""#,
                b"h\0i\0",
            ),
            (r#"text/plain; charset="UTF-\8""#, b"hi"),
            ("text/plain; CHARSET = \"UTF-16LE\"", b"\xff\xfeh\0i\0"),
            ("text/plain; charset=utf-16", b"h\0i\0"),
            ("text/plain; charset=utf-16be", b"\0h\0i"),
            ("text/plain; charset=utf-32le", b"h\0\0\0i\0\0\0"),
            ("text/plain; charset=utf-32be", b"\0\0\0h\0\0\0i"),
            ("text/plain; charset=utf-32", b"h\0\0\0i\0\0\0"),
            ("text/plain; charset=utf-32", b"\0\0\xfe\xff\0\0\0h\0\0\0i"),
        ];
        let mut authored = rule(&serde_json::json!({"mode":"all","conditions":[
            {"field":"body-text","op":"is","value":"hi"}
        ]}));
        let request_rule = authored.compile().unwrap();
        authored.direction = BreakpointDirection::Response;
        let response_rule = authored.compile().unwrap();
        let mut request = request();
        for &(content_type, body) in cases {
            let headers = HeaderBlock::from_fields(vec![
                HeaderField::try_new("content-type", content_type).unwrap(),
            ]);
            request.headers = headers.clone();
            let response = ResponseHead {
                status: 200,
                headers,
                source_version: HttpLegVersion::Http2,
            };
            let request_evidence = BreakpointEvidence {
                body: Some(body),
                ..evidence(&request)
            };
            assert_eq!(
                request_rule.matches(&request_evidence),
                BreakpointMatch::Match,
                "{content_type}"
            );
            let response_evidence = BreakpointEvidence {
                response: Some(&response),
                ..request_evidence
            };
            assert_eq!(
                response_rule.matches(&response_evidence),
                BreakpointMatch::Match,
                "{content_type}"
            );
        }
    }

    #[test]
    fn invalid_or_unsupported_body_text_remains_unknown_under_exclusion() {
        let compiled = rule(&serde_json::json!({"mode":"all","conditions":[
            {"field":"body-text","op":"contains","value":"hi","negate":true}
        ]}))
        .compile()
        .unwrap();
        let request = request();
        let cases: &[(&str, &[u8])] = &[
            ("text/plain; charset=utf-8", b"\xff"),
            ("text/plain; charset=us-ascii", b"\xc3\xa9"),
            ("text/plain; charset=utf-16le", b"\0\xd8"),
            ("text/plain; charset=utf-32be", b"\0\x11\0\0"),
            ("text/plain; charset=iso-8859-1", b"ascii-compatible"),
        ];
        for &(content_type, body) in cases {
            let headers = HeaderBlock::from_fields(vec![
                HeaderField::try_new("content-type", content_type).unwrap(),
            ]);
            let captured = BreakpointEvidence {
                body: Some(body),
                body_headers: Some(&headers),
                ..evidence(&request)
            };
            assert_eq!(
                compiled.matches(&captured),
                BreakpointMatch::Unknown,
                "{content_type}"
            );
            assert!(compiled.could_match_with_body(&captured), "{content_type}");
        }
    }

    #[test]
    fn invalid_local_app_pattern_names_the_condition() {
        let result = rule(&serde_json::json!({"mode":"all","conditions":[
            {"field":"executable","op":"regex","value":"["}
        ]}))
        .compile();
        assert!(
            matches!(result, Err(error) if error.to_string().starts_with("Invalid pattern for Local app:"))
        );
    }

    #[test]
    fn rule_compilation_accepts_only_the_comparisons_offered_by_each_field() {
        for (field, op, value, accepted) in [
            ("method", "present", "", false),
            ("status", "present", "", false),
            ("body-size", "present", "", false),
            ("scheme", "contains", "http", false),
            ("host-subdomains", "regex", "example", false),
            ("http-version", "wildcard", "HTTP/*", false),
            ("process-instance", "present", "", false),
            ("status-class", "wildcard", "5*", false),
            ("status", "regex", "503", false),
            ("method", "range", "1", false),
            ("method", "wildcard", "P*", true),
            ("query", "present", "", true),
            ("request-header", "present", "", true),
            ("response-cookie", "regex", "yes|no", true),
            ("status", "range", "503", true),
            ("scheme", "is", "https", true),
            ("host-subdomains", "is", "example.test", true),
            ("http-version", "is", "HTTP/2", true),
            ("process-instance", "is", "12:34", true),
            ("status-class", "is", "5xx", true),
        ] {
            let mut authored = rule(&serde_json::json!({"mode":"all","conditions":[
                {"field": field, "op": op, "name": "sample", "value": value, "upper": "599"}
            ]}));
            authored.direction = BreakpointDirection::Response;
            assert_eq!(authored.compile().is_ok(), accepted, "{field} / {op}");
        }
    }

    #[test]
    fn cheap_predicates_keep_graphql_body_admission_caller_scoped() {
        let request = request();
        let compiled = rule(&serde_json::json!({"mode":"all","conditions":[
            {"field":"executable","op":"is","value":"app.exe"},
            {"field":"path-and-query","op":"is","value":"/graphql?x=%2f&x=/"},
            {"field":"graphql-operation","op":"is","value":"Checkout"}
        ]}))
        .compile()
        .unwrap();
        let mut captured = evidence(&request);
        assert!(!compiled.could_match_with_body(&captured));
        let other = ClientIdentity::LocalProcess {
            pid: 5,
            name: Some("other.exe".into()),
        };
        captured.caller = Some(&other);
        assert!(!compiled.could_match_with_body(&captured));
        let caller = ClientIdentity::LocalProcess {
            pid: 4,
            name: Some("APP.EXE".into()),
        };
        captured.caller = Some(&caller);
        assert!(compiled.could_match_with_body(&captured));
        captured.body = Some(br#"{"operationName":"Inventory"}"#);
        assert_eq!(compiled.matches(&captured), BreakpointMatch::NoMatch);
        captured.body = Some(br#"{"operationName":"Checkout"}"#);
        assert_eq!(compiled.matches(&captured), BreakpointMatch::Match);
    }

    #[test]
    fn graphql_operation_can_only_qualify_a_request_message() {
        let request = request();
        let mut evidence = evidence(&request);
        evidence.body = Some(br#"{"operationName":"Checkout"}"#);
        let mut authored = rule(&serde_json::json!({"mode":"all","conditions":[
            {"field":"graphql-operation","op":"is","value":"Checkout"}
        ]}));
        let compiled = authored.compile().unwrap();
        assert_eq!(compiled.matches(&evidence), BreakpointMatch::Match);

        authored.direction = BreakpointDirection::Both;
        assert!(authored.compile().is_err());
        authored.mode = BreakpointMode::Next;
        let paired = authored.compile().unwrap();
        assert_eq!(paired.matches(&evidence), BreakpointMatch::Match);
        let response = ResponseHead {
            status: 200,
            headers: HeaderBlock::new(),
            source_version: HttpLegVersion::Http2,
        };
        evidence.response = Some(&response);
        assert_eq!(paired.matches(&evidence), BreakpointMatch::Unknown);

        authored.direction = BreakpointDirection::Response;
        for mode in [BreakpointMode::Next, BreakpointMode::Every] {
            authored.mode = mode;
            assert!(
                authored
                    .compile()
                    .unwrap_err()
                    .to_string()
                    .contains("Choose Request")
            );
        }
    }
}
