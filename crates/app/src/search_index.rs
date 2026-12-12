//! Independent, compressed match pages live in memory with their search.
//! Each entry owns its pages, so a failed decoder can discard tentative hits.
use super::stream::{Position, Source, Span};
use super::{
    AppError, BodyAvailability, BodyStore, ExchangeId, MAX_ENTRY_MATCHES, TrafficSearchEntry,
    TrafficSearchMatch, unavailable,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::atomic::AtomicBool};
use transmog_core::{HeaderBlock, observe::ExchangeBoundary};
use transmog_session::SessionSnapshot;

pub(super) fn storage_error() -> AppError {
    unavailable("Could not build or read the traffic search index. Search again.")
}

pub(super) struct Builder {
    compressor: Option<zstd::bulk::Compressor<'static>>,
    entries: HashMap<ExchangeId, Entry>,
}

pub(super) struct Index {
    entries: HashMap<ExchangeId, Entry>,
}

#[derive(Default)]
pub(super) struct Entry {
    pages: Vec<PageRef>,
    pub(super) count: usize,
    metadata: Option<[u8; 32]>,
    headers: Vec<(ExchangeBoundary, [u8; 32])>,
    request_number: u64,
    sequence: u64,
    stream_evictions: Option<u64>,
    bodies: Vec<&'static str>,
}

struct PageRef {
    first: usize,
    data: Box<[u8]>,
    plain: usize,
}

impl PageRef {
    fn decode(&self) -> Result<Page, AppError> {
        let uncompressed;
        let bytes = if self.data.len() < self.plain {
            uncompressed =
                zstd::bulk::decompress(&self.data, self.plain).map_err(|_| storage_error())?;
            &uncompressed[..]
        } else {
            &self.data[..]
        };
        serde_json::from_slice(bytes).map_err(|_| storage_error())
    }
}

#[derive(Serialize, Deserialize)]
struct Page {
    boundary: String,
    field: String,
    // Consecutive equal steps (including length) share a run. A search
    // for a repeated byte can otherwise produce an index larger than its input.
    runs: Vec<Run>,
    context: Vec<(usize, String)>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(from = "[usize; 5]", into = "[usize; 5]")]
struct Run {
    count: usize,
    step: Position,
    length: Position,
}

// Do not repeat JSON field names for each hit in an irregular page.
impl From<Run> for [usize; 5] {
    fn from(run: Run) -> Self {
        [
            run.count,
            run.step.byte,
            run.step.utf16,
            run.length.byte,
            run.length.utf16,
        ]
    }
}
impl From<[usize; 5]> for Run {
    fn from([count, bytes, units, len, width]: [usize; 5]) -> Self {
        Self {
            count,
            step: Position {
                byte: bytes,
                utf16: units,
            },
            length: Position {
                byte: len,
                utf16: width,
            },
        }
    }
}

impl Builder {
    pub(super) fn new() -> Self {
        Self {
            compressor: None,
            entries: HashMap::new(),
        }
    }

    pub(super) fn finish(self) -> Index {
        Index {
            entries: self.entries,
        }
    }

    pub(super) fn commit(&mut self, snapshot: &SessionSnapshot, mut entry: Entry) -> bool {
        if entry.count == 0 {
            return false;
        }
        entry.request_number = snapshot.request_number;
        entry.sequence = snapshot.last_sequence;
        if entry.stream_evictions.is_some() {
            entry.stream_evictions = Some(snapshot.stream_history.evicted);
        }
        self.entries.insert(snapshot.exchange_id, entry);
        true
    }

    pub(super) fn field(
        &mut self,
        entry: &mut Entry,
        source: &Source<'_>,
        matcher: &mut super::stream::Cursor<'_>,
        boundary: &str,
        field: &str,
        canceled: &AtomicBool,
    ) -> Result<bool, AppError> {
        let start = entry.count;
        let mut hits = Vec::new();
        let mut flush = |source: &Source<'_>, hits: &mut Vec<Span>| -> Result<(), AppError> {
            if hits.is_empty() {
                return Ok(());
            }
            let page = Page::new(source, boundary, field, hits)?;
            let mut data = serde_json::to_vec(&page).map_err(|_| storage_error())?;
            let plain = data.len();
            // Independent frames let F3 seek directly to any page without
            // inflating its predecessors. Small sparse hits stay uncompressed.
            if plain >= 512 {
                if self.compressor.is_none() {
                    self.compressor =
                        Some(zstd::bulk::Compressor::new(1).map_err(|_| storage_error())?);
                }
                let compressed = self
                    .compressor
                    .as_mut()
                    .expect("initialized")
                    .compress(&data)
                    .map_err(|_| storage_error())?;
                if compressed.len() < plain {
                    data = compressed;
                }
            }
            entry.pages.push(PageRef {
                first: entry.count,
                data: data.into_boxed_slice(),
                plain,
            });
            entry.count += hits.len();
            hits.clear();
            Ok(())
        };
        matcher.find(source, canceled, |source, span| {
            hits.push(span);
            if hits.len() == MAX_ENTRY_MATCHES {
                flush(source, &mut hits)?;
            }
            Ok(())
        })?;
        flush(source, &mut hits)?;
        if boundary == "stream" && entry.count != start {
            entry.stream_evictions = Some(0);
        }
        Ok(entry.count != start)
    }
}

// Finalized heads can be replaced by a later transport observation. Keep a
// fingerprint of the fields that contributed hits, without retaining a copy.
fn header_digest(headers: &HeaderBlock) -> [u8; 32] {
    let mut digest = Sha256::new();
    for field in headers.iter() {
        digest.update(field.name().len().to_le_bytes());
        digest.update(field.name());
        digest.update([u8::from(field.is_redacted())]);
        if !field.is_redacted() {
            digest.update(field.value().len().to_le_bytes());
            digest.update(field.value());
        }
    }
    digest.finalize().into()
}

impl Entry {
    pub(super) fn rollback(&mut self, before: usize) {
        while self.pages.last().is_some_and(|page| page.first >= before) {
            self.pages.pop();
        }
        self.count = before;
    }

    fn pages(&self, offset: usize) -> &[PageRef] {
        if offset >= self.count {
            return &[];
        }
        let start = self.pages.partition_point(|page| page.first <= offset) - 1;
        let pages = &self.pages[start..];
        let end =
            pages.partition_point(|page| page.first < offset.saturating_add(MAX_ENTRY_MATCHES));
        &pages[..end]
    }

    pub(super) fn include_metadata(&mut self, text: &str) {
        self.metadata = Some(Sha256::digest(text).into());
    }

    pub(super) fn include_headers(&mut self, boundary: ExchangeBoundary, headers: &HeaderBlock) {
        self.headers.push((boundary, header_digest(headers)));
    }

    fn heads_unchanged(&self, snapshot: &SessionSnapshot) -> bool {
        self.metadata.is_none_or(|digest| {
            digest == <[u8; 32]>::from(Sha256::digest(super::metadata_text(snapshot)))
        }) && self.headers.iter().all(|(boundary, digest)| {
            snapshot
                .request_heads
                .iter()
                .map(|head| (head.boundary, &head.head.headers))
                .chain(
                    snapshot
                        .response_heads
                        .iter()
                        .map(|head| (head.boundary, &head.head.headers)),
                )
                .any(|(current, headers)| current == *boundary && header_digest(headers) == *digest)
        })
    }

    pub(super) fn include_body(&mut self, boundary: &'static str) {
        self.bodies.push(boundary);
    }
}

impl Index {
    pub(super) fn has_payload(&self, id: ExchangeId) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|entry| !entry.bodies.is_empty() || entry.stream_evictions.is_some())
    }

    pub(super) fn payload_entries(&self) -> impl Iterator<Item = ExchangeId> + '_ {
        self.entries
            .keys()
            .copied()
            .filter(|id| self.has_payload(*id))
    }

    pub(super) fn has_body(&self, id: ExchangeId, boundary: &str) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|entry| entry.bodies.contains(&boundary))
    }

    pub(super) fn still_retained(&self, operation: &super::SearchOperation) -> bool {
        self.entries
            .keys()
            .all(|id| operation.retained.contains(id))
            && !operation
                .evicted
                .iter()
                .any(|(id, boundary)| self.has_body(*id, boundary))
    }

    pub(super) fn contains(&self, id: &ExchangeId) -> bool {
        self.entries.contains_key(id)
    }

    pub(super) fn read(
        &self,
        snapshot: &SessionSnapshot,
        store: Option<&BodyStore>,
        offset: usize,
    ) -> Result<TrafficSearchEntry, AppError> {
        let id = snapshot.exchange_id;
        let entry = self
            .entries
            .get(&id)
            .ok_or_else(|| unavailable("Entry is not in this search"))?;
        if entry.request_number != snapshot.request_number
            // New messages can arrive during navigation. They do not join
            // this snapshot, but lost evidence must invalidate its snippets.
            || snapshot.last_sequence < entry.sequence
            || (snapshot.last_sequence != entry.sequence && !entry.heads_unchanged(snapshot))
            || entry.stream_evictions.is_some_and(|old| old != snapshot.stream_history.evicted)
            || (!entry.bodies.is_empty()
                && !store.is_some_and(|store| {
                    let bodies = store.metadata(id);
                    entry.bodies.iter().all(|name| {
                        bodies.iter().any(|body| {
                            body.boundary == *name
                                && body.availability == BodyAvailability::Complete
                        })
                    })
                }))
        {
            return Err(unavailable(
                "The retained evidence changed. Search again to refresh matches.",
            ));
        }
        let mut matches = Vec::new();
        for page in entry.pages(offset) {
            let data = page.decode()?;
            data.expand(offset.saturating_sub(page.first), &mut matches)?;
        }
        Ok(TrafficSearchEntry {
            entry_id: format!("{:032x}", id.0),
            more_matches: offset.saturating_add(matches.len()) < entry.count,
            matches,
        })
    }
}

impl Page {
    fn new(
        source: &Source<'_>,
        boundary: &str,
        field: &str,
        hits: &[Span],
    ) -> Result<Self, AppError> {
        let mut previous = Position::default();
        let mut runs: Vec<Run> = Vec::new();
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for &Span { start, end } in hits {
            let step = start - previous;
            let length = end - start;
            if let Some(last) = runs.last_mut()
                && last.step == step
                && last.length == length
            {
                last.count += 1;
            } else {
                runs.push(Run {
                    count: 1,
                    step,
                    length,
                });
            }
            previous = start;
            // Up to four bytes per scalar. For a very long match retain the
            // highlighted prefix and the context at its actual end separately.
            for range in [
                start.byte.saturating_sub(4 * 80)..end.byte.min(start.byte.saturating_add(4 * 160)),
                // The next hit can be immediately adjacent, so retain the
                // final context of a long hit as well as its first 160 scalars.
                end.byte.saturating_sub(4 * 80)..source.len().min(end.byte.saturating_add(4 * 80)),
            ] {
                if let Some(last) = ranges.last_mut()
                    && range.start <= last.end
                {
                    // Two normalized hits may share a source scalar.
                    last.start = last.start.min(range.start);
                    last.end = last.end.max(range.end);
                } else {
                    ranges.push(range);
                }
            }
        }
        let mut context = Vec::with_capacity(ranges.len());
        for range in ranges {
            let bytes = source.bytes(range.clone())?;
            let skip = bytes.iter().take_while(|b| **b & 0xc0 == 0x80).count();
            let slice = &bytes[skip..];
            let text = std::str::from_utf8(slice)
                .or_else(|err| std::str::from_utf8(&slice[..err.valid_up_to()]))
                .map_err(|_| storage_error())?;
            context.push((range.start + skip, text.to_owned()));
        }
        Ok(Self {
            boundary: boundary.into(),
            field: field.into(),
            runs,
            context,
        })
    }

    fn at(&self, offset: usize) -> Result<(&str, &str), AppError> {
        let count = self.context.partition_point(|(start, _)| *start <= offset);
        let (base, block) = self
            .context
            .get(count.saturating_sub(1))
            .ok_or_else(storage_error)?;
        block
            .split_at_checked(offset.saturating_sub(*base))
            .ok_or_else(storage_error)
    }

    fn expand(
        &self,
        mut skip: usize,
        matches: &mut Vec<TrafficSearchMatch>,
    ) -> Result<(), AppError> {
        let mut start = Position::default();
        for run in &self.runs {
            for _ in 0..run.count {
                start = start + run.step;
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                if matches.len() == MAX_ENTRY_MATCHES {
                    return Ok(());
                }
                let end = start + run.length;
                let (prefix, rest) = self.at(start.byte)?;
                let (_, suffix) = self.at(end.byte)?;
                let before = prefix
                    .chars()
                    .rev()
                    .take(80)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let highlight: String = rest[..rest.len().min(run.length.byte)]
                    .chars()
                    .take(160)
                    .collect();
                let shortened = highlight.len() < run.length.byte;
                matches.push(TrafficSearchMatch {
                    boundary: self.boundary.clone(),
                    field: self.field.clone(),
                    start_utf16: start.utf16,
                    end_utf16: end.utf16,
                    before,
                    matched: highlight,
                    after: suffix.chars().take(80).collect(),
                    shortened,
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn test_matches(
    source: &Source<'_>,
    boundary: &str,
    field: &str,
    hits: &[Span],
) -> Vec<TrafficSearchMatch> {
    let mut result = Vec::new();
    for group in hits.chunks(MAX_ENTRY_MATCHES) {
        let mut matches = Vec::new();
        Page::new(source, boundary, field, group)
            .unwrap()
            .expand(0, &mut matches)
            .unwrap();
        result.extend(matches);
    }
    result
}

#[test]
fn dense_irregular_hits_stay_compact_and_pages_are_independent() {
    let text = "aab".repeat(10000);
    let mut builder = Builder::new();
    let mut entry = Entry::default();
    let literal = super::Matcher::Text(super::stream::Literal::new("a", true, false));
    builder
        .field(
            &mut entry,
            &Source::text(&text),
            &mut literal.cursor(),
            "client-response",
            "Decoded text body",
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(entry.count, 20000);
    assert!(
        entry
            .pages
            .iter()
            .map(|page| page.data.len())
            .sum::<usize>()
            < text.len()
    );
    let pages = entry.pages(19999);
    assert_eq!(pages.len(), 1);
    let page = pages[0].decode().unwrap();
    let mut matches = Vec::new();
    page.expand(199, &mut matches).unwrap();
    assert_eq!(matches[0].start_utf16, 29998);
}
