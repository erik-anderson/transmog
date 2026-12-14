//! Persistent SSE IDs are shared within bounded runs of definitions.
use crate::{CaptureError, FrameCodec, StoredRecord};
use std::{collections::HashMap, sync::Arc};

// These are wire rules. Charge the UTF-8 length and a fixed allowance for
// each definition so even tiny IDs cannot accumulate indefinitely. An ID
// larger than the budget can still be shared until the next definition.
const ID_BUDGET: usize = 8 * 1024 * 1024;
const DEFINITION_COST: usize = 64;

#[derive(Default)]
struct Definitions<K, V> {
    entries: HashMap<K, V>,
    charge: usize,
}

impl<K: Eq + std::hash::Hash, V> Definitions<K, V> {
    fn define(&mut self, key: K, value: V, bytes: usize) {
        let cost = bytes.saturating_add(DEFINITION_COST);
        if self.charge.saturating_add(cost) > ID_BUDGET {
            self.entries.clear();
            self.charge = 0;
        }
        self.charge = self.charge.saturating_add(cost);
        self.entries.insert(key, value);
    }
}

#[derive(Default)]
pub(crate) struct WriterIds {
    values: Definitions<Arc<str>, u64>,
    last: Option<(Arc<str>, u64)>,
}
impl WriterIds {
    pub(crate) fn store(&mut self, value: &Arc<str>, index: u64) -> (u64, bool) {
        // The SSE parser shares its persistent ID. Avoid hashing a potentially
        // large unchanged value on every heartbeat.
        if let Some((last, reference)) = &self.last
            && Arc::ptr_eq(last, value)
        {
            return (*reference, false);
        }
        let reference = if let Some(&reference) = self.values.entries.get(value) {
            reference
        } else {
            self.values.define(value.clone(), index, value.len());
            index
        };
        self.last = Some((value.clone(), reference));
        (reference, reference == index)
    }
}

#[derive(Default)]
pub(crate) struct ReaderIds(Definitions<u64, Arc<str>>);
impl ReaderIds {
    pub(crate) fn prepare(
        &mut self,
        stored: &StoredRecord,
        index: u64,
        codec: &mut FrameCodec,
    ) -> Result<(), CaptureError> {
        codec.stream_id = None;
        let Some(reference) = stored.stream_id else {
            return Ok(());
        };
        if stored.kind != "stream-message" || !stored.payload.is_object() || reference > index {
            return Err(CaptureError::MalformedRecord("invalid stream ID reference"));
        }
        let value = if reference == index {
            let value: Arc<str> = stored.payload["eventId"]
                .as_str()
                .ok_or(CaptureError::MalformedRecord(
                    "missing stream ID definition",
                ))?
                .into();
            self.0.define(index, value.clone(), value.len());
            value
        } else {
            if !stored.payload["eventId"].is_null() {
                return Err(CaptureError::MalformedRecord(
                    "conflicting stream ID definition",
                ));
            }
            self.0
                .entries
                .get(&reference)
                .cloned()
                .ok_or(CaptureError::MalformedRecord("missing stream ID reference"))?
        };
        // Pin only this value for random payload reads, never the whole dictionary.
        codec.stream_id = Some((reference, value));
        Ok(())
    }
}

pub(crate) fn resolve(
    stored: &mut StoredRecord,
    codec: &FrameCodec,
) -> Result<Option<Arc<str>>, CaptureError> {
    let Some(reference) = stored.stream_id.take() else {
        return Ok(None);
    };
    let Some((pinned, value)) = &codec.stream_id else {
        return Err(CaptureError::MalformedRecord("missing pinned stream ID"));
    };
    if stored.kind != "stream-message" || !stored.payload.is_object() || *pinned != reference {
        return Err(CaptureError::MalformedRecord(
            "mismatched stream ID reference",
        ));
    }
    if let Some(inline) = stored
        .payload
        .get("eventId")
        .filter(|value| !value.is_null())
        && inline.as_str() != Some(value.as_ref())
    {
        return Err(CaptureError::MalformedRecord(
            "mismatched stream ID definition",
        ));
    }
    // Do not deserialize another allocation of the defining message's ID.
    stored.payload["eventId"] = serde_json::Value::Null;
    Ok(Some(value.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CaptureEncoding, CaptureRecord, CaptureRecordKind, store};
    use transmog_core::stream::StreamMessage;

    #[test]
    fn unique_ids_release_old_definitions_without_invalidating_pinned_frames() {
        let (mut codec, _) =
            FrameCodec::create(&mut Vec::new(), &CaptureEncoding::default()).unwrap();
        let mut writer = WriterIds::default();
        let mut reader = ReaderIds::default();
        let mut stored = store(&CaptureRecord {
            sequence: 1,
            exchange_id: 1,
            kind: CaptureRecordKind::StreamMessage(StreamMessage::new(
                "server",
                "event",
                Vec::new().into(),
            )),
        })
        .unwrap();
        let first: Arc<str> = "first".into();
        let mut pinned = None;
        for index in 0..=8 {
            let id: Arc<str> = if index == 0 {
                first.clone()
            } else {
                index.to_string().repeat(1024 * 1024).into()
            };
            assert_eq!(writer.store(&id, index), (index, true));
            stored.stream_id = Some(index);
            stored.payload["eventId"] = id.as_ref().into();
            reader.prepare(&stored, index, &mut codec).unwrap();
            if index == 0 {
                pinned = Some(codec.clone());
            }
        }
        stored.stream_id = Some(0);
        stored.payload["eventId"] = serde_json::Value::Null;
        assert!(reader.prepare(&stored, 9, &mut codec).is_err());
        assert_eq!(
            resolve(&mut stored, &pinned.unwrap()).unwrap().as_ref(),
            Some(&first)
        );
        assert_eq!(Arc::strong_count(&first), 1);
        assert_eq!(writer.store(&first, 9), (9, true));
        assert_eq!(writer.store(&first, 10), (9, false));
    }

    #[test]
    fn definitions_references_resets_and_invalid_links() {
        let (mut codec, _) =
            FrameCodec::create(&mut Vec::new(), &CaptureEncoding::default()).unwrap();
        let mut ids = ReaderIds::default();
        let mut message = StreamMessage::new("server", "event", Vec::new().into());
        message.event_id = Some("persistent".into());
        let mut stored = store(&CaptureRecord {
            sequence: 1,
            exchange_id: 1,
            kind: CaptureRecordKind::StreamMessage(message),
        })
        .unwrap();
        stored.stream_id = Some(2);
        assert!(ids.prepare(&stored, 1, &mut codec).is_err());
        ids.prepare(&stored, 2, &mut codec).unwrap();
        let first = codec.stream_id.as_ref().unwrap().1.clone();
        assert!(ids.prepare(&stored, 3, &mut codec).is_err()); // References cannot redefine a value.
        stored.payload["eventId"] = serde_json::Value::Null;
        ids.prepare(&stored, 3, &mut codec).unwrap();
        let mut wrong = codec.clone();
        wrong.stream_id = Some((9, "other".into()));
        assert!(resolve(&mut stored.clone(), &wrong).is_err());
        let (record, _) = stored
            .clone()
            .load_container_metadata(&codec, crate::CaptureLimits::default())
            .unwrap();
        let CaptureRecordKind::StreamMessage(message) = record.kind else {
            panic!("message")
        };
        assert!(Arc::ptr_eq(&first, message.event_id.as_ref().unwrap()));
        stored.stream_id = Some(1);
        assert!(ids.prepare(&stored, 4, &mut codec).is_err());
        stored.stream_id = Some(4);
        assert!(ids.prepare(&stored, 4, &mut codec).is_err()); // A definition must contain a string.
        stored.payload["eventId"] = "".into();
        ids.prepare(&stored, 4, &mut codec).unwrap(); // An empty ID is a real reset, not absence.
        assert_eq!(codec.stream_id.as_ref().unwrap().1.as_ref(), "");
        let mut scalar = stored.clone();
        scalar.payload = "invalid".into();
        assert!(ids.prepare(&scalar, 5, &mut codec).is_err());
        assert!(resolve(&mut scalar, &codec).is_err());
        stored.kind = "completed".into();
        assert!(ids.prepare(&stored, 5, &mut codec).is_err());
    }
}
