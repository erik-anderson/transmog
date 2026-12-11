//! Chrome Trace Event JSON exported from Chromium's `NetLog` observer.
use super::netlog_store::{
    Index, Range, Rows, Scratch, Table, Writer, check, check_resident_bytes, f64_at, lower_bound,
    read_range, sort, u32_at, word,
};
use super::{AppError, AtomicBool, Value, invalid, netlog_lines::Stream};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::{BufReader, Read, Seek};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
enum Namespace {
    Netlog,
    LocalTrack,
    GlobalTrack,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct SourceKey {
    category: String,
    process: Option<String>,
    scope: Option<String>,
    namespace: Namespace,
    id: String,
}

impl SourceKey {
    fn from_event(event: &Value) -> Option<(Self, String)> {
        let category = event["cat"].as_str()?.trim();
        if !category.split(',').map(str::trim).any(|name| {
            matches!(
                name,
                "netlog"
                    | "netlog.sensitive"
                    | "disabled-by-default-netlog"
                    | "disabled-by-default-netlog.sensitive"
            )
        }) {
            return None;
        }
        let (namespace, id) = if let Some(id) = identifier(&event["id2"]["local"]) {
            (Namespace::LocalTrack, id)
        } else if let Some(id) = identifier(&event["id2"]["global"]) {
            (Namespace::GlobalTrack, id)
        } else {
            let args = &event["args"];
            (
                Namespace::Netlog,
                identifier(&event["id"])
                    .or_else(|| identifier(&args["source_id"]))
                    .or_else(|| identifier(&args["source"]["id"]))?,
            )
        };
        let process = (namespace != Namespace::GlobalTrack)
            .then(|| identifier(&event["pid"]).map(|pid| canonical_id(&pid)))
            .flatten();
        Some((
            Self {
                category: category.into(),
                process,
                scope: event["scope"]
                    .as_str()
                    .filter(|scope| !scope.is_empty())
                    .map(str::to_owned),
                namespace,
                id: canonical_id(&id),
            },
            id,
        ))
    }

    fn label(&self) -> String {
        let mut label = self.category.clone();
        match (self.namespace, &self.process) {
            (Namespace::GlobalTrack, _) => label.push_str(", global track"),
            (_, Some(process)) => {
                label.push_str(", PID ");
                label.push_str(process);
            }
            _ => {}
        }
        if let Some(scope) = &self.scope {
            label.push_str(", scope ");
            label.push_str(scope);
        }
        label
    }
}

fn identifier(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return (!text.is_empty()).then(|| text.to_owned());
    }
    (value.is_i64() || value.is_u64()).then(|| value.to_string())
}

fn canonical_id(id: &str) -> String {
    id.strip_prefix("0x")
        .or_else(|| id.strip_prefix("0X"))
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .or_else(|| id.parse().ok())
        .map_or_else(|| id.to_owned(), |number| number.to_string())
}

#[derive(Clone, Copy)]
enum Phase {
    Begin,
    End,
    Instant,
    Complete,
}

impl Phase {
    fn from_event(event: &Value, start: f64) -> Option<Self> {
        match event["ph"].as_str()? {
            "B" | "S" | "b" => Some(Self::Begin),
            "E" | "F" | "e" => Some(Self::End),
            "I" | "T" | "i" | "n" | "p" => Some(Self::Instant),
            "X" => {
                let duration = number(&event["dur"])?;
                let end = start + duration;
                (duration >= 0.0 && end.is_finite()).then_some(Self::Complete)
            }
            _ => None,
        }
    }
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|value| value.is_finite())
}

pub(super) fn candidate(event: &Value) -> bool {
    SourceKey::from_event(event).is_some()
        && number(&event["ts"]).is_some_and(|time| Phase::from_event(event, time).is_some())
        && event["name"].as_str().is_some_and(|name| !name.is_empty())
}

fn source_type(event: &Value) -> Option<&str> {
    let args = &event["args"];
    args["source_type"]
        .as_str()
        .or_else(|| args["source"]["type"].as_str())
        .filter(|source| !source.is_empty())
}

fn identity(key: &SourceKey) -> Result<[u8; 32], AppError> {
    let serialized =
        serde_json::to_vec(key).map_err(|_| invalid("Invalid Chromium trace source identity"))?;
    Ok(Sha256::digest(serialized).into())
}

fn range_at(row: &[u8], offset: usize) -> Range {
    Range {
        offset: u64::from(u32_at(row, offset)),
        length: u32_at(row, offset + 4) as usize,
    }
}

fn put_range(row: &mut [u8], offset: usize, range: Range) {
    row[offset..offset + 4].copy_from_slice(
        &u32::try_from(range.offset)
            .expect("accepted record offsets fit u32")
            .to_le_bytes(),
    );
    row[offset + 4..offset + 8].copy_from_slice(
        &u32::try_from(range.length)
            .expect("accepted record lengths fit u32")
            .to_le_bytes(),
    );
}

const NO_RANGE: Range = Range {
    offset: 0,
    length: 0,
};
const NAME: u8 = 1 << 2;
const SOURCE_TYPE: u8 = 1 << 3;

#[derive(Debug)]
pub(super) struct Trace {
    tracks_by_digest: Table<52>,
    tracks_by_first: Table<52>,
    records: Table<16>,
}

impl Trace {
    pub(super) fn bytes(&self) -> u64 {
        self.tracks_by_digest.bytes() + self.tracks_by_first.bytes() + self.records.bytes()
    }

    pub(super) fn reader(&self) -> Result<TraceReader<'_>, AppError> {
        TraceReader::open(
            &self.tracks_by_digest,
            &self.tracks_by_first,
            Some(&self.records),
        )
    }
}

struct TrackDescription {
    id: u32,
    original: String,
    scope: String,
    fallback: String,
}

pub(super) struct TraceReader<'a> {
    digest: Rows<'a, 52>,
    first: Rows<'a, 52>,
    count: usize,
    records: Option<Rows<'a, 16>>,
    last_track: Option<TrackDescription>,
    buffer: Vec<u8>,
}

impl<'a> TraceReader<'a> {
    fn open(
        digest: &'a Table<52>,
        first: &'a Table<52>,
        records: Option<&'a Table<16>>,
    ) -> Result<Self, AppError> {
        Ok(Self {
            digest: digest.reader()?,
            first: first.reader()?,
            count: first.len(),
            records: records.map(Table::reader).transpose()?,
            last_track: None,
            buffer: Vec::new(),
        })
    }

    fn track_for(&mut self, digest: &[u8; 32]) -> Result<Option<u32>, AppError> {
        let index = lower_bound(0..self.count, |index| {
            Ok(self.digest.get(index)?[..32] < digest[..])
        })?;
        if index == self.count {
            return Ok(None);
        }
        let row = self.digest.get(index)?;
        if row[..32] != digest[..] {
            return Ok(None);
        }
        let first = u32_at(&row, 32);
        let index = lower_bound(0..self.count, |index| {
            Ok(u32_at(&self.first.get(index)?, 32) < first)
        })?;
        Ok(Some(
            u32::try_from(index + 1).expect("track index fits u32"),
        ))
    }

    pub(super) fn reconstruct(
        &mut self,
        input: &mut BufReader<impl Read + Seek>,
        record: usize,
        mut raw: Value,
        synthetic: bool,
    ) -> Result<(Value, usize), AppError> {
        let row = self
            .records
            .as_mut()
            .expect("the trace was published")
            .get(record)?;
        let original = u32_at(&row, 0) as usize;
        let name = range_at(&row, 4);
        let track = u32_at(&row, 12);
        self.event(input, &mut raw, track, name, synthetic)
            .map(|event| (event, original))
    }

    fn event(
        &mut self,
        input: &mut BufReader<impl Read + Seek>,
        raw: &mut Value,
        id: u32,
        paired: Range,
        synthetic: bool,
    ) -> Result<Value, AppError> {
        if self.last_track.as_ref().is_none_or(|track| track.id != id) {
            let track = self.first.get(id as usize - 1)?;
            let first = range_at(&track, 36);
            let head = read_range(input, first, &mut self.buffer)?;
            let (key, original) = SourceKey::from_event(&head)
                .ok_or_else(|| invalid("Invalid Chromium trace track"))?;
            let fallback = range_at(&track, 44);
            let fallback = if fallback.length == 0 || fallback.offset == first.offset {
                source_type(&head).unwrap_or_default().to_owned()
            } else {
                let typed = read_range(input, fallback, &mut self.buffer)?;
                source_type(&typed).unwrap_or_default().to_owned()
            };
            self.last_track = Some(TrackDescription {
                id,
                original,
                scope: key.label(),
                fallback,
            });
        }
        let track = self.last_track.as_ref().expect("the track is loaded");
        let source = json!({
            "id": id,
            "type": source_type(raw).unwrap_or(&track.fallback),
            "originalId": track.original,
            "scope": track.scope,
        });
        let time = number(&raw["ts"]).ok_or_else(|| invalid("Invalid Chromium trace timestamp"))?;
        let phase =
            Phase::from_event(raw, time).ok_or_else(|| invalid("Invalid Chromium trace phase"))?;
        let kind = if paired.length == 0 {
            raw["name"].as_str().unwrap_or_default().to_owned()
        } else {
            let begin = read_range(input, paired, &mut self.buffer)?;
            begin["name"].as_str().unwrap_or_default().to_owned()
        };
        if synthetic {
            let mut params = serde_json::Map::new();
            let original_params = &raw["args"]["params"];
            // Complete spans record endpoints and results in one event. Replay
            // the transport fields at the end without copying unrelated args.
            for key in [
                "remote_address",
                "local_address",
                "version",
                "cipher_suite",
                "negotiated_protocol",
                "next_proto",
                "is_resumed",
                "net_error",
                "cert_status",
                "is_issued_by_known_root",
                "ssl_lib_error",
                "cert_count",
                "certificates",
                "verified_cert",
            ] {
                if let Some(value) = original_params.get(key) {
                    params.insert(key.into(), value.clone());
                }
            }
            return Ok(json!({
                "source": source, "type": kind, "phase": "PHASE_END",
                "time": (time + number(&raw["dur"]).unwrap_or_default()) / 1000.0,
                "params": params,
            }));
        }
        let mut params = raw
            .get_mut("args")
            .and_then(|args| args.get_mut("params"))
            .map_or(Value::Null, Value::take);
        if let Some(id) = identifier(&params["source_dependency"]["id"])
            && let Some((mut key, _)) = SourceKey::from_event(raw)
        {
            // Perfetto track IDs and NetLog dependency IDs are distinct namespaces.
            key.namespace = Namespace::Netlog;
            key.id = canonical_id(&id);
            if let Some(target) = self.track_for(&identity(&key)?)? {
                params["source_dependency"]["id"] = json!(target);
            } else if let Some(params) = params.as_object_mut() {
                params.remove("source_dependency");
            }
        }
        Ok(json!({
            "source": source, "type": kind,
            "phase": match phase {
                Phase::Begin | Phase::Complete => "PHASE_BEGIN",
                Phase::End => "PHASE_END",
                Phase::Instant => "PHASE_NONE",
            },
            "traceComplete": matches!(phase, Phase::Complete),
            "time": time / 1000.0, "params": params
        }))
    }
}

struct TrackTable {
    by_digest: Table<52>,
    by_first: Table<52>,
    timeline: Table<57>,
    names: usize,
    begins: usize,
}

fn scan_candidates(index: &Index, canceled: &AtomicBool) -> Result<Table<85>, AppError> {
    let directory = index.directory();
    let mut candidates = Writer::<85>::new(directory, 0)?;
    let records = index.resident_record_bytes();
    index
        .scan()?
        .records(Stream::Trace, canceled, |record, range, event| {
            let Some(time) = number(&event["ts"]) else {
                return Ok(());
            };
            let Some(phase) = Phase::from_event(&event, time) else {
                return Ok(());
            };
            let Some((key, _)) = SourceKey::from_event(&event) else {
                return Ok(());
            };
            let name = event["name"].as_str().filter(|name| !name.is_empty());
            let mut row = [0; 85];
            row[..32].copy_from_slice(&identity(&key)?);
            if let Some(name) = name {
                row[32..64].copy_from_slice(&Sha256::digest(name.as_bytes()));
            }
            row[64..68].copy_from_slice(
                &u32::try_from(record)
                    .expect("trace ordinal fits u32")
                    .to_le_bytes(),
            );
            row[68..76].copy_from_slice(&time.to_le_bytes());
            put_range(&mut row, 76, range);
            row[84] = phase as u8
                | (u8::from(name.is_some()) * NAME)
                | (u8::from(source_type(&event).is_some()) * SOURCE_TYPE);
            candidates.push_bounded(row, records, 1)
        })?;
    sort(candidates.finish()?, directory, canceled, |a, b| {
        a[..64].cmp(&b[..64])
    })
}

fn scan_tracks(index: &Index, canceled: &AtomicBool) -> Result<TrackTable, AppError> {
    let directory = index.directory();
    let candidates = scan_candidates(index, canceled)?;
    let timeline_bytes =
        index.resident_record_bytes() + candidates.bytes() + candidates.len() as u64 * 57;
    if directory.is_none() {
        check_resident_bytes(timeline_bytes)?;
    }
    let mut input = candidates.reader()?;
    let mut digest_tracks = Writer::new(directory, 0)?;
    let mut first_tracks = Writer::new(directory, 0)?;
    let mut timeline = Writer::new(directory, candidates.len())?;
    let mut key = None;
    let mut name = None;
    let mut names = 0_u32;
    let mut begins = 0;
    let mut first: Option<(u32, Range)> = None;
    let mut typed: Option<(u32, Range)> = None;
    let mut save_track =
        |key: [u8; 32], (record, range), typed: Option<(u32, Range)>| -> Result<(), AppError> {
            let mut row = [0; 52];
            row[..32].copy_from_slice(&key);
            row[32..36].copy_from_slice(&u32::to_le_bytes(record));
            put_range(&mut row, 36, range);
            put_range(&mut row, 44, typed.map_or(NO_RANGE, |(_, range)| range));
            digest_tracks.push_bounded(row, timeline_bytes, 2)?;
            first_tracks.push_bounded(row, timeline_bytes, 2)
        };
    for i in 0..candidates.len() {
        if i.is_multiple_of(4096) {
            check(canceled)?;
        }
        let row = input.get(i)?;
        let digest = word::<32>(&row, 0);
        if key != Some(digest) {
            if let Some(old) = key {
                save_track(
                    old,
                    first.take().expect("the track has a first event"),
                    typed.take(),
                )?;
            }
            key = Some(digest);
            name = None;
        }
        let record = u32_at(&row, 64);
        let range = range_at(&row, 76);
        if first.is_none_or(|(first, _)| record < first) {
            first = Some((record, range));
        }
        if row[84] & SOURCE_TYPE != 0 && typed.is_none_or(|(first, _)| record < first) {
            typed = Some((record, range));
        }
        let mut slot = 0;
        if row[84] & NAME != 0 {
            let digest = word::<32>(&row, 32);
            if name != Some(digest) {
                name = Some(digest);
                names += 1;
            }
            slot = names;
            begins += usize::from(row[84] & 3 == Phase::Begin as u8);
        }
        let mut next = [0; 57];
        next[..32].copy_from_slice(&row[..32]);
        next[32..53].copy_from_slice(&row[64..]);
        next[53..].copy_from_slice(&slot.to_le_bytes());
        timeline.push(next)?;
    }
    if let Some(key) = key {
        save_track(key, first.expect("the track has a first event"), typed)?;
    }
    drop(input);
    drop(candidates);
    Ok(TrackTable {
        by_digest: digest_tracks.finish()?,
        by_first: sort(first_tracks.finish()?, directory, canceled, |a, b| {
            u32_at(a, 32).cmp(&u32_at(b, 32))
        })?,
        timeline: sort(timeline.finish()?, directory, canceled, |a, b| {
            a[..32]
                .cmp(&b[..32])
                .then_with(|| {
                    f64_at(a, 36)
                        .partial_cmp(&f64_at(b, 36))
                        .expect("finite trace time")
                })
                .then_with(|| u32_at(a, 32).cmp(&u32_at(b, 32)))
        })?,
        names: names as usize,
        begins,
    })
}

struct OpenEvents {
    // Each BEGIN joins the per-track stack and the stack for its exact name.
    // Named ends can unlink from the middle of the track stack in constant
    // time. Both stacks live in scratch rows in temporary-file mode.
    rows: Scratch<24>,
    heads: Scratch<4>,
    latest: u32,
}

impl OpenEvents {
    fn push(&mut self, index: u32, slot: u32, range: Range) -> Result<(), AppError> {
        let previous_named = self.heads.get(slot as usize)?;
        let mut row = [0; 24];
        row[..4].copy_from_slice(&self.latest.to_le_bytes());
        row[8..12].copy_from_slice(&previous_named);
        row[12..16].copy_from_slice(&slot.to_le_bytes());
        put_range(&mut row, 16, range);
        self.rows.set(index as usize, row)?;
        if self.latest != 0 {
            let mut row = self.rows.get(self.latest as usize)?;
            row[4..8].copy_from_slice(&index.to_le_bytes());
            self.rows.set(self.latest as usize, row)?;
        }
        self.latest = index;
        self.heads.set(slot as usize, index.to_le_bytes())
    }

    fn pop(&mut self, slot: u32) -> Result<Range, AppError> {
        let index = if slot == 0 {
            self.latest
        } else {
            u32::from_le_bytes(self.heads.get(slot as usize)?)
        };
        if index == 0 {
            return Ok(NO_RANGE);
        }
        let row = self.rows.get(index as usize)?;
        let previous = u32_at(&row, 0);
        let next = u32_at(&row, 4);
        if next == 0 {
            self.latest = previous;
        } else {
            let mut next_row = self.rows.get(next as usize)?;
            next_row[..4].copy_from_slice(&previous.to_le_bytes());
            self.rows.set(next as usize, next_row)?;
        }
        if previous != 0 {
            let mut previous_row = self.rows.get(previous as usize)?;
            previous_row[4..8].copy_from_slice(&next.to_le_bytes());
            self.rows.set(previous as usize, previous_row)?;
        }
        self.heads.set(u32_at(&row, 12) as usize, word(&row, 8))?;
        Ok(range_at(&row, 16))
    }
}

fn pair(index: &Index, tracks: &TrackTable, canceled: &AtomicBool) -> Result<Table<24>, AppError> {
    let directory = index.directory();
    let head_count = if tracks.begins == 0 {
        1
    } else {
        tracks.names + 1
    };
    if directory.is_none() {
        check_resident_bytes(
            index.resident_record_bytes()
                + tracks.by_digest.bytes()
                + tracks.by_first.bytes()
                + tracks.timeline.bytes()
                + (tracks.begins as u64 + 1) * 24
                + head_count as u64 * 4
                + tracks.timeline.len() as u64 * 24,
        )?;
    }
    let mut open = OpenEvents {
        rows: Scratch::new(directory, tracks.begins + 1)?,
        heads: Scratch::new(directory, head_count)?,
        latest: 0,
    };
    let mut tracks_by_id = TraceReader::open(&tracks.by_digest, &tracks.by_first, None)?;
    let mut timeline = tracks.timeline.reader()?;
    let mut output = Writer::new(directory, tracks.timeline.len())?;
    let mut track = None;
    let mut id = 0;
    let mut begin = 0;
    for i in 0..tracks.timeline.len() {
        if i.is_multiple_of(1024) {
            check(canceled)?;
        }
        let row = timeline.get(i)?;
        let digest = word::<32>(&row, 0);
        if track != Some(digest) {
            id = tracks_by_id
                .track_for(&digest)?
                .expect("timeline track was indexed");
            track = Some(digest);
            open.latest = 0;
        }
        let phase = row[52] & 3;
        let slot = u32_at(&row, 53);
        let range = range_at(&row, 44);
        let mut paired = NO_RANGE;
        if phase == Phase::Begin as u8 && slot != 0 {
            begin += 1;
            open.push(begin, slot, range)?;
        } else if phase == Phase::End as u8 && tracks.begins != 0 {
            paired = open.pop(slot)?;
        }
        if slot == 0 && paired.length == 0 {
            continue;
        }
        let mut next = [0; 24];
        next[..4].copy_from_slice(&id.to_le_bytes());
        next[4..8].copy_from_slice(&row[32..36]);
        put_range(&mut next, 8, range);
        if slot == 0 {
            put_range(&mut next, 16, paired);
        }
        output.push(next)?;
    }
    drop(open);
    sort(output.finish()?, directory, canceled, |a, b| {
        u32_at(a, 4).cmp(&u32_at(b, 4))
    })
}

pub(super) fn normalize(
    index: &Index,
    canceled: &AtomicBool,
    mut emit: impl FnMut(usize, usize, Range, Value, bool, bool) -> Result<(), AppError>,
) -> Result<Trace, AppError> {
    let tracks = scan_tracks(index, canceled)?;
    let paired = pair(index, &tracks, canceled)?;
    if paired.len() == 0 {
        return Err(invalid(
            "The Chromium trace contains no supported NetLog events",
        ));
    }
    let TrackTable {
        by_digest,
        by_first,
        timeline,
        ..
    } = tracks;
    drop(timeline);
    let mut decoder = TraceReader::open(&by_digest, &by_first, None)?;
    let mut ordered = paired.reader()?;
    let mut records = Writer::new(index.directory(), paired.len())?;
    let mut input = BufReader::with_capacity(64 * 1024, index.records_file()?);
    let mut buffer = Vec::new();
    for record in 0..paired.len() {
        check(canceled)?;
        let row = ordered.get(record)?;
        let id = u32_at(&row, 0);
        let original = u32_at(&row, 4) as usize;
        let range = range_at(&row, 8);
        let name = range_at(&row, 16);
        let mut raw = read_range(&mut input, range, &mut buffer)?;
        let complete = raw["ph"] == "X";
        let tail = complete
            .then(|| decoder.event(&mut input, &mut raw, id, name, true))
            .transpose()?;
        let event = decoder.event(&mut input, &mut raw, id, name, false)?;
        emit(record, original, range, event, false, complete)?;
        if let Some(end) = tail {
            emit(record, original, range, end, true, false)?;
        }
        let mut meta = [0; 16];
        meta[..4].copy_from_slice(&row[4..8]);
        meta[4..12].copy_from_slice(&row[16..24]);
        meta[12..].copy_from_slice(&row[..4]);
        records.push(meta)?;
    }
    Ok(Trace {
        tracks_by_digest: by_digest,
        tracks_by_first: by_first,
        records: records.finish()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traces::json::netlog_store::Records;

    #[test]
    fn netlog_named_trace_ends_unlink_from_the_middle_of_a_track() {
        let canceled = AtomicBool::default();
        for temporary in [false, true] {
            let mut records = Records::select(temporary).unwrap();
            for (phase, name, time) in [
                ("e", None, 40),
                ("b", Some("TCP_CONNECT"), 10),
                ("b", Some("SSL_CONNECT"), 20),
                ("e", Some("TCP_CONNECT"), 30),
                ("e", None, 50),
            ] {
                let raw = json!({"cat": "netlog", "id": "7", "pid": 2, "ph": phase, "name": name, "ts": time});
                records.append(Stream::Trace, 0, &raw.to_string()).unwrap();
            }
            let index = records.finish(&canceled).unwrap();
            let mut observed = Vec::new();
            normalize(&index, &canceled, |_, original, _, value, _, _| {
                observed.push((original, value["type"].as_str().unwrap().to_owned()));
                Ok(())
            })
            .unwrap();
            assert_eq!(
                observed,
                [
                    (0, "SSL_CONNECT"),
                    (1, "TCP_CONNECT"),
                    (2, "SSL_CONNECT"),
                    (3, "TCP_CONNECT")
                ]
                .map(|(record, kind)| (record, kind.to_owned()))
            );
        }
    }
}
