//! CLI circular observer: newest exchange groups, no implicit memory-mode journal.
use std::{
    collections::HashMap,
    io,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use transmog_capture::{
    CaptureBodyRetention, CaptureEncoding, CaptureLimits, CapturePolicy, CaptureRecordKind,
    CircularCapture, loss_record,
};
use transmog_core::observe::{
    BodyObservation, BoxObserverFuture, ObservationInterest, Observer, ObserverConfig,
    ObserverDeliveryPolicy, ObserverEvent,
};

pub(crate) struct CircularObserver {
    state: Arc<Mutex<State>>,
    policy: Arc<CapturePolicy>,
    redact: bool,
    _directory: Option<tempfile::TempDir>,
}
struct State {
    ring: CircularCapture,
    retention: CaptureBodyRetention,
    sequences: HashMap<u128, u64>,
    failure: Option<String>,
    published: bool,
}
impl State {
    // A marker, metadata or a gap can evict exchanges just like traffic can.
    fn append(
        &mut self,
        record: &transmog_capture::CaptureRecord,
    ) -> Result<(), transmog_capture::CaptureError> {
        self.ring.append_with_evictions(record, |id| {
            self.sequences.remove(&id);
            self.retention.remove_exchange(id);
        })
    }

    fn update(
        &mut self,
        apply: impl FnOnce(&mut Self) -> Result<(), transmog_capture::CaptureError>,
    ) -> Result<(), transmog_capture::CaptureError> {
        if self.failure.is_some() || self.published {
            return Err(transmog_capture::CaptureError::AlreadySealed);
        }
        let result = apply(self);
        if let Err(error) = &result {
            self.failure = Some(error.to_string());
        }
        result
    }
}
impl CircularObserver {
    pub(crate) fn new(
        value: &str,
        root: PathBuf,
        encoding: CaptureEncoding,
        policy: CapturePolicy,
        redact: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut system = sysinfo::System::new();
        system.refresh_memory();
        let half = if system.total_memory() > 1 {
            system.total_memory() / 2
        } else {
            1_073_741_824
        };
        let maximum = if value == "unlimited" {
            None
        } else if value == "auto" {
            Some(half)
        } else {
            Some(parse_size(value)?)
        };
        let disk = maximum.is_none_or(|bytes| bytes > half);
        let directory = if disk {
            std::fs::create_dir_all(&root)?;
            Some(tempfile::tempdir_in(root)?)
        } else {
            None
        };
        println!(
            "Circular capture: {} · {}. Only newest retained exchanges are saved when stopped.",
            maximum.map_or_else(
                || "no maximum".into(),
                |bytes| format!("{bytes} bytes maximum")
            ),
            if disk {
                "disk storage"
            } else {
                "memory storage; an interrupted process loses its unsaved buffer"
            }
        );
        let ring = CircularCapture::new(
            maximum,
            directory.as_ref().map(|dir| dir.path().into()),
            encoding,
            CaptureLimits::default(),
        )?;
        Ok(Self {
            state: Arc::new(Mutex::new(State {
                ring,
                retention: CaptureBodyRetention::default(),
                sequences: HashMap::new(),
                failure: None,
                published: false,
            })),
            policy: Arc::new(policy),
            redact,
            _directory: directory,
        })
    }
    pub(crate) fn metadata(
        &self,
        metadata: serde_json::Value,
    ) -> Result<(), transmog_capture::CaptureError> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update(|state| {
                state.append(&transmog_capture::CaptureRecord {
                    exchange_id: 0,
                    sequence: 0,
                    kind: CaptureRecordKind::Unknown {
                        kind: "trace-metadata".into(),
                        payload: metadata,
                    },
                })
            })
    }
    pub(crate) async fn mark(
        &self,
        marker: &transmog_capture::support::IncidentMarker,
    ) -> io::Result<()> {
        let record = marker.record()?;
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || {
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .update(|state| state.append(&record))
                .map_err(io::Error::other)
        })
        .await
        .map_err(io::Error::other)?
    }
    pub(crate) fn published(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .published
    }
    pub(crate) fn evicted(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ring
            .evicted_exchanges()
    }
    pub(crate) fn config(&self) -> ObserverConfig {
        ObserverConfig {
            interest: ObservationInterest {
                lifecycle: true,
                sensitive_headers: !self.redact,
                request_body: BodyObservation::Full,
                response_body: BodyObservation::Full,
            },
            queue_capacity: NonZeroUsize::new(2048).unwrap_or(NonZeroUsize::MIN),
            delivery: ObserverDeliveryPolicy::WaitForCapacity,
            callback_timeout: None,
        }
    }
    pub(crate) fn check(&self) -> io::Result<()> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .failure
            .as_ref()
            .map_or(Ok(()), |message| Err(io::Error::other(message.clone())))
    }
    pub(crate) fn save(&self, mut output: crate::output::PendingOutput) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = state.ring.write(output.file()).map_err(io::Error::other);
        match result {
            Ok(bytes) => match output.publish() {
                Ok(()) => {
                    state.published = true;
                    println!(
                        "Circular trace saved: {bytes} bytes; {} older exchanges evicted.",
                        state.ring.evicted_exchanges()
                    );
                    Ok(())
                }
                Err(error) => {
                    let path = crate::output::preserve(error.file);
                    Err(io::Error::other(format!(
                        "Cannot save to the requested destination: {}. The complete circular trace is preserved at {}. Use capture inspect --input FILE to review it",
                        error.error,
                        path.display()
                    )))
                }
            },
            Err(error) => {
                let path = output.preserve();
                Err(io::Error::other(format!(
                    "Circular trace write failed: {error}. Available native evidence is preserved at {}. Use capture inspect --input FILE to check its recoverable prefix",
                    path.display()
                )))
            }
        }
    }
}
impl Observer for CircularObserver {
    fn on_event(&self, event: ObserverEvent) -> BoxObserverFuture<'_> {
        let state = self.state.clone();
        let policy = self.policy.clone();
        Box::pin(async move {
            let worker = state.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut state = worker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let _ = state.update(|state| {
                    let id = event.exchange_id.0;
                    let starting = matches!(
                        event.kind,
                        transmog_core::observe::ObserverEventKind::ExchangeStarted { .. }
                    );
                    if !starting && !state.ring.retains_exchange(id) {
                        return Ok(());
                    }
                    let previous = state.sequences.get(&id).copied().unwrap_or(0);
                    if event.sequence <= previous {
                        return Err(transmog_capture::CaptureError::MalformedRecord(
                            "Observer sequence moved backward",
                        ));
                    }
                    if event.sequence > previous.saturating_add(1) {
                        let mut loss = loss_record(
                            id,
                            previous + 1,
                            event.sequence - previous - 1,
                            "observer-delivery-gap",
                        );
                        state.retention.apply(&mut loss, &policy);
                        state.append(&loss)?;
                        if !starting && !state.ring.retains_exchange(id) {
                            return Ok(());
                        }
                    }
                    for record in state.retention.records_from_observer(&event, &policy) {
                        state.append(&record)?;
                        if !state.ring.retains_exchange(id) {
                            return Ok(());
                        }
                    }
                    state.sequences.insert(id, event.sequence);
                    Ok(())
                });
            })
            .await;
            if result.is_err() {
                state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .failure
                    .get_or_insert_with(|| "Circular capture worker failed".to_owned());
            }
            Ok(())
        })
    }
}
pub(crate) fn parse_size(value: &str) -> io::Result<u64> {
    let split = value
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(value.len());
    let amount = value[..split].parse::<u64>().map_err(|_| {
        crate::invalid_input("Circular buffer size must be a positive byte count or auto/unlimited")
    })?;
    let unit = match value[split..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "mib" => 1_048_576,
        "gib" => 1_073_741_824,
        _ => {
            return Err(crate::invalid_input(
                "Use bytes, MB, GB, MiB or GiB for circular buffer size",
            ));
        }
    };
    amount
        .checked_mul(unit)
        .filter(|bytes| *bytes >= 1_048_576)
        .ok_or_else(|| {
            crate::invalid_input(
                "Circular buffer must be at least 1 MiB and fit a 64-bit byte count",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use transmog_capture::support::{IncidentMarker, MarkerOrigin, new_id};

    fn marker() -> IncidentMarker {
        IncidentMarker::new(
            new_id().unwrap(),
            Some(0),
            MarkerOrigin::Cli,
            "later".into(),
        )
        .unwrap()
    }

    fn started() -> transmog_capture::CaptureRecord {
        transmog_capture::CaptureRecord {
            exchange_id: 1,
            sequence: 1,
            kind: CaptureRecordKind::ExchangeStarted {
                client_addr: "127.0.0.1:1".into(),
                client_identity: transmog_core::ClientIdentity::LocalUnknown,
                listener_addr: "127.0.0.1:2".into(),
                authority: "example.test".into(),
                started_unix_nanos: 1,
            },
        }
    }

    #[tokio::test]
    async fn gap_that_evicts_its_own_exchange_cannot_restore_stale_accounting() {
        let root = tempfile::tempdir().unwrap();
        let observer = CircularObserver::new(
            "auto",
            root.path().into(),
            CaptureEncoding::default(),
            CapturePolicy::default(),
            true,
        )
        .unwrap();
        {
            let mut state = observer.state.lock().unwrap();
            state.ring.append(&started()).unwrap();
            state.ring = CircularCapture::new(
                Some(state.ring.retained_bytes()),
                None,
                CaptureEncoding::default(),
                CaptureLimits::default(),
            )
            .unwrap();
            state.append(&started()).unwrap();
            state.sequences.insert(1, 1);
        }
        observer
            .on_event(ObserverEvent {
                exchange_id: transmog_core::intercept::ExchangeId(1),
                sequence: 3,
                kind: transmog_core::observe::ObserverEventKind::StreamMessage(
                    transmog_core::stream::StreamMessage::new(
                        "server",
                        "text",
                        b"later".to_vec().into(),
                    ),
                ),
            })
            .await
            .unwrap();
        observer.check().unwrap();
        let state = observer.state.lock().unwrap();
        assert_eq!(state.ring.evicted_exchanges(), 1);
        assert!(!state.sequences.contains_key(&1));
    }

    #[tokio::test]
    async fn marker_eviction_releases_sequence_accounting() {
        let directory = tempfile::tempdir().unwrap();
        let observer = CircularObserver::new(
            "auto",
            directory.path().join("cache"),
            CaptureEncoding::default(),
            CapturePolicy::default(),
            true,
        )
        .unwrap();
        let marker = marker();
        {
            let mut state = observer.state.lock().unwrap();
            state.ring.append(&started()).unwrap();
            state.ring.append(&marker.record().unwrap()).unwrap();
            let capacity = state.ring.retained_bytes() - 1;
            state.ring = CircularCapture::new(
                Some(capacity),
                None,
                CaptureEncoding::default(),
                CaptureLimits::default(),
            )
            .unwrap();
            state.ring.append(&started()).unwrap();
            assert!(state.ring.retains_exchange(1));
            state.sequences.insert(1, 1);
        }
        observer.mark(&marker).await.unwrap();
        let state = observer.state.lock().unwrap();
        assert!(!state.ring.retains_exchange(1));
        assert!(state.sequences.is_empty());
    }

    #[test]
    fn failed_circular_publish_keeps_encrypted_evidence_and_existing_destination() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("trace.tmcap");
        let output = crate::output::PendingOutput::new(&path).unwrap();
        let password = transmog_capture::CapturePassword::new("fixture-password".into());
        let observer = CircularObserver::new(
            "auto",
            directory.path().join("cache"),
            CaptureEncoding {
                password: Some(password.clone()),
            },
            CapturePolicy::default(),
            true,
        )
        .unwrap();
        observer
            .metadata(serde_json::json!({"fixture": "saved evidence"}))
            .unwrap();
        std::fs::write(&path, b"existing destination").unwrap();
        let error = observer.save(output).unwrap_err().to_string();
        assert!(error.contains("preserved at"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"existing destination");
        let recovery = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|entry| {
                entry
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".transmog-")
            })
            .unwrap();
        let bytes = std::fs::read(recovery).unwrap();
        assert!(
            transmog_capture::recover(
                std::io::Cursor::new(bytes.as_slice()),
                CaptureLimits::default()
            )
            .is_err()
        );
        let capture = transmog_capture::recover_with_password(
            std::io::Cursor::new(bytes.as_slice()),
            CaptureLimits::default(),
            Some(&password),
        )
        .unwrap();
        assert!(capture.sealed);
        assert!(capture.records.iter().any(|record| matches!(&record.kind,
            CaptureRecordKind::Unknown { payload, .. } if payload["fixture"] == "saved evidence")));
    }

    #[tokio::test]
    async fn observer_failure_stops_new_events_but_allows_saving_the_available_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("prefix.tmcap");
        let output = crate::output::PendingOutput::new(&path).unwrap();
        let observer = CircularObserver::new(
            "auto",
            directory.path().join("cache"),
            CaptureEncoding::default(),
            CapturePolicy::default(),
            true,
        )
        .unwrap();
        observer
            .metadata(serde_json::json!({"fixture": true}))
            .unwrap();
        {
            let mut state = observer.state.lock().unwrap();
            state.ring.append(&started()).unwrap();
            state.failure = Some("fixture worker failure".into());
        }
        assert!(observer.mark(&marker()).await.is_err());
        assert!(observer.metadata(serde_json::json!({})).is_err());
        observer
            .on_event(ObserverEvent {
                exchange_id: transmog_core::intercept::ExchangeId(1),
                sequence: 2,
                kind: transmog_core::observe::ObserverEventKind::StreamMessage(
                    transmog_core::stream::StreamMessage::new(
                        "server",
                        "text",
                        b"later".to_vec().into(),
                    ),
                ),
            })
            .await
            .unwrap();
        assert_eq!(
            observer.state.lock().unwrap().failure.as_deref(),
            Some("fixture worker failure")
        );
        assert!(observer.check().is_err());
        observer.save(output).unwrap();
        let saved =
            transmog_capture::recover(std::fs::File::open(path).unwrap(), CaptureLimits::default())
                .unwrap();
        assert!(saved.sealed);
        assert!(
            !saved
                .records
                .iter()
                .any(|record| matches!(record.kind, CaptureRecordKind::StreamMessage(_)))
        );
    }
}
