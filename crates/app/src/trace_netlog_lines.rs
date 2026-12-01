//! Chromium's document and typed newline-delimited `NetLog` readers.
use super::{AppError, AtomicBool, Ordering, Value, invalid, unavailable};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Map;
use std::{fmt, io::Read};

fn parse_error(canceled: &AtomicBool) -> AppError {
    if canceled.load(Ordering::Acquire) {
        unavailable("Trace import canceled")
    } else {
        invalid("The trace is not valid JSON or Chromium NetLog JSONL")
    }
}

pub(super) fn read(
    reader: impl Read,
    canceled: &AtomicBool,
) -> Result<(Value, Vec<String>), AppError> {
    if canceled.load(Ordering::Acquire) {
        return Err(unavailable("Trace import canceled"));
    }
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let mut document = Document::default();
    if let Err(error) = (&mut document).deserialize(&mut deserializer) {
        if error.is_eof()
            && !canceled.load(Ordering::Acquire)
            && document.started_events
            && document
                .fields
                .get("constants")
                .is_some_and(Value::is_object)
            && !document.fields.contains_key("type")
        {
            return Ok((
                document.finish(),
                vec!["NetLog JSON ended before the document was complete. Complete preceding events were recovered; any incomplete final event was ignored.".into()],
            ));
        }
        return Err(parse_error(canceled));
    }
    let mut first = document.finish();
    let mut records = deserializer.into_iter::<Value>();
    if first["type"] != "constants" {
        if records.next().is_some() {
            return Err(parse_error(canceled));
        }
        return Ok((first, Vec::new()));
    }
    if !first["constants"].is_object() {
        return Err(invalid("NetLog JSONL constants are missing"));
    }
    let mut document = serde_json::json!({"constants":first["constants"].take(),"events":[]});
    let mut events = Vec::new();
    let mut ended = false;
    let mut polled = false;
    let mut notes = Vec::new();
    for record in records {
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Trace import canceled"));
        }
        let mut record = match record {
            Ok(record) => record,
            Err(error) if error.is_eof() && !ended => {
                notes.push("NetLog JSONL ended inside its final record. Complete preceding records were recovered; the incomplete tail was ignored.".into());
                break;
            }
            Err(_) => return Err(parse_error(canceled)),
        };
        if ended {
            return Err(invalid(
                "NetLog JSONL contains records after its end marker",
            ));
        }
        match record["type"].as_str() {
            Some("event") if !polled && record["event"].is_object() => {
                events.push(record["event"].take());
            }
            Some("polledData") if !polled && record.get("polledData").is_some() => {
                document["polledData"] = record["polledData"].take();
                polled = true;
            }
            Some("end") => ended = true,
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
    document["events"] = Value::Array(events);
    document["fileFormat"] = Value::String("jsonl".into());
    Ok((document, notes))
}

#[derive(Default)]
struct Document {
    fields: Map<String, Value>,
    events: Vec<Value>,
    started_events: bool,
}

impl Document {
    fn finish(mut self) -> Value {
        if self.started_events {
            self.fields
                .insert("events".into(), Value::Array(self.events));
        }
        Value::Object(self.fields)
    }
}

impl<'de> DeserializeSeed<'de> for &mut Document {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for &mut Document {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a NetLog object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        while let Some(key) = map.next_key::<String>()? {
            if key == "events" {
                if self.started_events {
                    return Err(serde::de::Error::duplicate_field("events"));
                }
                map.next_value_seed(Events(self))?;
            } else {
                if key == "constants" && self.fields.contains_key(&key) {
                    return Err(serde::de::Error::duplicate_field("constants"));
                }
                self.fields.insert(key, map.next_value()?);
            }
        }
        Ok(())
    }
}

// Keep only fully deserialized elements when the stream ends inside the array.
struct Events<'a>(&'a mut Document);

impl<'de> DeserializeSeed<'de> for Events<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Events<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a NetLog event array")
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut sequence: S) -> Result<(), S::Error> {
        self.0.started_events = true;
        while let Some(event) = sequence.next_element::<Value>()? {
            if !event.is_object() {
                return Err(serde::de::Error::custom("A NetLog event must be an object"));
            }
            self.0.events.push(event);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn typed_records_preserve_constants_events_polled_data_and_end() {
        let input=b"{\"type\":\"constants\",\"constants\":{\"logFormatVersion\":1}}\r\n\n{\"type\":\"event\",\"event\":{\"source\":{\"id\":12},\"type\":4}}\n{\"type\":\"polledData\",\"polledData\":{\"network\":\"placeholder\"}}\n{\"type\":\"end\"}\n";
        let (document, notes) = read(input.as_slice(), &AtomicBool::new(false)).unwrap();
        assert_eq!(notes, [] as [std::string::String; 0]);
        assert_eq!(document["constants"]["logFormatVersion"], 1);
        assert_eq!(document["events"][0]["source"]["id"], 12);
        assert_eq!(document["polledData"]["network"], "placeholder");
    }
    #[test]
    fn interrupted_tail_recovers_complete_events_but_malformed_records_are_atomic_failures() {
        let prefix = "{\"type\":\"constants\",\"constants\":{}}\n{\"type\":\"event\",\"event\":{\"type\":4}}\n";
        let (document, notes) = read(
            format!("{prefix}{{\"type\":\"event\",\"event\":").as_bytes(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(document["events"].as_array().unwrap().len(), 1);
        assert_eq!(notes.len(), 2);
        for tail in [
            "{broken}\n{\"type\":\"end\"}",
            "{\"type\":\"constants\",\"constants\":{}}",
            "{\"type\":\"end\"}\n{\"type\":\"event\",\"event\":{}}",
        ] {
            assert!(
                read(
                    format!("{prefix}{tail}").as_bytes(),
                    &AtomicBool::new(false)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn legacy_eof_recovers_complete_events_only() {
        let prefix = r#"{"constants":{},"events":[{"type":4,"params":{"value":"},["}}"#;
        for tail in ["", ",{\"type\":", "],\"polledData\":{"] {
            let (document, notes) = read(
                format!("{prefix}{tail}").as_bytes(),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(document["events"].as_array().unwrap().len(), 1);
            assert_eq!(document["events"][0]["params"]["value"], "},[");
            assert_eq!(notes.len(), 1);
        }
        for tail in [",{broken}", ",]", ",null,", ",[],", "] } {}", "] } junk"] {
            assert!(
                read(
                    format!("{prefix}{tail}").as_bytes(),
                    &AtomicBool::new(false)
                )
                .is_err()
            );
        }
        for input in [r#"{"constants":{}"#, r#"{"events":[{"type":4},"#] {
            assert!(read(input.as_bytes(), &AtomicBool::new(false)).is_err());
        }
    }
}
