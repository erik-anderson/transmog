//! Chromium's document and typed newline-delimited `NetLog` readers.
use super::{
    AppError, AtomicBool, CancelReader, JSON_READ_CHUNK_BYTES, Ordering, Value, invalid,
    read_buffered_json, unavailable,
};
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, value::RawValue};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fmt,
    io::{self, Read},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stream {
    Netlog,
    Trace,
}

pub(super) struct Document {
    pub(super) fields: Value,
    pub(super) notes: Vec<String>,
    pub(super) stream: Stream,
    pub(super) candidate: bool,
}

fn parse_error(canceled: &AtomicBool) -> AppError {
    if canceled.load(Ordering::Acquire) {
        unavailable("Trace import canceled")
    } else {
        invalid("The trace is not valid JSON or Chromium NetLog JSONL")
    }
}

struct RecordInput<'a, R> {
    input: R,
    canceled: &'a AtomicBool,
    position: &'a Cell<u64>,
    whitespace_only: &'a Cell<bool>,
    prefix: &'a Cell<bool>,
    tail: &'a Tail,
    discarded: &'a Discarded,
    eof: &'a Cell<bool>,
}

#[derive(Default)]
struct Discarded {
    active: Cell<bool>,
    interrupted_number: Cell<bool>,
    state: RefCell<DiscardedValue>,
}

#[derive(Default)]
struct DiscardedValue {
    nesting: usize,
    string: bool,
    escaped: bool,
    escape: [u8; 12],
    escape_len: usize,
    utf8: [u8; 4],
    utf8_len: usize,
    number: Vec<u8>,
}

impl DiscardedValue {
    fn finish_number(
        &mut self,
        allow_incomplete: bool,
        canceled: &AtomicBool,
    ) -> Result<bool, &'static str> {
        if !self.number.is_empty() {
            let parsed = read_buffered_json::<serde_json::Number>(&self.number, canceled);
            self.number.clear();
            if let Err(error) = parsed {
                if allow_incomplete && error.is_eof() {
                    return Ok(true);
                }
                return Err("Invalid JSON number");
            }
        }
        Ok(false)
    }

    fn validate_escape(&mut self, byte: u8) -> Result<(), &'static str> {
        let index = self.escape_len;
        let valid = match index {
            3 if self.escape[2].eq_ignore_ascii_case(&b'd') => {
                byte.is_ascii_hexdigit() && !matches!(byte.to_ascii_lowercase(), b'c'..=b'f')
            }
            6 => byte == b'\\',
            7 => byte == b'u',
            8 => byte.eq_ignore_ascii_case(&b'd'),
            9 => matches!(byte.to_ascii_lowercase(), b'c'..=b'f'),
            _ => byte.is_ascii_hexdigit(),
        };
        if !valid {
            return Err("Invalid JSON Unicode escape");
        }
        self.escape[index] = byte;
        self.escape_len += 1;
        if self.escape_len == 6 {
            let high_surrogate = matches!(
                (
                    self.escape[2].to_ascii_lowercase(),
                    self.escape[3].to_ascii_lowercase(),
                ),
                (b'd', b'8'..=b'b')
            );
            if high_surrogate {
                return Ok(());
            }
        } else if self.escape_len != 12 {
            return Ok(());
        }
        self.escape_len = 0;
        Ok(())
    }

    fn inspect(&mut self, bytes: &[u8], canceled: &AtomicBool) -> Result<(), &'static str> {
        for &byte in bytes {
            if self.utf8_len != 0 || !byte.is_ascii() {
                if !self.string || self.escaped || self.escape_len != 0 {
                    return Err("Invalid JSON UTF-8");
                }
                self.utf8[self.utf8_len] = byte;
                self.utf8_len += 1;
                match std::str::from_utf8(&self.utf8[..self.utf8_len]) {
                    Ok(_) => self.utf8_len = 0,
                    Err(error) if error.error_len().is_none() && self.utf8_len < 4 => {}
                    _ => return Err("Invalid JSON UTF-8"),
                }
                continue;
            }
            if self.escape_len != 0 {
                self.validate_escape(byte)?;
            } else if self.escaped {
                self.escaped = false;
                if byte == b'u' {
                    self.escape[..2].copy_from_slice(b"\\u");
                    self.escape_len = 2;
                }
            } else if self.string {
                match byte {
                    b'\\' => self.escaped = true,
                    b'"' => self.string = false,
                    _ => {}
                }
            } else if byte.is_ascii_digit()
                || byte == b'-'
                || (!self.number.is_empty() && matches!(byte, b'+' | b'.' | b'e' | b'E'))
            {
                self.number.push(byte);
            } else {
                self.finish_number(false, canceled)?;
                match byte {
                    b'"' => self.string = true,
                    b'[' | b'{' if self.nesting == 127 => {
                        return Err("Ignored JSON nesting exceeds its limit");
                    }
                    b'[' | b'{' => self.nesting += 1,
                    b']' | b'}' => self.nesting = self.nesting.saturating_sub(1),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Tail {
    recording: Cell<bool>,
    bytes: RefCell<Vec<u8>>,
}

impl Tail {
    fn start(&self) {
        self.bytes.borrow_mut().clear();
        self.recording.set(true);
    }

    fn valid_prefix(&self, canceled: &AtomicBool) -> bool {
        // serde_json can report EOF before validating the bytes of an
        // unfinished string, including its UTF-8 and Unicode escapes.
        let mut state = DiscardedValue::default();
        !self.recording.get()
            || self
                .bytes
                .borrow()
                .chunks(JSON_READ_CHUNK_BYTES)
                .all(|chunk| {
                    !canceled.load(Ordering::Acquire) && state.inspect(chunk, canceled).is_ok()
                })
    }

    fn recoverable(&self, canceled: &AtomicBool) -> bool {
        self.valid_prefix(canceled)
            && (!self.recording.get()
                || !read_buffered_json::<Value>(&self.bytes.borrow(), canceled)
                    .is_err_and(|error| !error.is_eof()))
    }
}

struct PositionInput<'a, R> {
    input: R,
    position: &'a Cell<usize>,
}

impl<R: Read> Read for PositionInput<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(bytes)?;
        self.position.set(self.position.get() + count);
        Ok(count)
    }
}

struct EventSpan<'a> {
    raw: &'a str,
    position: &'a Cell<usize>,
}

impl<'de> Visitor<'de> for EventSpan<'_> {
    type Value = Option<std::ops::Range<usize>>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a NetLog JSONL event record")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut event = None;
        while let Some(key) = map.next_key::<String>()? {
            let start = self.position.get();
            // All values have already been validated. Only the event's byte range is needed.
            map.next_value::<IgnoredAny>()?;
            if key == "event" {
                let end = self.position.get();
                let value = self.raw[start..end].trim_start_matches([' ', '\n', '\r', '\t', ':']);
                event = Some(end - value.len()..end);
            }
        }
        Ok(event)
    }
}

fn raw_jsonl_event<'a>(raw: &'a str, canceled: &AtomicBool) -> Result<&'a str, AppError> {
    let error = || parse_error(canceled);
    if raw.len() <= JSON_READ_CHUNK_BYTES {
        let members: BTreeMap<String, &RawValue> =
            serde_json::from_str(raw).map_err(|_| error())?;
        return members
            .get("event")
            .map(|value| value.get())
            .ok_or_else(error);
    }
    let position = Cell::new(0);
    let mut deserializer = serde_json::Deserializer::from_reader(PositionInput {
        input: io::BufReader::with_capacity(
            JSON_READ_CHUNK_BYTES,
            CancelReader {
                reader: raw.as_bytes(),
                canceled,
            },
        ),
        position: &position,
    });
    let span = (&mut deserializer)
        .deserialize_map(EventSpan {
            raw,
            position: &position,
        })
        .map_err(|_| error())?;
    Ok(&raw[span.ok_or_else(error)?])
}

impl<R: Read> Read for RecordInput<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(buffer)?;
        if count == 0 && !buffer.is_empty() {
            self.eof.set(true);
        }
        if self.discarded.active.get() {
            self.discarded
                .state
                .borrow_mut()
                .inspect(&buffer[..count], self.canceled)
                .map_err(io::Error::other)?;
        }
        if self.whitespace_only.get()
            && buffer[..count]
                .iter()
                .any(|byte| !matches!(byte, b' ' | b'\r' | b'\n' | b'\t'))
        {
            return Err(io::Error::other(
                "NetLog JSONL contains records after its end marker",
            ));
        }
        let record_bytes = if self.prefix.get() {
            let start = buffer[..count]
                .iter()
                .position(|byte| !matches!(byte, b' ' | b'\r' | b'\n' | b'\t' | b',' | b':'));
            self.prefix.set(start.is_none());
            start.map_or(0, |start| count - start)
        } else {
            count
        };
        if record_bytes != 0 && self.tail.recording.get() {
            self.tail
                .bytes
                .borrow_mut()
                .extend_from_slice(&buffer[count - record_bytes..count]);
        }
        self.position.set(self.position.get() + count as u64);
        Ok(count)
    }
}

type Sink<'a> = dyn FnMut(Stream, u64, &str) -> Result<(), AppError> + 'a;

#[allow(
    clippy::too_many_lines,
    reason = "Keep the syntax and interrupted-tail decisions together"
)]
pub(super) fn read(
    reader: impl Read,
    canceled: &AtomicBool,
    sink: &mut Sink<'_>,
) -> Result<Document, AppError> {
    if canceled.load(Ordering::Acquire) {
        return Err(parse_error(canceled));
    }
    let position = Cell::new(0);
    let whitespace_only = Cell::new(false);
    let prefix = Cell::new(true);
    let tail = Tail::default();
    let discarded = Discarded::default();
    let eof = Cell::new(false);
    let mut document = Reader {
        fields: Map::new(),
        streams: [false; 2],
        count: 0,
        candidate: false,
        trace_candidate: false,
        canceled,
        position: &position,
        prefix: &prefix,
        tail: &tail,
        discarded: &discarded,
        eof: &eof,
        sink,
        error: None,
    };
    let mut deserializer = serde_json::Deserializer::from_reader(RecordInput {
        input: reader,
        canceled,
        position: &position,
        whitespace_only: &whitespace_only,
        prefix: &prefix,
        tail: &tail,
        discarded: &discarded,
        eof: &eof,
    });
    let first = (&mut document).deserialize(&mut deserializer);
    let error = || parse_error(canceled);
    if let Err(problem) = first {
        if let Some(problem) = document.error {
            return Err(problem);
        }
        if (problem.is_eof() || discarded.interrupted_number.get())
            && !canceled.load(Ordering::Acquire)
            && document.streams[0]
            && document
                .fields
                .get("constants")
                .is_some_and(Value::is_object)
            && !document.fields.contains_key("type")
            && tail.valid_prefix(canceled)
        {
            return document.finish(vec!["NetLog JSON ended before the document was complete. Complete preceding events were recovered; any incomplete final event was ignored.".into()]);
        }
        return Err(error());
    }
    let mut notes = Vec::new();
    if document.fields.get("type").and_then(Value::as_str) != Some("constants") {
        // Whitespace after the root does not form part of a record. `end`
        // validates it without allocating while still reading to container EOF.
        deserializer.end().map_err(|_| error())?;
        return document.finish(notes);
    }
    let mut records = deserializer.into_iter::<Box<RawValue>>();
    if !document
        .fields
        .get("constants")
        .is_some_and(Value::is_object)
    {
        return Err(invalid("NetLog JSONL constants are missing"));
    }
    if document.streams.iter().any(|&started| started) {
        return Err(invalid(
            "NetLog JSONL constants cannot contain an event array",
        ));
    }
    document.streams[0] = true;
    document.fields.insert("fileFormat".into(), "jsonl".into());
    let mut ended = false;
    let mut polled = false;
    loop {
        prefix.set(true);
        if !ended {
            tail.start();
        }
        let Some(record) = records.next() else { break };
        let record = match record {
            Ok(record) => record,
            Err(problem)
                if (problem.is_eof() || eof.get())
                    && !ended
                    && !canceled.load(Ordering::Acquire)
                    && tail.recoverable(canceled) =>
            {
                notes.push("NetLog JSONL ended inside its final record. Complete preceding records were recovered; the incomplete tail was ignored.".into());
                break;
            }
            Err(_) => return Err(error()),
        };
        if ended {
            return Err(invalid(
                "NetLog JSONL contains records after its end marker",
            ));
        }
        let raw = record.get();
        // Validate every member. The RawValue parser only validates lexical structure.
        let mut decoded: Value =
            read_buffered_json(raw.as_bytes(), canceled).map_err(|_| error())?;
        match decoded["type"].as_str() {
            Some("event") if !polled => {
                let event = raw_jsonl_event(raw, canceled)?;
                let relative = event.as_ptr() as usize - raw.as_ptr() as usize;
                let offset = position.get() - raw.len() as u64 + relative as u64;
                document.record(Stream::Netlog, offset, event, &decoded["event"])?;
            }
            Some("polledData") if !polled && decoded.get("polledData").is_some() => {
                document
                    .fields
                    .insert("polledData".into(), decoded["polledData"].take());
                polled = true;
            }
            Some("end") => {
                ended = true;
                tail.recording.set(false);
                whitespace_only.set(true);
            }
            _ => {
                return Err(invalid(
                    "NetLog JSONL contains an invalid, duplicated or out-of-order record",
                ));
            }
        }
    }
    if !ended {
        notes.push("NetLog JSONL has no end marker. The available event prefix was imported; request completion still depends on each recorded request end.".into());
    }
    document.finish(notes)
}

struct Reader<'a> {
    fields: Map<String, Value>,
    streams: [bool; 2],
    count: usize,
    candidate: bool,
    trace_candidate: bool,
    canceled: &'a AtomicBool,
    position: &'a Cell<u64>,
    prefix: &'a Cell<bool>,
    tail: &'a Tail,
    discarded: &'a Discarded,
    eof: &'a Cell<bool>,
    sink: &'a mut Sink<'a>,
    error: Option<AppError>,
}

impl Reader<'_> {
    fn record(
        &mut self,
        stream: Stream,
        offset: u64,
        raw: &str,
        value: &Value,
    ) -> Result<(), AppError> {
        if stream == Stream::Netlog {
            if !value.is_object() {
                return Err(invalid("A NetLog event must be an object"));
            }
            self.count += 1;
            self.candidate |= super::netlog::source_id(&value["source"]).is_some()
                && (value["source"]["type"].is_number() || value["source"]["type"].is_string())
                && (value["type"].is_number() || value["type"].is_string());
        } else if !self.trace_candidate {
            self.trace_candidate = super::netlog_events::candidate(value);
        }
        (self.sink)(stream, offset, raw)
    }

    fn finish(mut self, notes: Vec<String>) -> Result<Document, AppError> {
        let (stream, candidate) = if self.streams[0] {
            let constants = self
                .fields
                .get("constants")
                .filter(|value| value.is_object())
                .ok_or_else(|| invalid("NetLog constants are missing"))?;
            let empty_log = self.count == 0
                && (constants["logFormatVersion"].is_number()
                    || constants["logEventTypes"].is_object()
                    || constants["logSourceType"].is_object());
            (Stream::Netlog, self.candidate || empty_log)
        } else if self.streams[1] && self.trace_candidate {
            let display_unit = self.fields.remove("displayTimeUnit");
            self.fields.insert(
                "constants".into(),
                serde_json::json!({
                    "traceEventTimestampUnit": "microseconds",
                    "traceEventDisplayTimeUnit": display_unit,
                }),
            );
            self.fields
                .insert("fileFormat".into(), "traceEvents".into());
            (Stream::Trace, true)
        } else {
            return Err(invalid(
                "The Chromium trace contains no supported NetLog events",
            ));
        };
        Ok(Document {
            fields: Value::Object(self.fields),
            notes,
            stream,
            candidate,
        })
    }
}

impl<'de> DeserializeSeed<'de> for &mut Reader<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for &mut Reader<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a browser log object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        loop {
            self.prefix.set(true);
            self.tail.start();
            let Some(key) = map.next_key::<String>()? else {
                self.tail.recording.set(false);
                return Ok(());
            };
            self.prefix.set(true);
            match key.as_str() {
                "events" | "traceEvents" => {
                    let stream = if key == "events" {
                        Stream::Netlog
                    } else {
                        Stream::Trace
                    };
                    if self.streams[stream as usize] {
                        return Err(serde::de::Error::custom(
                            "Duplicate browser log event array",
                        ));
                    }
                    map.next_value_seed(Events(self, stream))?;
                }
                "constants" | "polledData" | "clientInfo" | "extensionInfo" | "extensions"
                | "userComments" | "displayTimeUnit" | "type" => {
                    if key == "constants" && self.fields.contains_key(&key) {
                        return Err(serde::de::Error::duplicate_field("constants"));
                    }
                    self.tail.start();
                    self.fields.insert(key, map.next_value()?);
                }
                _ => {
                    // The ignored-value parser checks JSON syntax without
                    // retaining the metadata. The reader validates scalars and
                    // limits nesting since the ignored path skips those checks.
                    self.tail.recording.set(false);
                    self.discarded.active.set(true);
                    let skipped = map.next_value::<IgnoredAny>();
                    self.discarded.active.set(false);
                    let interrupted_number = self
                        .discarded
                        .state
                        .take()
                        .finish_number(skipped.is_err() && self.eof.get(), self.canceled)
                        .map_err(serde::de::Error::custom)?;
                    self.discarded.interrupted_number.set(interrupted_number);
                    skipped?;
                }
            }
        }
    }
}

struct Events<'a, 'b>(&'a mut Reader<'b>, Stream);

impl<'de> DeserializeSeed<'de> for Events<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Events<'_, '_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a browser log event array")
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut sequence: S) -> Result<(), S::Error> {
        self.0.streams[self.1 as usize] = true;
        loop {
            self.0.prefix.set(true);
            self.0.tail.start();
            let Some(value) = sequence.next_element::<Value>()? else {
                self.0.tail.recording.set(false);
                return Ok(());
            };
            let tail = self.0.tail.bytes.borrow();
            // The reader counts bytes pulled from the input. serde needs a
            // single-byte lookahead to finish a JSON number, which isn't
            // included in the raw value. Chromium traces can have scalars.
            let peeked = tail
                .first()
                .is_some_and(|b| b.is_ascii_digit() || *b == b'-')
                && tail.last().is_some_and(|b| !b.is_ascii_digit());
            let raw = std::str::from_utf8(&tail[..tail.len() - usize::from(peeked)])
                .map_err(serde::de::Error::custom)?;
            let offset = self.0.position.get() - tail.len() as u64;
            if let Err(error) = self.0.record(self.1, offset, raw, &value) {
                self.0.error = Some(error);
                return Err(serde::de::Error::custom("Invalid browser log record"));
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Result<(Document, Vec<String>), AppError> {
        let mut records = Vec::new();
        let document = read(
            input.as_bytes(),
            &AtomicBool::new(false),
            &mut |_, offset, raw| {
                let offset = usize::try_from(offset).unwrap();
                assert_eq!(&input[offset..offset + raw.len()], raw);
                records.push(raw.into());
                Ok(())
            },
        )?;
        Ok((document, records))
    }

    #[test]
    fn streams_complete_json_and_jsonl_records_with_original_bytes() {
        let original = r#"{ "type": 4, "params": {"delimiters":"},["} }"#;
        let (document, records) =
            parse(&format!(r#"{{"events":[{original}],"constants":{{}}}}"#)).unwrap();
        assert_eq!(records, [original]);
        assert_eq!(document.notes, Vec::<String>::new());

        let prefix = format!(
            "{{\"type\":\"constants\",\"constants\":{{}}}}\n{{\"type\":\"ev\\u0065nt\",\"event\":{original}}}\n"
        );
        let (document, records) = parse(&format!("{prefix}{{\"type\":\"end\"}}\n")).unwrap();
        assert_eq!(document.fields["fileFormat"], "jsonl");
        assert_eq!(records, [original]);
        assert_eq!(document.notes, Vec::<String>::new());
        let (document, records) =
            parse(&format!("{prefix}{{\"type\":\"event\",\"event\":")).unwrap();
        assert_eq!(records, [original]);
        assert_eq!(document.notes.len(), 2);
        for tail in [
            "{broken}",
            "{\"type\":\"constants\",\"constants\":{}}",
            "{\"type\":\"end\"}\n{\"type\":\"event\",\"event\":{}}",
        ] {
            assert!(parse(&format!("{prefix}{tail}")).is_err());
        }
    }

    #[test]
    fn an_interrupted_array_recovers_only_complete_events() {
        let prefix = r#"{"constants":{},"events":[{"type":4}"#;
        for tail in ["", ",{\"type\":", "],\"polledData\":{"] {
            let (document, records) = parse(&format!("{prefix}{tail}")).unwrap();
            assert_eq!(records, [r#"{"type":4}"#]);
            assert_eq!(document.notes.len(), 1);
        }
        for tail in [",{broken}", ",]", ",null,", ",[],", "] } {}", "] } junk"] {
            assert!(parse(&format!("{prefix}{tail}")).is_err());
        }
    }

    #[test]
    fn netlog_interrupted_records_with_invalid_values_fail_validation() {
        let json = r#"{"constants":{},"events":[{"type":4},"#;
        let lines = "{\"type\":\"constants\",\"constants\":{}}\n{\"type\":\"event\",\"event\":{\"type\":4}}\n";
        for prefix in [json, lines] {
            for object in [
                br#"{"bad":1e999,"#.as_slice(),
                br#"{"bad":"\uD800","#,
                b"{\"bad\":\"\xff\",",
            ] {
                let input = [prefix.as_bytes(), object].concat();
                assert!(
                    read(input.as_slice(), &AtomicBool::default(), &mut |_, _, _| Ok(
                        ()
                    ))
                    .is_err(),
                    "{input:?}"
                );
            }
        }
    }

    #[test]
    fn netlog_recovery_distinguishes_invalid_strings_from_valid_prefixes() {
        let json = br#"{"constants":{},"events":[{"type":4},{"params":{"x":""#;
        let lines = b"{\"type\":\"constants\",\"constants\":{}}\n{\"type\":\"event\",\"event\":{\"type\":4}}\n{\"type\":\"event\",\"event\":{\"params\":{\"x\":\"";
        let metadata = br#"{"constants":{},"events":[{"type":4}],"userComments":""#;
        let key = br#"{"constants":{},"events":[{"type":4}],""#;
        for (prefix, notes) in [
            (json.as_slice(), 1),
            (lines.as_slice(), 2),
            (metadata.as_slice(), 1),
            (key.as_slice(), 1),
        ] {
            for tail in [br"\uG".as_slice(), br"\uD83D\uE", b"\xff", b"\xf0("] {
                let input = [prefix, tail].concat();
                assert!(
                    read(input.as_slice(), &AtomicBool::default(), &mut |_, _, _| Ok(
                        ()
                    ))
                    .is_err(),
                    "{input:?}"
                );
            }
            for tail in [br"\u0".as_slice(), br"\uD83D\uD", b"\xf0\x9f"] {
                let input = [prefix, tail].concat();
                let mut records = Vec::new();
                let document = read(
                    input.as_slice(),
                    &AtomicBool::default(),
                    &mut |_, _, raw| {
                        records.push(raw.to_owned());
                        Ok(())
                    },
                )
                .unwrap_or_else(|error| panic!("{input:?}: {error:?}"));
                assert_eq!(records, [r#"{"type":4}"#]);
                assert_eq!(document.notes.len(), notes);
            }
        }
    }

    #[test]
    fn netlog_jsonl_rejects_event_arrays_in_the_constants_record() {
        for field in ["events", "traceEvents"] {
            assert!(
                parse(&format!(
                    "{{\"{field}\":[{{\"type\":4}}],\"type\":\"constants\",\"constants\":{{}}}}\n{{\"type\":\"end\"}}"
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn document_accepts_long_whitespace_and_rejects_trailing_records() {
        let input = format!(
            r#"{{"constants":{{}},"events":[]}}{}"#,
            " ".repeat(1024 * 1024 + 1)
        );
        assert!(parse(&input).is_ok());
        assert!(parse(&(input + "{} ")).is_err());
        let lines = format!(
            "{{\"type\":\"constants\",\"constants\":{{}}}}\n{{\"type\":\"end\"}}{}",
            " ".repeat(1024 * 1024 + 1)
        );
        assert!(parse(&lines).is_ok());
        assert!(parse(&(lines + "{} ")).is_err());
        let spaces = " ".repeat(1024 * 1024 + 1);
        let document =
            format!(r#"{{"constants":{{}},"events":[{{"type":4}},{spaces}{{"type":5}}]}}"#);
        let (_, events) = parse(&document).unwrap();
        assert_eq!(events, [r#"{"type":4}"#, r#"{"type":5}"#]);
    }

    #[test]
    fn trace_numeric_members_keep_their_original_byte_ranges() {
        let (_, records) = parse(r#"{"traceEvents":[123, -2.5e+02 , {"cat":"netlog","ph":"X","name":"SSL_CONNECT","id":"1","ts":10,"dur":5},4]}"#).unwrap();
        assert_eq!(records[0..2], ["123", "-2.5e+02"]);
        assert_eq!(records[3], "4");
    }

    #[test]
    fn streams_large_discarded_trace_metadata_and_preserves_record_offsets() {
        let event = r#"{"cat":"netlog","ph":"X","name":"SSL_CONNECT","id":"1","ts":10,"dur":5}"#;
        let block = format!(
            r#""systemTraceEvents":"{} \uD83D\uDE00 ✅""#,
            r"ftrace record\n".repeat(220_000)
        );
        for value in [
            format!("{{{block},\"traceEvents\":[{event}]}}"),
            format!("{{\"traceEvents\":[{event}],{block}}}"),
        ] {
            let (document, records) = parse(&value).unwrap();
            assert_eq!(records, [event]);
            assert!(document.fields.get("systemTraceEvents").is_none());
        }
    }

    #[test]
    fn validates_discarded_members_and_preserves_null_polled_data() {
        let input = b"{\"constants\":{},\"events\":[],\"ignored\":\"\xff\"}";
        assert!(
            read(
                input.as_slice(),
                &AtomicBool::new(false),
                &mut |_, _, _| Ok(())
            )
            .is_err()
        );
        let (doc, _) = parse(
            r#"{"type":"constants","constants":{}}
            {"type":"polledData","polledData":null}
            {"type":"end"}"#,
        )
        .unwrap();
        assert_eq!(doc.fields.get("polledData"), Some(&Value::Null));
        let prefix = r#"{"constants":{},"events":[{"type":4}],"ignored":"#;
        for value in [
            r#""\uD800""#,
            r#""\uD800\u0041""#,
            r#""\uDC00""#,
            r#""\uD83D\u00"#,
            r#""\uDC"#,
            "[1e999",
        ] {
            assert!(parse(&format!("{prefix}{value}")).is_err(), "{value}");
        }
        let invalid = [prefix.as_bytes(), b"\"\\u0\xe2"].concat();
        assert!(
            read(
                invalid.as_slice(),
                &AtomicBool::default(),
                &mut |_, _, _| Ok(())
            )
            .is_err()
        );
        let lines = "{\"type\":\"constants\",\"constants\":{}}\n{\"type\":\"event\",\"event\":{\"type\":4}}\n";
        for partial in ["1e", "1.", "-"] {
            assert!(parse(&format!("{prefix}[{partial}")).is_ok(), "{partial}");
            assert!(
                parse(&format!(
                    "{lines}{{\"type\":\"event\",\"event\":{{\"size\":{partial}"
                ))
                .is_ok(),
                "{partial}"
            );
            assert!(parse(&format!("{prefix}[{partial}]")).is_err(), "{partial}");
        }
        let nested = format!("{prefix}{}{} }}", "[".repeat(128), "]".repeat(128));
        assert!(parse(&nested).is_err());
        for record in [
            r#"{"type":"end","ignored":"\uD800"}"#,
            r#"{"type":"end","ignored":1e999}"#,
        ] {
            assert!(
                parse(&format!(
                    "{{\"type\":\"constants\",\"constants\":{{}}}}\n{record}"
                ))
                .is_err()
            );
        }
    }
}
