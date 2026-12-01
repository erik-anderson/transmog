//! Chrome Trace Event JSON exported from Chromium's `NetLog` observer.
use super::{AppError, AtomicBool, HashMap, Ordering, Value, invalid, unavailable};
use serde_json::json;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Namespace {
    Netlog,
    LocalTrack,
    GlobalTrack,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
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
    Complete(f64),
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
                (duration >= 0.0 && end.is_finite()).then_some(Self::Complete(end))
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

struct TraceSource {
    key: SourceKey,
    original_id: String,
    source_type: String,
    open_events: Vec<String>,
}

struct TraceEvent {
    source: usize,
    original_index: usize,
    time: f64,
    phase: Phase,
    raw: Value,
    resolved_name: Option<String>,
}

#[derive(Default)]
struct TraceRecords {
    events: Vec<TraceEvent>,
    sources: Vec<TraceSource>,
    lookup: HashMap<SourceKey, usize>,
}

impl TraceEvent {
    fn kind(&self, open_events: &mut Vec<String>) -> Option<String> {
        let name = self.raw["name"].as_str().filter(|name| !name.is_empty());
        match self.phase {
            Phase::Begin => {
                let name = name?.to_owned();
                open_events.push(name.clone());
                Some(name)
            }
            Phase::End => {
                let Some(name) = name else {
                    return open_events.pop();
                };
                if let Some(index) = open_events.iter().rposition(|open| open == name) {
                    open_events.remove(index);
                }
                Some(name.to_owned())
            }
            Phase::Instant | Phase::Complete(_) => name.map(str::to_owned),
        }
    }
}

fn check_canceled(canceled: &AtomicBool) -> Result<(), AppError> {
    if canceled.load(Ordering::Acquire) {
        Err(unavailable("Trace import canceled"))
    } else {
        Ok(())
    }
}

fn source_type(event: &Value) -> Option<&str> {
    let args = &event["args"];
    args["source_type"]
        .as_str()
        .or_else(|| args["source"]["type"].as_str())
        .filter(|source| !source.is_empty())
}

fn match_dependency(params: &mut Value, source: &SourceKey, lookup: &HashMap<SourceKey, usize>) {
    let Some(id) = identifier(&params["source_dependency"]["id"]) else {
        return;
    };
    // An exported Perfetto track ID is not the NetLog source ID recorded in params.
    // Resolve explicit NetLog IDs in their own scope and keep unmatched references raw.
    let mut key = source.clone();
    key.namespace = Namespace::Netlog;
    key.id = canonical_id(&id);
    if let Some(index) = lookup.get(&key) {
        params["source_dependency"]["id"] = json!(index + 1);
    } else if let Some(params) = params.as_object_mut() {
        params.remove("source_dependency");
    }
}

fn collect_sources(events: Vec<Value>, canceled: &AtomicBool) -> Result<TraceRecords, AppError> {
    let mut trace = TraceRecords::default();
    for (original_index, raw) in events.into_iter().enumerate() {
        check_canceled(canceled)?;
        let Some(time) = number(&raw["ts"]) else {
            continue;
        };
        let Some(phase) = Phase::from_event(&raw, time) else {
            continue;
        };
        let Some((key, original_id)) = SourceKey::from_event(&raw) else {
            continue;
        };
        let source = *trace.lookup.entry(key.clone()).or_insert_with(|| {
            let index = trace.sources.len();
            trace.sources.push(TraceSource {
                key,
                original_id,
                source_type: String::new(),
                open_events: Vec::new(),
            });
            index
        });
        let trace_source = &mut trace.sources[source];
        if trace_source.source_type.is_empty()
            && let Some(recorded) = source_type(&raw)
        {
            recorded.clone_into(&mut trace_source.source_type);
        }
        trace.events.push(TraceEvent {
            source,
            original_index,
            time,
            phase,
            raw,
            resolved_name: None,
        });
    }
    Ok(trace)
}

pub(super) fn normalize(mut document: Value, canceled: &AtomicBool) -> Result<Value, AppError> {
    let Value::Array(events) = document["traceEvents"].take() else {
        return Err(invalid("Chromium traceEvents must be an array"));
    };
    let TraceRecords {
        events: mut records,
        mut sources,
        lookup,
    } = collect_sources(events, canceled)?;
    // Ends may omit their name. Pair in timestamp order while keeping the
    // exported array order available to the evidence viewer.
    let mut by_time = (0..records.len()).collect::<Vec<_>>();
    by_time.sort_by(|&left, &right| records[left].time.total_cmp(&records[right].time));
    for index in by_time {
        check_canceled(canceled)?;
        let record = &mut records[index];
        record.resolved_name = record.kind(&mut sources[record.source].open_events);
    }
    let mut events = Vec::new();
    for record in records {
        check_canceled(canceled)?;
        let track = &sources[record.source];
        let Some(kind) = record.resolved_name else {
            continue;
        };
        let source = json!({
            "id": record.source + 1,
            "type": source_type(&record.raw).unwrap_or(&track.source_type),
            "originalId": track.original_id,
            "scope": track.key.label()
        });
        let mut params = record.raw["args"]["params"].clone();
        match_dependency(&mut params, &track.key, &lookup);
        let phase = match record.phase {
            Phase::Begin | Phase::Complete(_) => "PHASE_BEGIN",
            Phase::End => "PHASE_END",
            Phase::Instant => "PHASE_NONE",
        };
        let mut event = json!({
            "source": source,
            "type": kind,
            "phase": phase,
            "time": record.time / 1000.0,
            "params": params,
            "_transmogOriginalIndex": record.original_index
        });
        event["_transmogOriginalEvent"] = record.raw;
        events.push(event);
        if let Phase::Complete(end) = record.phase {
            events.push(json!({
                "source": source,
                "type": kind,
                "phase": "PHASE_END",
                "time": end / 1000.0,
                "_transmogSyntheticEnd": true
            }));
        }
    }
    if events.is_empty() {
        return Err(invalid(
            "The Chromium trace contains no supported NetLog events",
        ));
    }
    // The Trace Event format fixes ts/dur in microseconds. displayTimeUnit only
    // controls the original UI and is never an offset or time conversion.
    let mut normalized = json!({
        "constants": {
            "traceEventTimestampUnit": "microseconds",
            "traceEventDisplayTimeUnit": document["displayTimeUnit"]
        },
        "fileFormat": "traceEvents",
        "userComments": document["userComments"]
    });
    normalized["events"] = Value::Array(events);
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_events_keep_source_scopes_and_convert_microsecond_phases() {
        let source = json!({
            "displayTimeUnit": "ns",
            "traceEvents": [
                {"cat":"netlog","ph":"e","name":"REQUEST_ALIVE","id2":{"local":"0x1"},"pid":1,"ts":5000},
                {"cat":"netlog","ph":"b","name":"REQUEST_ALIVE","id2":{"local":"0x1"},"pid":1,"ts":1000,"args":{"source_type":"URL_REQUEST","params":{}}},
                {"cat":"netlog","ph":"X","name":"URL_REQUEST_START_JOB","id2":{"local":"0x1"},"pid":1,"ts":2000,"dur":1000,"args":{"source_type":"URL_REQUEST","params":{"url":"https://one.invalid/"}}},
                {"cat":"netlog","ph":"n","name":"URL_REQUEST_START_JOB","id2":{"local":"0x1"},"pid":2,"ts":4000,"args":{"source_type":"URL_REQUEST","params":{"url":"https://two.invalid/"}}},
                {"cat":"netlog","scope":"separate","ph":"n","name":"URL_REQUEST_START_JOB","id2":{"local":"0x1"},"pid":1,"ts":4500,"args":{"source_type":"URL_REQUEST","params":{"url":"https://three.invalid/"}}},
                {"cat":"other,netlog","ph":"n","name":"URL_REQUEST_START_JOB","id2":{"local":"0x1"},"pid":1,"ts":4750,"args":{"source_type":"URL_REQUEST","params":{"url":"https://four.invalid/"}}},
                {"cat":"notnetlog","ph":"n","name":"URL_REQUEST_START_JOB","id":"0x1","pid":1,"ts":5000,"args":{"source_type":"URL_REQUEST","params":{"url":"https://ignore.invalid/"}}}
            ]
        });
        let normalized = normalize(source, &AtomicBool::new(false)).unwrap();
        let events = normalized["events"].as_array().unwrap();
        assert_eq!(events.len(), 7);
        assert_eq!(events[0]["source"]["type"], "URL_REQUEST");
        assert_eq!(events[0]["source"]["originalId"], "0x1");
        assert_eq!(events[0]["source"]["scope"], "netlog, PID 1");
        assert_eq!(events[1]["source"]["id"], events[0]["source"]["id"]);
        assert_eq!(events[2]["source"]["id"], events[0]["source"]["id"]);
        assert_ne!(events[4]["source"]["id"], events[0]["source"]["id"]);
        assert_ne!(events[5]["source"]["id"], events[0]["source"]["id"]);
        assert_ne!(events[6]["source"]["id"], events[0]["source"]["id"]);
        assert_eq!(events[3]["phase"], "PHASE_END");
        assert_eq!(events[3]["time"], 3.0);
        assert_eq!(events[2]["_transmogOriginalEvent"]["dur"], 1000);
        assert_eq!(events[2]["_transmogOriginalIndex"], 2);
        assert_eq!(events[0]["_transmogOriginalIndex"], 0);
        assert_eq!(events[3]["_transmogSyntheticEnd"], true);
        assert!(events[3].get("_transmogOriginalEvent").is_none());
        assert!(events[3].get("_transmogOriginalIndex").is_none());
        assert!(normalized["constants"].get("timeTickOffset").is_none());
    }

    #[test]
    fn trace_events_resolve_legacy_links_and_keep_unmatched_track_references_raw() {
        let source = json!({"traceEvents":[
            {"cat":"netlog","ph":"b","name":"REQUEST_ALIVE","id":"0x7","pid":1,"ts":10,"args":{"source_type":"URL_REQUEST"}},
            {"cat":"netlog","ph":"n","name":"URL_REQUEST_BOUND_TO_JOB","id":7,"pid":1,"ts":20,"args":{"params":{"source_dependency":{"id":5,"type":7}}}},
            {"cat":"netlog","ph":"E","id":"0x7","pid":1,"ts":30},
            {"cat":"netlog","ph":"n","name":"TCP_CONNECT","id":"0x5","pid":1,"ts":40,"args":{"source_type":"SOCKET"}},
            {"cat":"netlog","ph":"n","name":"URL_REQUEST_BOUND_TO_JOB","id2":{"local":"0x7"},"pid":2,"ts":50,"args":{"params":{"source_dependency":{"id":5,"type":7}}}},
            {"cat":"netlog","ph":"n","name":"TCP_CONNECT","id2":{"local":"0x5"},"pid":2,"ts":60,"args":{"source_type":"SOCKET"}}
        ]});
        let normalized = normalize(source, &AtomicBool::new(false)).unwrap();
        let events = normalized["events"].as_array().unwrap();
        assert_eq!(
            events[1]["params"]["source_dependency"]["id"],
            events[3]["source"]["id"]
        );
        assert_eq!(
            events[1]["_transmogOriginalEvent"]["args"]["params"]["source_dependency"]["id"],
            5
        );
        assert_eq!(events[2]["type"], "REQUEST_ALIVE");
        assert!(events[4]["params"].get("source_dependency").is_none());
    }
}
