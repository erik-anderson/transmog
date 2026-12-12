//! Snapshot comparisons over original evidence. Presentation limits never decide equality.
#![allow(missing_docs)]

mod algorithm;
mod pairing;
mod portable;
mod structured;
mod subjects;
pub use structured::StructuredComparison;
#[cfg(test)]
mod tests;

use crate::{AppError, Application, CapturedResource, ErrorCategory, body_buffer::BodyBuffer};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use transmog_core::HeaderBlock;

pub use pairing::{
    CaptureComparison, CaptureEntryChoice, ComparisonScope, PairingOptions, PairingRow,
};
pub use portable::CaseComparisonOpen;

const PAGE_ROWS: usize = 64;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ComparisonSubject {
    Exchange {
        id: String,
        #[serde(default = "request_boundary")]
        request_boundary: String,
        #[serde(default = "response_boundary")]
        response_boundary: String,
    },
    Asset {
        reference: String,
    },
    Draft {
        label: String,
        status: String,
        headers: HeaderBlock,
        decoded_body: Option<Vec<u8>>,
        base: Option<Box<ComparisonSubject>>,
        body_path: Option<std::path::PathBuf>,
    },
    Preview {
        run: String,
        observation: u64,
    },
}
fn request_boundary() -> String {
    "client-request".into()
}
fn response_boundary() -> String {
    "client-response".into()
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComparisonOptions {
    #[serde(default)]
    pub excluded_headers: Vec<String>,
    #[serde(default)]
    pub normalize_newlines: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComparisonRequest {
    pub operation_id: String,
    pub left: ComparisonSubject,
    pub right: ComparisonSubject,
    #[serde(default)]
    pub options: ComparisonOptions,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ComparisonState {
    Equal,
    Different,
    Unavailable,
    Incomplete,
    NotApplicable,
    Excluded,
    NotCompared,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonRow {
    pub index: usize,
    pub section: String,
    pub field: String,
    pub state: ComparisonState,
    pub left: String,
    pub right: String,
    pub left_truncated: bool,
    pub right_truncated: bool,
    pub note: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonSide {
    pub label: String,
    pub source: String,
    pub entry_id: Option<String>,
    pub acquired_at: u64,
    pub boundary: String,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonResult {
    pub id: String,
    pub left: ComparisonSide,
    pub right: ComparisonSide,
    pub different: bool,
    pub complete: bool,
    pub changed: usize,
    pub unknown: usize,
    pub excluded: usize,
    pub total_rows: usize,
    pub more_changes: bool,
    pub rows: Vec<ComparisonRow>,
    pub body_sections: Vec<String>,
    pub options: ComparisonOptions,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonPage {
    pub rows: Vec<ComparisonRow>,
    pub next_offset: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonBytes {
    pub left: String,
    pub right: String,
    pub offset: u64,
    pub next_offset: Option<u64>,
    pub note: String,
}

/// Supplied by the owner adapter while the immutable scene is retained.
#[derive(Clone)]
pub struct PreviewComparisonEvidence {
    pub resource: CapturedResource,
    pub notes: Vec<String>,
    pub source_id: Option<String>,
    pub label: String,
}

#[derive(Clone, Default)]
pub(crate) struct ComparisonRegistry(Arc<Mutex<Registry>>);
#[derive(Default)]
struct Registry {
    results: VecDeque<Arc<Snapshot>>,
    operations: HashMap<String, Arc<AtomicBool>>,
    canceled_fields: VecDeque<String>,
    captures: VecDeque<pairing::CaptureSnapshot>,
}

struct Operation {
    registry: ComparisonRegistry,
    id: String,
    canceled: Arc<AtomicBool>,
}
struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
impl Operation {
    fn check(&self) -> Result<(), AppError> {
        if self.canceled.load(Ordering::Acquire) {
            return Err(error("Comparison canceled"));
        }
        Ok(())
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        self.registry
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .operations
            .remove(&self.id);
    }
}

struct Snapshot {
    result: ComparisonResult,
    rows: Vec<ComparisonRow>,
    left: Evidence,
    right: Evidence,
    recorded_subjects: Option<[ComparisonSubject; 2]>,
}
struct Evidence {
    side: ComparisonSide,
    request: Option<Message>,
    response: Option<Message>,
    outcome: Option<String>,
    timings: Vec<(String, u64)>,
    versions: Vec<(String, u64)>,
    omissions: Vec<String>,
    stream: Option<crate::StreamSummary>,
    stream_indicated: bool,
    exchange: bool,
}
struct Message {
    trailers: Option<HeaderBlock>,
    boundary: String,
    first: String,
    protocol: Option<String>,
    headers: HeaderBlock,
    body: Body,
    available: bool,
}
struct Body {
    data: Option<Arc<BodyBuffer>>,
    length: Option<u64>,
    digest: Option<String>,
    complete: bool,
    representation: String,
    codings: Vec<String>,
    charset: Option<String>,
    reason: String,
}
// Keep original bytes immutable for the lifetime of the comparison. Encoded
// bodies need a separate working buffer only while inspecting decoded ranges.
struct FrozenBytes {
    data: Arc<BodyBuffer>,
    len: usize,
    canceled: Arc<AtomicBool>,
}

impl FrozenBytes {
    async fn open(
        original: &Arc<BodyBuffer>,
        codings: &[String],
        length: Option<u64>,
        canceled: Arc<AtomicBool>,
    ) -> Result<Self, AppError> {
        let data = if codings.is_empty() {
            if length.is_some_and(|expected| expected != original.len() as u64) {
                return Err(error("Frozen body length changed"));
            }
            original.clone()
        } else {
            let mut output = BodyBuffer::default();
            crate::response_file::decode_into(
                &mut original.reader(0),
                &mut output,
                codings,
                length,
                u64::MAX,
                &canceled,
            )
            .await?;
            Arc::new(output)
        };
        Ok(Self {
            len: data.len(),
            data,
            canceled,
        })
    }

    fn read_at(&mut self, start: usize, buffer: &mut [u8]) -> Result<(), AppError> {
        if self.canceled.load(Ordering::Acquire) {
            return Err(error("Comparison canceled"));
        }
        self.data
            .read_at(start, buffer)
            .map_err(|_| error("Frozen body unreadable"))
    }
}

impl Body {
    fn missing(reason: impl Into<String>) -> Self {
        Self {
            data: None,
            length: None,
            digest: None,
            complete: false,
            representation: "encoded entity bytes".into(),
            codings: vec![],
            charset: None,
            reason: reason.into(),
        }
    }
}

impl ComparisonRegistry {
    pub(crate) fn cancel_fields(&self) {
        let state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (id, canceled) in &state.operations {
            if id.starts_with("fields:") {
                canceled.store(true, Ordering::Release);
            }
        }
    }
    fn begin(&self, id: &str) -> Result<Operation, AppError> {
        if id.is_empty() || id.len() > 128 {
            return Err(error("Invalid comparison operation ID"));
        }
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.canceled_fields.iter().any(|canceled| canceled == id) {
            return Err(error("Comparison canceled before startup"));
        }
        if state.operations.len() >= 2 || state.operations.contains_key(id) {
            return Err(error(
                "Two comparisons are already running, or this operation ID is in use",
            ));
        }
        let canceled = Arc::new(AtomicBool::new(false));
        state.operations.insert(id.into(), canceled.clone());
        Ok(Operation {
            registry: self.clone(),
            id: id.into(),
            canceled,
        })
    }
    fn get(&self, id: &str) -> Result<Arc<Snapshot>, AppError> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .results
            .iter()
            .find(|s| s.result.id == id)
            .cloned()
            .ok_or_else(|| error("Comparison snapshot expired; refresh comparison"))
    }
}

impl Application {
    /// Compares immutable evidence without executing traffic, hooks or rules.
    /// # Errors
    /// Returns invalid subject, cancellation, acquisition or bounded-work errors.
    pub async fn compare_evidence(
        &self,
        input: ComparisonRequest,
        previews: [Option<PreviewComparisonEvidence>; 2],
    ) -> Result<ComparisonResult, AppError> {
        let app = self.clone();
        let operation = self.comparisons.begin(&input.operation_id)?;
        let _cancel_on_drop = CancelOnDrop(operation.canceled.clone());
        tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Handle::current();
            input.options.validate()?;
            let response_only = !matches!(&input.left, ComparisonSubject::Exchange { .. })
                || !matches!(&input.right, ComparisonSubject::Exchange { .. });
            let left = runtime.block_on(subjects::acquire(
                &app,
                &input.left,
                previews[0].clone(),
                &operation,
                response_only,
            ))?;
            operation.check()?;
            let right = runtime.block_on(subjects::acquire(
                &app,
                &input.right,
                previews[1].clone(),
                &operation,
                response_only,
            ))?;
            // Only exchange pairs can be rebound in a case. Release draft
            // payloads now that their immutable snapshots are available.
            let recorded_subjects = (!response_only).then_some([input.left, input.right]);
            let (rows, tally) = runtime.block_on(algorithm::compare(
                &left,
                &right,
                &input.options,
                &operation,
            ))?;
            operation.check()?;
            let changed = tally.changed;
            let unknown = tally.unknown;
            let excluded = tally.excluded;
            let result = ComparisonResult {
                id: token()?,
                left: left.side.clone(),
                right: right.side.clone(),
                different: changed > 0,
                complete: unknown == 0 && excluded == 0,
                changed,
                unknown,
                excluded,
                total_rows: rows.len(),
                more_changes: false,
                rows: rows
                    .iter()
                    .take(PAGE_ROWS)
                    .map(ComparisonRow::preview)
                    .collect(),
                body_sections: [
                    ("Request", left.request.as_ref(), right.request.as_ref()),
                    ("Response", left.response.as_ref(), right.response.as_ref()),
                ]
                .into_iter()
                .filter(|(_, a, b)| {
                    a.is_some_and(|m| m.body.data.is_some())
                        || b.is_some_and(|m| m.body.data.is_some())
                })
                .map(|(n, _, _)| n.into())
                .collect(),
                options: input.options,
            };
            let snapshot = Arc::new(Snapshot {
                recorded_subjects,
                result: result.clone(),
                rows,
                left,
                right,
            });
            let mut state = app
                .comparisons
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.results.push_back(snapshot);
            Ok(result)
        })
        .await
        .map_err(|_| error("Comparison worker failed"))?
    }

    /// Releases retained comparison bytes and metadata.
    pub fn close_comparison(&self, id: &str) {
        self.comparisons
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .results
            .retain(|s| s.result.id != id);
    }
    /// Requests cancellation without discarding an earlier completed result.
    pub fn cancel_comparison(&self, id: &str) {
        if id.is_empty() || id.len() > 128 {
            return;
        }
        let field_id = format!("fields:{id}");
        let mut state = self
            .comparisons
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.canceled_fields.contains(&field_id) {
            if state.canceled_fields.len() >= 128 {
                state.canceled_fields.pop_front();
            }
            state.canceled_fields.push_back(field_id.clone());
        }
        for key in [id, &field_id] {
            if let Some(canceled) = state.operations.get(key) {
                canceled.store(true, Ordering::Release);
            }
        }
    }
    /// Reads a bounded page of a frozen result.
    /// # Errors
    /// Returns an expired snapshot or invalid offset.
    pub fn comparison_page(&self, id: &str, offset: usize) -> Result<ComparisonPage, AppError> {
        let s = self.comparisons.get(id)?;
        if offset > s.rows.len() {
            return Err(error("Invalid change offset"));
        }
        Ok(ComparisonPage {
            rows: s
                .rows
                .iter()
                .skip(offset)
                .take(PAGE_ROWS)
                .map(ComparisonRow::preview)
                .collect(),
            next_offset: (offset + PAGE_ROWS < s.rows.len()).then_some(offset + PAGE_ROWS),
        })
    }
    /// Reads a complete comparison value in UTF-8 pages from the frozen result.
    ///
    /// # Errors
    /// Returns expired snapshots and invalid row indices or offsets.
    pub fn comparison_value_page(
        &self,
        id: &str,
        index: usize,
        right: bool,
        offset: usize,
    ) -> Result<crate::CaptureTextPage, AppError> {
        let snapshot = self.comparisons.get(id)?;
        let row = snapshot
            .rows
            .get(index)
            .ok_or_else(|| error("Comparison row unavailable"))?;
        crate::capture_text::text_page(if right { &row.right } else { &row.left }, offset)
    }

    /// Reports changed/removed source metadata without refreshing the frozen result.
    /// # Errors
    /// Returns an expired comparison.
    pub fn comparison_stale(&self, id: &str) -> Result<bool, AppError> {
        let s = self.comparisons.get(id)?;
        Ok(s.left
            .versions
            .iter()
            .chain(&s.right.versions)
            .any(|(id, sequence)| {
                self.composer
                    .response(id)
                    .map(|retained| retained.snapshot.last_sequence)
                    .or_else(|| {
                        crate::inspector::parse_session_id(id).ok().and_then(|id| {
                            self.service
                                .catalog()
                                .sequence(transmog_core::intercept::ExchangeId(id))
                        })
                    })
                    .is_none_or(|current| current != *sequence)
            }))
    }
    /// Reads a 256-byte original range from each side of a frozen body.
    /// # Errors
    /// Returns expired or unavailable body evidence.
    pub fn comparison_bytes(
        &self,
        id: &str,
        section: &str,
        offset: u64,
    ) -> Result<ComparisonBytes, AppError> {
        let s = self.comparisons.get(id)?;
        let bodies = match section {
            "Request" => [s.left.request.as_ref(), s.right.request.as_ref()],
            "Response" => [s.left.response.as_ref(), s.right.response.as_ref()],
            _ => return Err(error("Invalid body section")),
        };
        let mut values = Vec::new();
        let mut length = 0;
        for message in bodies {
            let Some(body) = message.map(|m| &m.body) else {
                values.push("Not applicable".into());
                continue;
            };
            length = length.max(body.length.unwrap_or(0));
            values.push(if let Some(data) = &body.data {
                let start = usize::try_from(offset)
                    .unwrap_or(usize::MAX)
                    .min(data.len());
                let mut bytes = vec![0; (data.len() - start).min(256)];
                data.read_at(start, &mut bytes)
                    .map_err(|_| error("Frozen bytes unreadable"))?;
                crate::inspector::render_body(
                    crate::BodyRepresentation::Bytes,
                    &bytes,
                    None,
                    None,
                    offset,
                )
                .1
            } else {
                body.reason.clone()
            });
        }
        Ok(ComparisonBytes{left:values.remove(0),right:values.remove(0),offset,next_offset:offset.checked_add(256).filter(|next|*next<length),note:"Original frozen representation; content coding is shown in the body summary. Text processing does not change these bytes.".into()})
    }
}

impl ComparisonOptions {
    fn validate(&self) -> Result<(), AppError> {
        if self
            .excluded_headers
            .iter()
            .any(|s| s.is_empty() || !s.is_ascii())
        {
            return Err(error("Choose nonempty ASCII header names"));
        }
        Ok(())
    }
}
fn token() -> Result<String, AppError> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|_| error("Snapshot identity unavailable"))?;
    Ok(hex_text(&b))
}
fn error(s: &str) -> AppError {
    AppError::new(ErrorCategory::Unavailable, s, false)
}
fn now() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}
impl ComparisonRow {
    fn preview(&self) -> Self {
        let left = &self.left[..self.left.floor_char_boundary(4096)];
        let right = &self.right[..self.right.floor_char_boundary(4096)];
        Self {
            index: self.index,
            section: self.section.clone(),
            field: self.field.clone(),
            state: self.state,
            note: self.note.clone(),
            left: left.into(),
            right: right.into(),
            left_truncated: left.len() < self.left.len(),
            right_truncated: right.len() < self.right.len(),
        }
    }
}

fn hex_text(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            write!(&mut text, "{byte:02x}").expect("writing into String");
            text
        })
}
