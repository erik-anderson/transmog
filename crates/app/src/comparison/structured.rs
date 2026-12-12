//! Native comparison over frozen snapshots, using the ordinary isolated format readers.
use super::{AppError, Application, CancelOnDrop, FrozenBytes, Operation, error, token};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use transmog_extension_registry::Registry;
use transmog_extensions::{
    BodyReference, BytePage, Diagnostic, Direction, Invocation, Limits, MessageInput, Node,
    ParseStatus, Presentation, Value, VisualizationDocument, VisualizationInput, VisualizationStep,
};

/// A native visualization; no extension identity, live worker or executable UI is exposed.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredComparison {
    /// Identity of this frozen result, independent of later comparison choices.
    pub id: String,
    /// Uses exactly the same inert presentation contract as extension results.
    pub document: VisualizationDocument,
}

struct Worker {
    registry: Registry,
    owner: String,
    canceled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    finished: bool,
}
impl Drop for Worker {
    fn drop(&mut self) {
        if !self.finished {
            self.canceled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.registry.deactivate_owner(&self.owner);
    }
}

impl Application {
    /// Compares fields from two frozen bodies through an explicitly selected enabled reader.
    /// # Errors
    /// Returns expired snapshots, unavailable codecs/readers, cancellation or bounded-work errors.
    pub async fn comparison_fields(
        &self,
        id: &str,
        section: &str,
        format: &str,
        operation_id: &str,
        page_id: &str,
    ) -> Result<StructuredComparison, AppError> {
        if !["protobuf", "bond", "msgpack", "cbor", "bson"].contains(&format) {
            return Err(error("Choose a supported binary format"));
        }
        let snapshot = self.comparisons.get(id)?;
        let messages = match section {
            "Request" => [
                snapshot.left.request.as_ref(),
                snapshot.right.request.as_ref(),
            ],
            "Response" => [
                snapshot.left.response.as_ref(),
                snapshot.right.response.as_ref(),
            ],
            _ => return Err(error("Choose Request or Response")),
        };
        let op = self.comparisons.begin(&format!("fields:{operation_id}"))?;
        let _cancel = CancelOnDrop(op.canceled.clone());
        if !self.visualizer_snapshot_current(page_id) {
            return Err(error("The comparison page is hidden, closed or expired"));
        }
        let mut parsed = Vec::new();
        for message in messages {
            op.check()?;
            let message =
                message.ok_or_else(|| error("The selected body boundary is unavailable"))?;
            let body = &message.body;
            if !body.complete || body.length.is_none() {
                return Err(error(
                    "Field comparison needs complete bodies on both sides",
                ));
            }
            if body.representation == "encoded entity bytes" {
                // Validate the original occurrences before normalized codec metadata is used.
                if message.headers.iter().any(|field| {
                    field.name().eq_ignore_ascii_case(b"content-encoding") && field.is_redacted()
                }) {
                    return Err(error("Content-coding metadata is redacted"));
                }
                transmog_content::ContentCodingStack::from_headers(
                    &message.headers,
                    transmog_content::ContentLimits::default().max_coding_layers(),
                )
                .map_err(|_| error("Content-coding metadata is invalid or unsupported"))?;
            }
            let data = body
                .data
                .clone()
                .ok_or_else(|| error("Frozen body bytes unavailable"))?;
            let codings = body.codings.clone();
            let length = body.length;
            let canceled = op.canceled.clone();
            let mut bytes = tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current()
                    .block_on(FrozenBytes::open(&data, &codings, length, canceled))
            })
            .await
            .map_err(|_| error("Frozen body read failed"))??;
            op.check()?;
            let document =
                parse(self.extensions(), format, &mut bytes, &message.headers, &op).await?;
            parsed.push((document, bytes));
        }
        let section = section.to_owned();
        let format = format.to_owned();
        let document = tokio::task::spawn_blocking(move || {
            let [(left, left_bytes), (right, right_bytes)] = parsed.as_mut_slice() else {
                return Err(error("Field comparison needs two bodies"));
            };
            compare(left, left_bytes, right, right_bytes, &section, &format)
        })
        .await
        .map_err(|_| error("Field comparison failed"))??;
        op.check()?;
        Ok(StructuredComparison {
            id: token()?,
            document,
        })
    }
}

async fn parse(
    registry: Registry,
    format: &str,
    bytes: &mut FrozenBytes,
    headers: &transmog_core::HeaderBlock,
    op: &Operation,
) -> Result<VisualizationDocument, AppError> {
    let owner = format!("comparison-{}", token()?);
    let mut worker = Worker {
        registry: registry.clone(),
        owner: owner.clone(),
        canceled: op.canceled.clone(),
        finished: false,
    };
    let contribution = format!("{format}-response");
    let startup = registry.clone();
    let startup_owner = owner.clone();
    let canceled = op.canceled.clone();
    let instance = tokio::task::spawn_blocking(move || {
        startup.activate_cancellable(&startup_owner, "net.transmog.binary", &contribution, || {
            canceled.load(std::sync::atomic::Ordering::Acquire)
        })
    })
    .await
    .map_err(|_| error("Format reader startup failed"))?
    .map_err(|failure| error(&failure.message))?;
    let runner = worker
        .registry
        .runner(&worker.owner, &instance.id)
        .map_err(|_| error("Format reader unavailable"))?;
    let input = reader_input(
        instance.id,
        bytes.len,
        content_types(
            headers,
            instance
                .declaration
                .inputs
                .response
                .permits_header("content-type"),
            instance.declaration.limits.input_bytes,
        )?,
    );
    let mut invocation = Invocation::Visualize {
        input: Box::new(input),
    };
    for _ in 0..crate::visualizers::MAX_READER_ROUNDS {
        op.check()?;
        let step = tokio::select! {
            result = runner.invoke(invocation) => result.map_err(|failure| error(&failure.message))?,
            failure = wait_canceled(op) => return Err(failure),
        };
        op.check()?;
        match step {
            VisualizationStep::Document { document } => {
                if !comparable(&document) {
                    return Err(error(
                        "Field comparison requires materialized fields over the frozen body; derived or deferred evidence remains available in its source viewer",
                    ));
                }
                worker.finished = true;
                return Ok(document);
            }
            VisualizationStep::NeedInput { reads, token } => {
                let mut pages = Vec::new();
                for read in reads {
                    let start = read
                        .offset
                        .parse::<usize>()
                        .map_err(|_| error("Invalid reader offset"))?;
                    let end = start
                        .checked_add(read.max_bytes)
                        .ok_or_else(|| error("Invalid reader range"))?;
                    if read.source_id != "body" || read.max_bytes > 65_536 || end > bytes.len {
                        return Err(error("Format reader requested unavailable evidence"));
                    }
                    let mut page = vec![0; read.max_bytes];
                    bytes.read_at(start, &mut page)?;
                    pages.push(BytePage {
                        source_id: read.source_id,
                        offset: read.offset,
                        bytes: page,
                    });
                }
                invocation = Invocation::Resume { token, pages };
            }
            _ => {
                return Err(error(
                    "This format reader requested evidence outside the frozen body",
                ));
            }
        }
    }
    Err(error("Format reader exceeded the continuation limit"))
}

fn reader_input(
    instance_id: String,
    byte_length: usize,
    headers: Vec<transmog_extensions::Header>,
) -> VisualizationInput {
    VisualizationInput {
        instance_id,
        exchange_id: "comparison".into(),
        request_number: "1".into(),
        generation: "1".into(),
        direction: Direction::Response,
        request: None,
        response: Some(MessageInput {
            evidence_id: "frozen".into(),
            headers,
            body: Some(BodyReference {
                source_id: "body".into(),
                length: byte_length.to_string(),
                availability: "complete".into(),
            }),
            method: None,
            path: None,
            status: None,
        }),
    }
}

struct Field<'a> {
    name: String,
    node: &'a Node,
    wire: String,
}

fn content_types(
    block: &transmog_core::HeaderBlock,
    permitted: bool,
    mut remaining: usize,
) -> Result<Vec<transmog_extensions::Header>, AppError> {
    if !permitted {
        return Ok(vec![]);
    }
    crate::visualizers::project_headers(block, &["content-type".into()], &mut remaining)
}

fn comparable(document: &VisualizationDocument) -> bool {
    if !document.sources.is_empty() {
        return false;
    }
    let mut pending = document.roots.iter().collect::<Vec<_>>();
    while let Some(node) = pending.pop() {
        if node.children_token.is_some() || node.spans.iter().any(|span| span.source_id != "body") {
            return false;
        }
        pending.extend(&node.children);
    }
    true
}
async fn wait_canceled(op: &Operation) -> AppError {
    loop {
        if let Err(failure) = op.check() {
            return failure;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}
fn hash_range(
    bytes: &mut FrozenBytes,
    hash: &mut Sha256,
    start: usize,
    end: usize,
) -> Result<(), AppError> {
    let mut block = [0; 8192];
    for offset in (start..end).step_by(block.len()) {
        let length = block.len().min(end - offset);
        bytes.read_at(offset, &mut block[..length])?;
        hash.update(&block[..length]);
    }
    Ok(())
}

fn wire(node: &Node, bytes: &mut FrozenBytes, framing_only: bool) -> Result<String, AppError> {
    let mut hash = Sha256::new();
    for span in &node.spans {
        let start = span.offset.parse::<usize>().unwrap_or(usize::MAX);
        let length = span.length.parse::<usize>().unwrap_or(usize::MAX);
        let Some(end) = start.checked_add(length).filter(|end| *end <= bytes.len) else {
            continue;
        };
        // Exclude child values, preserving every framing byte, including trailers
        // and gaps between children. Overlapping alternative spans count once.
        let mut covered =
            if framing_only && matches!(node.value, Some(Value::Object | Value::Array)) {
                node.children
                    .iter()
                    .flat_map(|child| &child.spans)
                    .filter(|child| child.source_id == span.source_id)
                    .filter_map(|child| {
                        let offset = child.offset.parse::<usize>().ok()?;
                        let length = child.length.parse::<usize>().ok()?;
                        Some((offset.max(start), offset.checked_add(length)?.min(end)))
                    })
                    .filter(|(start, end)| start < end)
                    .collect::<Vec<_>>()
            } else {
                vec![]
            };
        covered.sort_unstable();
        let mut cursor = start;
        for (start, end) in covered {
            if cursor < start {
                hash_range(bytes, &mut hash, cursor, start)?;
            }
            cursor = cursor.max(end);
        }
        hash_range(bytes, &mut hash, cursor, end)?;
    }
    Ok(hex::encode(hash.finalize()))
}

fn flatten<'a>(
    nodes: &'a [Node],
    bytes: &mut FrozenBytes,
    path: &str,
    label: &str,
    result: &mut BTreeMap<String, Field<'a>>,
) -> Result<(), AppError> {
    let mut occurrences = BTreeMap::<String, usize>::new();
    for node in nodes {
        let label_name = node.name.strip_prefix("Partial ").unwrap_or(&node.name);
        let ordinal_entry = label_name
            .strip_prefix('[')
            .and_then(|name| name.strip_suffix(']'))
            .is_some_and(|index| index.parse::<usize>().is_ok());
        let key = node.children.iter().find(|child| {
            child.name == "Key" || (ordinal_entry && child.name.split(" · ").next() == Some("Key"))
        });
        let name = if let Some(key) = key {
            // Full encoded keys, including previewed/non-string keys, establish identity.
            format!("key:{}", wire(key, bytes, false)?)
        } else {
            label_name
                .split(" · ")
                .next()
                .unwrap_or(label_name)
                .to_owned()
        };
        let occurrence = occurrences.entry(name.clone()).or_default();
        *occurrence += 1;
        let next = format!("{path}/{name}#{}", *occurrence);
        let display = format!(
            "{label}/{} [{}]",
            label_name.split(" · ").next().unwrap_or(label_name),
            *occurrence
        );
        result.insert(
            next.clone(),
            Field {
                name: display.clone(),
                node,
                wire: wire(node, bytes, true)?,
            },
        );
        flatten(&node.children, bytes, &next, &display, result)?;
    }
    Ok(())
}

fn node(id: String, name: String, value: Option<Value>, children: Vec<Node>) -> Node {
    Node {
        id,
        name,
        value,
        format: None,
        spans: vec![],
        children,
        children_token: None,
        presentation: None,
    }
}
fn field_value(field: Option<&Field<'_>>, complete: bool) -> Value {
    field.map_or_else(
        || {
            Value::String(
                if complete {
                    "Absent"
                } else {
                    "Unresolved; parse incomplete"
                }
                .into(),
            )
        },
        |field| {
            if matches!(field.node.value, Some(Value::Bytes)) {
                Value::String(format!("Bytes · SHA-256 {}", field.wire))
            } else if matches!(field.node.value, Some(Value::Object | Value::Array)) {
                Value::String(
                    if matches!(field.node.value, Some(Value::Array)) {
                        "Array (container)"
                    } else {
                        "Object (container)"
                    }
                    .into(),
                )
            } else {
                field.node.value.clone().unwrap_or(Value::Object)
            }
        },
    )
}

fn side_node(id: String, name: &str, field: Option<&Field<'_>>, complete: bool) -> Node {
    let mut result = node(id, name.into(), Some(field_value(field, complete)), vec![]);
    result.format = field.and_then(|field| field.node.format.clone());
    result
}

fn finding(
    index: usize,
    left: Option<&Field<'_>>,
    right: Option<&Field<'_>>,
    complete: bool,
) -> Node {
    let id = format!("field.{index}");
    let state = match (left, right, complete) {
        (None, _, true) => "added",
        (_, None, true) => "removed",
        (None, _, false) | (_, None, false) => "unresolved",
        _ => "changed",
    };
    let name = left.or(right).map_or("Field", |field| field.name.as_str());
    let source = |field: Option<&Field<'_>>| {
        field.map_or_else(
            || "No matched field".into(),
            |field| {
                field
                    .node
                    .spans
                    .iter()
                    .map(|span| format!("decoded offset {} · {} bytes", span.offset, span.length))
                    .collect::<Vec<_>>()
                    .join("; ")
            },
        )
    };
    let reason = if left
        .zip(right)
        .is_some_and(|(a, b)| a.node.value == b.node.value && a.node.format == b.node.format)
    {
        "Wire encoding differs"
    } else {
        "Type, value or occurrence differs"
    };
    node(
        id.clone(),
        format!("{} · {state}", name.chars().take(100).collect::<String>()),
        None,
        vec![
            side_node(format!("{id}.left"), "Left", left, complete),
            side_node(format!("{id}.right"), "Right", right, complete),
            node(
                format!("{id}.evidence"),
                "Evidence".into(),
                None,
                vec![
                    node(
                        format!("{id}.path"),
                        "Field path".into(),
                        Some(Value::String(name.to_owned())),
                        vec![],
                    ),
                    node(
                        format!("{id}.reason"),
                        "Change".into(),
                        Some(Value::String(reason.into())),
                        vec![],
                    ),
                    node(
                        format!("{id}.source"),
                        "Source ranges".into(),
                        Some(Value::String(format!(
                            "Left: {}\nRight: {}",
                            source(left),
                            source(right)
                        ))),
                        vec![],
                    ),
                ],
            ),
        ],
    )
}

fn outcome(changes: usize, equal: usize, complete: bool) -> String {
    let findings = format!("{changes} field findings");
    let coverage = if complete {
        "Both bodies fully parsed."
    } else {
        "Coverage incomplete; unmatched fields remain unresolved."
    };
    format!("{findings} · {equal} equal parsed fields. {coverage}")
}

fn compare(
    left: &VisualizationDocument,
    left_bytes: &mut FrozenBytes,
    right: &VisualizationDocument,
    right_bytes: &mut FrozenBytes,
    section: &str,
    format: &str,
) -> Result<VisualizationDocument, AppError> {
    let mut a = BTreeMap::new();
    let mut b = BTreeMap::new();
    flatten(&left.roots, left_bytes, "", "", &mut a)?;
    flatten(&right.roots, right_bytes, "", "", &mut b)?;
    let complete = left.status == ParseStatus::Complete && right.status == ParseStatus::Complete;
    let mut roots = Vec::new();
    let mut changes = 0;
    let mut equal = 0;
    for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
        let left = a.get(key);
        let right = b.get(key);
        if left.zip(right).is_some_and(|(left, right)| {
            left.node.value == right.node.value
                && left.node.format == right.node.format
                && left.wire == right.wire
        }) {
            equal += 1;
            continue;
        }
        changes += 1;
        roots.push(finding(roots.len(), left, right, complete));
    }
    let diagnostics = left
        .diagnostics
        .iter()
        .map(|item| ("Left", item))
        .chain(right.diagnostics.iter().map(|item| ("Right", item)))
        .map(|(side, item)| Diagnostic {
            code: item.code.clone(),
            message: format!("{side}: {}", item.message),
            node_id: None,
        })
        .collect::<Vec<_>>();
    let limited = left.status == ParseStatus::Limited || right.status == ParseStatus::Limited;
    if roots.is_empty() {
        roots.push(node(
            "equal".into(),
            if complete {
                "No field changes"
            } else {
                "No differences in parsed fields; coverage incomplete"
            }
            .into(),
            None,
            vec![],
        ));
    }
    let mut document = VisualizationDocument {
        title: format!(
            "{section} · {} field comparison",
            match format {
                "msgpack" => "MessagePack",
                "cbor" => "CBOR",
                "bson" => "BSON",
                "bond" => "Bond Compact Binary",
                _ => "Protobuf",
            }
        ),
        summary: Some(outcome(changes, equal, complete)),
        status: if limited {
            ParseStatus::Limited
        } else if complete {
            ParseStatus::Complete
        } else {
            ParseStatus::Partial
        },
        updates: Some(transmog_extensions::UpdatePolicy::Final),
        presentation: Presentation::Tree,
        roots,
        sources: vec![],
        diagnostics,
    };
    // Each reader result has already passed the extension protocol checks.
    // Validate the derived presentation in groups, since a native finding
    // includes both sides and can be much larger than its input nodes.
    let all = std::mem::take(&mut document.roots);
    for group in all.chunks(128) {
        document.roots = group.to_vec();
        document
            .validate(&BTreeMap::new(), Limits::default())
            .map_err(|_| error("Field comparison produced invalid presentation data"))?;
    }
    document.roots = all;
    Ok(document)
}

#[cfg(test)]
mod tests {
    use super::*;
    use transmog_extensions::Span;

    fn compare(
        left: &VisualizationDocument,
        left_bytes: &[u8],
        right: &VisualizationDocument,
        right_bytes: &[u8],
        section: &str,
        format: &str,
    ) -> Result<VisualizationDocument, AppError> {
        let source = |data: &[u8]| {
            use std::io::Write as _;
            let mut buffer = crate::body_buffer::BodyBuffer::default();
            buffer.write_all(data).unwrap();
            FrozenBytes {
                data: std::sync::Arc::new(buffer),
                len: data.len(),
                canceled: std::sync::Arc::default(),
            }
        };
        super::compare(
            left,
            &mut source(left_bytes),
            right,
            &mut source(right_bytes),
            section,
            format,
        )
    }

    #[test]
    fn comparison_retains_only_declared_format_metadata_without_reapplying_codings() {
        let mut hidden =
            transmog_core::HeaderField::try_new("Content-Type", "application/cbor-seq").unwrap();
        hidden.redact_value();
        let block = transmog_core::HeaderBlock::from_fields(vec![
            transmog_core::HeaderField::try_new("Content-Type", "application/cbor-seq").unwrap(),
            transmog_core::HeaderField::try_new("Content-Encoding", "gzip").unwrap(),
            transmog_core::HeaderField::try_new("Authorization", "private").unwrap(),
            hidden,
        ]);
        assert_eq!(
            content_types(&block, false, Limits::default().input_bytes).unwrap(),
            []
        );
        let projected = content_types(&block, true, Limits::default().input_bytes).unwrap();
        assert_eq!(projected.len(), 2);
        assert_eq!(
            projected[0].value.as_deref(),
            Some(b"application/cbor-seq".as_slice())
        );
        assert!(projected[1].redacted && projected[1].value.is_none());
        let long = transmog_core::HeaderBlock::from_fields(vec![
                transmog_core::HeaderField::try_new(
                    "Content-Type",
                    "x".repeat(4096)
                )
                .unwrap();
                20
            ]);
        assert_eq!(
            content_types(&long, true, Limits::default().input_bytes)
                .unwrap()
                .len(),
            20
        );
        assert!(content_types(&long, true, 4096).is_err());
    }

    #[test]
    fn partial_containers_align_known_children_without_losing_changed_values() {
        let left = doc(
            vec![field(
                "Value 1",
                Value::Array,
                0,
                3,
                vec![field("Item 1", Value::Integer("1".into()), 1, 1, vec![])],
            )],
            ParseStatus::Complete,
        );
        let right = doc(
            vec![field(
                "Partial Value 1",
                Value::Array,
                0,
                3,
                vec![field("Item 1", Value::Integer("2".into()), 1, 1, vec![])],
            )],
            ParseStatus::Malformed,
        );
        let result = compare(
            &left,
            &[0x82, 1, 3],
            &right,
            &[0x82, 2, 255],
            "Response",
            "cbor",
        )
        .unwrap();
        assert_eq!(result.status, ParseStatus::Partial);
        assert!(
            result
                .roots
                .iter()
                .any(|node| node.name.contains("Item 1") && node.name.ends_with("changed"))
        );
    }
    #[test]
    fn finding_labels_keep_the_state_and_complete_path_when_shortened() {
        let name = "long".repeat(100);
        let left = doc(
            vec![field(&name, Value::Integer("1".into()), 0, 1, vec![])],
            ParseStatus::Complete,
        );
        let right = doc(
            vec![field(&name, Value::Integer("2".into()), 0, 1, vec![])],
            ParseStatus::Complete,
        );
        let result = compare(&left, &[1], &right, &[2], "Response", "protobuf").unwrap();
        assert!(result.roots[0].name.ends_with("changed"));
        let evidence = result.roots[0]
            .children
            .iter()
            .find(|child| child.name == "Evidence")
            .unwrap();
        assert!(
            matches!(&evidence.children.iter().find(|child| child.name == "Field path").unwrap().value, Some(Value::String(value)) if value.contains(&name))
        );
    }
    #[test]
    fn parser_limits_remain_limited_in_native_findings() {
        let value = doc(vec![], ParseStatus::Limited);
        assert_eq!(
            compare(&value, &[], &value, &[], "Response", "bond")
                .unwrap()
                .status,
            ParseStatus::Limited
        );
    }
    #[test]
    fn deferred_or_foreign_sources_cannot_prove_field_equality() {
        let mut node = field("Field 1", Value::Object, 0, 1, vec![]);
        node.children_token = Some("deferred".into());
        assert!(!comparable(&doc(vec![node.clone()], ParseStatus::Complete)));
        node.children_token = None;
        node.spans[0].source_id = "derived".into();
        assert!(!comparable(&doc(vec![node], ParseStatus::Complete)));
    }

    fn field(name: &str, value: Value, offset: usize, length: usize, children: Vec<Node>) -> Node {
        let mut result = node(
            format!("n{offset}-{length}"),
            name.into(),
            Some(value),
            children,
        );
        result.spans.push(Span {
            source_id: "body".into(),
            offset: offset.to_string(),
            length: length.to_string(),
        });
        result
    }
    fn doc(roots: Vec<Node>, status: ParseStatus) -> VisualizationDocument {
        VisualizationDocument {
            title: "Test".into(),
            summary: None,
            status,
            updates: None,
            presentation: Presentation::Tree,
            roots,
            sources: vec![],
            diagnostics: vec![],
        }
    }
    fn entry(key: &str, offset: usize, value: i32) -> Node {
        field(
            &format!("Key {key}"),
            Value::Object,
            offset,
            3,
            vec![
                field("Key", Value::String(key.into()), offset, 2, vec![]),
                field(
                    "Value",
                    Value::Integer(value.to_string()),
                    offset + 2,
                    1,
                    vec![],
                ),
            ],
        )
    }
    fn map(entries: Vec<Node>, size: usize) -> VisualizationDocument {
        doc(
            vec![field("Value 1", Value::Object, 0, size, entries)],
            ParseStatus::Complete,
        )
    }
    #[test]
    fn matches_keys_across_reordering_and_keeps_duplicate_occurrence_order() {
        let left = map(vec![entry("a", 1, 1), entry("b", 4, 2)], 7);
        let right = map(vec![entry("b", 1, 2), entry("a", 4, 1)], 7);
        let result = compare(
            &left,
            &[0x82, 0x61, b'a', 1, 0x61, b'b', 2],
            &right,
            &[0x82, 0x61, b'b', 2, 0x61, b'a', 1],
            "Response",
            "msgpack",
        )
        .unwrap();
        assert_eq!(result.roots[0].name, "No field changes");
        let left = map(vec![entry("a", 1, 1), entry("a", 4, 2)], 7);
        let right = map(vec![entry("a", 1, 2), entry("a", 4, 1)], 7);
        let result = compare(
            &left,
            &[0x82, 0x61, b'a', 1, 0x61, b'a', 2],
            &right,
            &[0x82, 0x61, b'a', 2, 0x61, b'a', 1],
            "Response",
            "msgpack",
        )
        .unwrap();
        assert_eq!(result.roots.len(), 2);
        assert!(
            result
                .roots
                .iter()
                .any(|node| node.name.contains("Key a [2]"))
        );
    }
    #[test]
    fn typed_bond_map_keys_match_across_entry_reordering() {
        let pair = |index, key: u8, value: u8, offset| {
            field(
                &format!("[{index}]"),
                Value::Object,
                offset,
                2,
                vec![
                    field(
                        "Key · uint8",
                        Value::Integer(key.to_string()),
                        offset,
                        1,
                        vec![],
                    ),
                    field(
                        "Value · uint8",
                        Value::Integer(value.to_string()),
                        offset + 1,
                        1,
                        vec![],
                    ),
                ],
            )
        };
        let map = |pairs| {
            doc(
                vec![field("Field 0 · map", Value::Array, 0, 8, pairs)],
                ParseStatus::Complete,
            )
        };
        let left = map(vec![pair(0, 1, 11, 4), pair(1, 2, 22, 6)]);
        let right = map(vec![pair(0, 2, 22, 4), pair(1, 1, 11, 6)]);
        let result = compare(
            &left,
            &[13, 3, 3, 2, 1, 11, 2, 22, 0],
            &right,
            &[13, 3, 3, 2, 2, 22, 1, 11, 0],
            "Response",
            "bond",
        )
        .unwrap();
        assert_eq!(result.roots[0].name, "No field changes");
    }
    #[test]
    fn a_bson_field_named_key_does_not_become_its_documents_identity() {
        let left = doc(
            vec![field(
                "Value 1",
                Value::Object,
                0,
                21,
                vec![
                    field(
                        "Key · int32",
                        Value::Object,
                        4,
                        9,
                        vec![
                            field("Key", Value::String("Key".into()), 5, 4, vec![]),
                            field("Value", Value::Integer("1".into()), 9, 4, vec![]),
                        ],
                    ),
                    field(
                        "x · int32",
                        Value::Object,
                        13,
                        7,
                        vec![
                            field("Key", Value::String("x".into()), 14, 2, vec![]),
                            field("Value", Value::Integer("2".into()), 16, 4, vec![]),
                        ],
                    ),
                ],
            )],
            ParseStatus::Complete,
        );
        let mut right = left.clone();
        right.roots[0].children[0].children[1].value = Some(Value::Integer("3".into()));
        let left_bytes = [
            21, 0, 0, 0, 16, b'K', b'e', b'y', 0, 1, 0, 0, 0, 16, b'x', 0, 2, 0, 0, 0, 0,
        ];
        let mut right_bytes = left_bytes;
        right_bytes[9] = 3;
        let result = compare(&left, &left_bytes, &right, &right_bytes, "Response", "bson").unwrap();
        assert_eq!(result.roots.len(), 1);
        assert!(result.roots[0].name.ends_with("changed"));
    }
    #[test]
    fn comparison_covers_bytes_beyond_the_string_preview() {
        let document = doc(
            vec![field(
                "Field 1",
                Value::String("same preview".into()),
                0,
                131_073,
                vec![],
            )],
            ParseStatus::Complete,
        );
        let a = vec![b'a'; 131_073];
        let mut b = a.clone();
        b[131_072] = b'b';
        let result = compare(&document, &a, &document, &b, "Response", "protobuf").unwrap();
        assert!(result.roots[0].name.ends_with("changed"));
    }
    #[test]
    fn incomplete_parse_never_proves_absence_or_whole_body_equality() {
        let left = doc(
            vec![field("Field 1", Value::Integer("1".into()), 0, 1, vec![])],
            ParseStatus::Complete,
        );
        let right = doc(vec![], ParseStatus::Malformed);
        let result = compare(&left, &[1], &right, &[255], "Response", "protobuf").unwrap();
        assert_eq!(result.status, ParseStatus::Partial);
        assert!(result.roots[0].name.ends_with("unresolved"));
        assert!(result.summary.unwrap().contains("Coverage incomplete"));
        assert!(
            matches!(&result.roots[0].children.iter().find(|child| child.name == "Right").unwrap().value, Some(Value::String(value)) if value.contains("Unresolved"))
        );
    }
    #[test]
    fn container_framing_includes_trailers_without_repeating_child_changes() {
        let group = |size, value: &str| {
            doc(
                vec![field(
                    "Field 1",
                    Value::Object,
                    0,
                    size,
                    vec![field("Field 2", Value::Integer(value.into()), 1, 2, vec![])],
                )],
                ParseStatus::Complete,
            )
        };
        let left = group(4, "1");
        let right = group(5, "1");
        let result = compare(
            &left,
            &[11, 16, 1, 12],
            &right,
            &[11, 16, 1, 140, 0],
            "Response",
            "protobuf",
        )
        .unwrap();
        assert!(result.roots[0].name.ends_with("changed"));
        let right = group(4, "2");
        let result = compare(
            &left,
            &[11, 16, 1, 12],
            &right,
            &[11, 16, 2, 12],
            "Response",
            "protobuf",
        )
        .unwrap();
        assert_eq!(result.roots.len(), 1);
        assert!(result.roots[0].name.contains("Field 2"));
    }
    #[test]
    fn empty_containers_and_wire_encoding_changes_are_findings() {
        let a = doc(
            vec![field("Value 1", Value::Array, 0, 1, vec![])],
            ParseStatus::Complete,
        );
        let b = doc(
            vec![field("Value 1", Value::Object, 0, 1, vec![])],
            ParseStatus::Complete,
        );
        assert!(
            compare(&a, &[0x90], &b, &[0x80], "Response", "msgpack")
                .unwrap()
                .roots[0]
                .name
                .ends_with("changed")
        );
        let a = doc(
            vec![field("Field 1", Value::Integer("1".into()), 0, 1, vec![])],
            ParseStatus::Complete,
        );
        let b = doc(
            vec![field("Field 1", Value::Integer("1".into()), 0, 2, vec![])],
            ParseStatus::Complete,
        );
        assert!(
            compare(&a, &[1], &b, &[0x81, 0], "Response", "protobuf")
                .unwrap()
                .roots[0]
                .name
                .ends_with("changed")
        );
    }
    #[test]
    fn collection_headers_and_full_non_string_keys_are_compared() {
        let key = |byte: i32| {
            field(
                "Key",
                Value::Array,
                1,
                2,
                vec![field(
                    "Item 1",
                    Value::Integer(byte.to_string()),
                    2,
                    1,
                    vec![],
                )],
            )
        };
        let a = field(
            "Entry 1",
            Value::Object,
            1,
            3,
            vec![
                key(1),
                field("Value", Value::Integer("3".into()), 3, 1, vec![]),
            ],
        );
        let b = field(
            "Entry 1",
            Value::Object,
            1,
            3,
            vec![
                key(2),
                field("Value", Value::Integer("3".into()), 3, 1, vec![]),
            ],
        );
        let result = compare(
            &map(vec![a], 4),
            &[0xa1, 0x81, 1, 3],
            &map(vec![b], 4),
            &[0xa1, 0x81, 2, 3],
            "Response",
            "cbor",
        )
        .unwrap();
        assert!(result.roots.iter().any(|node| node.name.ends_with("added")));
        assert!(
            result
                .roots
                .iter()
                .any(|node| node.name.ends_with("removed"))
        );
    }
    #[test]
    fn all_native_findings_remain_available() {
        let roots = (0..600)
            .map(|index| {
                field(
                    &format!("Field {index}"),
                    Value::Integer("1".into()),
                    index,
                    1,
                    vec![],
                )
            })
            .collect();
        let a = doc(roots, ParseStatus::Complete);
        let b = doc(vec![], ParseStatus::Complete);
        let result = compare(&a, &vec![1; 600], &b, &[], "Response", "protobuf").unwrap();
        assert_eq!(result.roots.len(), 600);
        assert_eq!(result.status, ParseStatus::Complete);
        assert!(result.summary.unwrap().starts_with("600 field findings"));
    }
    #[test]
    fn visibility_cancels_field_operations_without_canceling_ordinary_comparisons() {
        let registry = super::super::ComparisonRegistry::default();
        let fields = registry.begin("fields:abc").unwrap();
        let ordinary = registry.begin("ordinary").unwrap();
        registry.cancel_fields();
        assert!(fields.check().is_err());
        assert!(ordinary.check().is_ok());
    }
    #[test]
    fn cancellation_before_field_startup_is_not_forgotten() {
        let app = Application::new(crate::AppConfig::default()).unwrap();
        app.cancel_comparison("queued-fields");
        assert!(app.comparisons.begin("fields:queued-fields").is_err());
        assert!(app.comparisons.begin("ordinary").is_ok());
    }
}
