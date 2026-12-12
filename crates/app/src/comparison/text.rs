//! Compare exact decoded bytes first. Only different text candidates need
//! another pass for line alignment. Neither pass keeps a full decoded copy.
use super::{AppError, Body, ComparisonState, Operation, Rows, VecDeque, error};
use crate::{capture_text::TextCollector, response_file};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use tokio::io::{AsyncReadExt, DuplexStream};

const BLOCK: usize = 64 * 1024;
const LOOKAHEAD: usize = 32;

// The producer and consumer are polled together. Returning early drops both
// producers, including a decoder waiting for space in its pipe.
fn stream<'a>(
    body: &'a Body,
    op: &'a Operation,
) -> (
    impl Future<Output = Result<u64, AppError>> + 'a,
    DuplexStream,
) {
    let (writer, reader) = tokio::io::duplex(BLOCK);
    let pump = async move {
        let data = body
            .data
            .as_ref()
            .ok_or_else(|| error("Frozen body unavailable"))?;
        response_file::decode(
            &mut data.reader(0),
            response_file::Destination::Stream(writer),
            &body.codings,
            body.length,
            u64::MAX,
            &op.canceled,
        )
        .await
    };
    (Box::pin(pump), reader)
}

// Input boundaries must agree even for differently compressed versions of
// the same body. Short reads from the pipe are not the end of a block.
async fn block(
    reader: &mut DuplexStream,
    buffer: &mut [u8],
    op: &Operation,
) -> Result<usize, AppError> {
    let mut n = 0;
    while n < buffer.len() {
        op.check()?;
        let count = reader
            .read(&mut buffer[n..])
            .await
            .map_err(|_| error("Frozen body unreadable"))?;
        if count == 0 {
            break;
        }
        n += count;
    }
    Ok(n)
}

struct Unicode<'a> {
    decoder: TextCollector<'a>,
    normalize: bool,
    after_cr: bool,
}

impl<'a> Unicode<'a> {
    fn new(body: &'a Body, normalize: bool) -> Self {
        Self {
            decoder: TextCollector::new(body.charset.as_deref()),
            normalize,
            after_cr: false,
        }
    }

    fn chunk(&mut self, bytes: &[u8]) -> Option<String> {
        let mut text = if bytes.is_empty() {
            self.decoder.finish()?
        } else {
            self.decoder.append(bytes);
            self.decoder.take_chunk()?
        };
        if self.normalize && !text.is_empty() {
            if self.after_cr && text.starts_with('\n') {
                text.remove(0);
            }
            self.after_cr = text.ends_with('\r');
            if text.contains('\r') {
                text = text.replace("\r\n", "\n").replace('\r', "\n");
            }
        }
        Some(text)
    }
}

struct Side<'a> {
    reader: DuplexStream,
    buffer: Vec<u8>,
    hash: Sha256,
    text: Unicode<'a>,
    characters: Option<usize>,
    done: bool,
}

impl<'a> Side<'a> {
    fn new(body: &'a Body, reader: DuplexStream, normalize: bool) -> Self {
        Self {
            reader,
            buffer: vec![0; BLOCK],
            hash: Sha256::new(),
            text: Unicode::new(body, normalize),
            characters: Some(0),
            done: false,
        }
    }

    async fn next(&mut self, op: &Operation) -> Result<&[u8], AppError> {
        if self.done {
            return Ok(&[]);
        }
        let n = block(&mut self.reader, &mut self.buffer, op).await?;
        self.done = n == 0;
        let data = &self.buffer[..n];
        self.hash.update(data);
        self.characters = self.characters.and_then(|count| {
            self.text
                .chunk(data)
                .map(|text| count + text.chars().count())
        });
        Ok(data)
    }
}

pub(super) struct ResultRows {
    equal: bool,
    left: String,
    right: String,
    characters: Option<(usize, usize)>,
    normalize: bool,
    hunks: Vec<Hunk>,
}

pub(super) async fn compare(
    a: &Body,
    b: &Body,
    normalize: bool,
    op: &Operation,
) -> Result<ResultRows, AppError> {
    let (pump_a, reader_a) = stream(a, op);
    let (pump_b, reader_b) = stream(b, op);
    let mut left = Side::new(a, reader_a, normalize);
    let mut right = Side::new(b, reader_b, normalize);
    let (len_a, len_b, equal) = tokio::try_join!(pump_a, pump_b, async {
        let mut equal = true;
        while !left.done || !right.done {
            equal &= left.next(op).await? == right.next(op).await?;
        }
        Ok(equal)
    })?;
    op.check()?;
    let characters = left.characters.zip(right.characters);
    let mut result = ResultRows {
        equal,
        left: format!("{len_a} bytes · {}", hex::encode(left.hash.finalize())),
        right: format!("{len_b} bytes · {}", hex::encode(right.hash.finalize())),
        characters,
        normalize,
        hunks: Vec::new(),
    };
    if characters.is_some() && (!equal || a.charset != b.charset) {
        let (pump_a, reader_a) = stream(a, op);
        let (pump_b, reader_b) = stream(b, op);
        let lines = diff(
            Lines::new(a, reader_a, normalize),
            Lines::new(b, reader_b, normalize),
            op,
        );
        let (_, _, hunks) = tokio::try_join!(pump_a, pump_b, lines)?;
        result.hunks = hunks;
    }
    Ok(result)
}

impl ResultRows {
    pub(super) fn append(self, section: &str, rows: &mut Rows) {
        rows.push(
            section,
            "Decoded bytes",
            if self.equal {
                ComparisonState::Equal
            } else {
                ComparisonState::Different
            },
            self.left,
            self.right,
            "Decoded bytes may be equal despite different content coding",
        );
        let Some((left, right)) = self.characters else {
            rows.push(
                section, "Text body", ComparisonState::NotApplicable,
                "Binary / unsupported charset", "Binary / unsupported charset",
                "Use original byte ranges; replacement-character decoding cannot prove text equality",
            );
            return;
        };
        rows.push(
            section, "Decoded text",
            if self.hunks.is_empty() { ComparisonState::Equal } else { ComparisonState::Different },
            format!("{left} Unicode characters"), format!("{right} Unicode characters"),
            if self.normalize {
                "Derived view: CRLF/CR normalized to LF; exact decoded bytes above remain authoritative"
            } else {
                "Faithful Unicode decoding; no whitespace, newline or JSON normalization"
            },
        );
        for hunk in self.hunks {
            rows.push(
                section,
                &hunk.field,
                ComparisonState::Different,
                hunk.left,
                hunk.right,
                "Consecutive changed lines, aligned with 32-line lookahead",
            );
        }
    }
}

struct Lines<'a> {
    reader: DuplexStream,
    buffer: Vec<u8>,
    text: Unicode<'a>,
    chunk: String,
    offset: usize,
    done: bool,
    queue: VecDeque<String>,
    number: usize,
}

impl<'a> Lines<'a> {
    fn new(body: &'a Body, reader: DuplexStream, normalize: bool) -> Self {
        Self {
            reader,
            buffer: vec![0; BLOCK],
            text: Unicode::new(body, normalize),
            chunk: String::new(),
            offset: 0,
            done: false,
            queue: VecDeque::new(),
            number: 1,
        }
    }

    async fn fill(&mut self, op: &Operation) -> Result<(), AppError> {
        while self.queue.len() <= LOOKAHEAD {
            let mut line = String::new();
            loop {
                let rest = &self.chunk[self.offset..];
                if let Some(end) = rest.find('\n') {
                    line.push_str(&rest[..=end]);
                    self.offset += end + 1;
                    break;
                }
                line.push_str(rest);
                if self.done {
                    self.offset = self.chunk.len();
                    if !line.is_empty() {
                        self.queue.push_back(line);
                    }
                    return Ok(());
                }
                let n = block(&mut self.reader, &mut self.buffer, op).await?;
                self.done = n == 0;
                self.chunk = self
                    .text
                    .chunk(&self.buffer[..n])
                    .ok_or_else(|| error("Invalid text in frozen response"))?;
                self.offset = 0;
            }
            self.queue.push_back(line);
        }
        Ok(())
    }

    fn distance(&self, line: &str) -> Option<usize> {
        self.queue
            .iter()
            .skip(1)
            .position(|next| next == line)
            .map(|n| n + 1)
    }

    fn take(&mut self, n: usize, value: &mut String) {
        for line in self.queue.drain(..n) {
            if value.is_empty() {
                *value = line;
            } else {
                value.push_str(&line);
            }
        }
        self.number += n;
    }
}

struct Hunk {
    field: String,
    left: String,
    right: String,
}

async fn diff(mut a: Lines<'_>, mut b: Lines<'_>, op: &Operation) -> Result<Vec<Hunk>, AppError> {
    let mut hunks = Vec::new();
    loop {
        op.check()?;
        a.fill(op).await?;
        b.fill(op).await?;
        if a.queue.is_empty() && b.queue.is_empty() {
            return Ok(hunks);
        }
        if a.queue.front() == b.queue.front() {
            a.queue.pop_front();
            b.queue.pop_front();
            a.number += 1;
            b.number += 1;
            continue;
        }
        let (line_a, line_b) = (a.number, b.number);
        let (mut left, mut right) = (String::new(), String::new());
        while a.queue.front() != b.queue.front() {
            op.check()?;
            let (take_a, take_b) = match (a.queue.front(), b.queue.front()) {
                (Some(left_line), Some(right_line)) => {
                    match (a.distance(right_line), b.distance(left_line)) {
                        (Some(left_distance), Some(right_distance))
                            if left_distance < right_distance =>
                        {
                            (left_distance, 0)
                        }
                        (_, Some(right_distance)) => (0, right_distance),
                        (Some(left_distance), None) => (left_distance, 0),
                        (None, None) => (1, 1),
                    }
                }
                (Some(_), None) => (1, 0),
                (None, Some(_)) => (0, 1),
                _ => break,
            };
            a.take(take_a, &mut left);
            b.take(take_b, &mut right);
            a.fill(op).await?;
            b.fill(op).await?;
        }
        let mut field = format!(
            "Body change {} · lines {line_a} / {line_b}",
            hunks.len() + 1
        );
        if a.number == line_a + 1 && b.number == line_b + 1 {
            let prefix = left
                .chars()
                .zip(right.chars())
                .take_while(|(left_line, right_line)| left_line == right_line)
                .count();
            write!(&mut field, " · character {}", prefix + 1).expect("String write");
        }
        hunks.push(Hunk { field, left, right });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{body_buffer::BodyBuffer, comparison::ComparisonRegistry};
    use std::{io::Write as _, sync::Arc};

    fn source(bytes: &[u8], gzip: bool) -> Body {
        let mut data = BodyBuffer::default();
        if gzip {
            let mut encoder = flate2::write::GzEncoder::new(data, flate2::Compression::none());
            encoder.write_all(bytes).unwrap();
            data = encoder.finish().unwrap();
        } else {
            data.write_all(bytes).unwrap();
        }
        Body {
            length: Some(data.len() as u64),
            data: Some(Arc::new(data)),
            complete: true,
            representation: "encoded entity bytes".into(),
            digest: None,
            codings: if gzip {
                vec!["gzip".into()]
            } else {
                Vec::new()
            },
            charset: None,
            reason: String::new(),
        }
    }

    #[tokio::test]
    async fn streamed_comparison_preserves_split_crlf_unicode_and_alignment() {
        let op = ComparisonRegistry::default().begin("stream").unwrap();
        let prefix = "x".repeat(BLOCK - 1) + "\r\n";
        let shared = "same💻\r\n".repeat(BLOCK / 2);
        let text = format!("{prefix}{shared}old\r\ntail");
        let changed = format!("{prefix}{shared}new\r\ninserted\r\ntail");
        let original = source(text.as_bytes(), true);
        let plain = source(text.as_bytes(), false);
        let exact = compare(&original, &plain, false, &op).await.unwrap();
        assert!(exact.equal);
        assert_eq!(exact.left, exact.right);
        assert_eq!(exact.hunks.len(), 0);
        let normalized = text.replace("\r\n", "\n");
        let lf = source(normalized.as_bytes(), false);
        let result = compare(&original, &lf, true, &op).await.unwrap();
        let count = normalized.chars().count();
        assert!(!result.equal);
        assert_eq!(result.characters, Some((count, count)));
        assert_eq!(result.hunks.len(), 0);
        let wide: Vec<_> = changed.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut other = source(&wide, true);
        other.charset = Some("utf-16le".into());
        let result = compare(&original, &other, true, &op).await.unwrap();
        assert_eq!(result.hunks.len(), 1);
        assert_eq!(result.hunks[0].field, "Body change 1 · lines 32770 / 32770");
        assert_eq!(result.hunks[0].left, "old\n");
        assert_eq!(result.hunks[0].right, "new\ninserted\n");
    }

    #[tokio::test]
    async fn late_binary_or_codec_errors_cannot_publish_partial_changes() {
        let op = ComparisonRegistry::default().begin("late").unwrap();
        let mut bytes = vec![b'x'; BLOCK * 4 + 1];
        let valid = source(&bytes, true);
        bytes[0] = b'y';
        bytes.push(255);
        let binary = source(&bytes, true);
        let result = compare(&valid, &binary, false, &op).await.unwrap();
        assert!(!result.equal);
        assert_eq!(result.characters, None);
        assert_eq!(result.hunks.len(), 0);
        let mut short = source(&bytes, true);
        short.length = short.length.map(|n| n + 1);
        assert!(compare(&valid, &short, false, &op).await.is_err());
        op.canceled
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(compare(&valid, &valid, false, &op).await.is_err());
    }
}
