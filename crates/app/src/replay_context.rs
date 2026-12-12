//! Shared immutable request and response bytes for replay evidence.
use crate::{
    AppError, BodyStore, BodyStoreConfig, ErrorCategory, body_buffer::BodyBuffer,
    body_store::SavedBodySource, composer_response::ComposerResponse, inspector,
};
use std::{
    io::{self, Read, Seek as _, Write as _},
    sync::Arc,
};
use transmog_session::SessionSnapshot;

#[derive(Debug)]
pub(crate) struct Snapshot(pub(crate) Arc<BodyBuffer>);

impl SavedBodySource for Snapshot {
    fn open(&self) -> io::Result<Box<dyn Read + Send>> {
        self.open_at(0)
    }
    fn open_at(&self, offset: u64) -> io::Result<Box<dyn Read + Send>> {
        let start = usize::try_from(offset)
            .ok()
            .filter(|&n| n <= self.0.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        Ok(Box::new(self.0.reader(start)))
    }
    fn length(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
}

fn failed() -> AppError {
    AppError::new(
        ErrorCategory::Unavailable,
        "The complete replay context could not be retained",
        false,
    )
}

pub(crate) async fn snapshot_file(
    mut input: std::fs::File,
    length: u64,
    cancel: transmog_core::intercept::ExchangeCancellation,
) -> Result<Snapshot, AppError> {
    tokio::task::spawn_blocking(move || {
        use sha2::{Digest as _, Sha256};
        let before = input.metadata().map_err(|_| failed())?;
        if before.len() != length { return Err(failed()); }
        let mut data = BodyBuffer::default();
        let mut total = 0_u64;
        let mut digest = Sha256::new();
        let mut buffer = vec![0; 65536];
        loop {
            if cancel.is_cancelled() {
                return Err(failed());
            }
            let count = input.read(&mut buffer).map_err(|_| failed())?;
            if count == 0 {
                break;
            }
            total = total.saturating_add(count as u64);
            if total > length {
                return Err(failed());
            }
            data.write_all(&buffer[..count]).map_err(|_| failed())?;
            digest.update(&buffer[..count]);
        }
        if total != length {
            return Err(failed());
        }
        input.rewind().map_err(|_| failed())?;
        let mut verified = Sha256::new();
        let mut checked = 0_u64;
        loop {
            crate::composer::check_canceled(&cancel)?;
            let count = input.read(&mut buffer).map_err(|_| failed())?;
            if count == 0 { break; }
            checked = checked.saturating_add(count as u64);
            if checked > length { return Err(failed()); }
            verified.update(&buffer[..count]);
        }
        let after = input.metadata().map_err(|_| failed())?;
        if checked != length || after.len() != length || before.modified().ok() != after.modified().ok() || digest.finalize() != verified.finalize() {
            return Err(AppError::new(ErrorCategory::Unavailable, "The request body changed while preparing this send. Choose the file again and retry", true));
        }
        Ok(Snapshot(Arc::new(data)))
    })
    .await
    .map_err(|_| failed())?
}

pub(crate) fn freeze_exchange(
    snapshot: SessionSnapshot,
    source: &BodyStore,
    origin: Option<crate::ComposerOrigin>,
    mut submitted: crate::ComposerRequest,
    redact: bool,
) -> Result<Arc<ComposerResponse>, AppError> {
    let mut config = BodyStoreConfig::product_default(std::path::PathBuf::new());
    config.use_product_preferences = false;
    let store = BodyStore::new(config).map_err(|_| failed())?;
    source.flush().map_err(|_| failed())?;
    for metadata in source.metadata(snapshot.exchange_id) {
        let boundary = inspector::parse_boundary(metadata.boundary)?;
        let mut lease = source
            .open_context(snapshot.exchange_id, boundary, false)
            .map_err(|_| failed())?;
        let mut data = BodyBuffer::default();
        let copied = io::copy(&mut lease.by_ref().take(metadata.retained_bytes), &mut data)
            .map_err(|_| failed())?;
        if copied != metadata.retained_bytes {
            return Err(failed());
        }
        let headers = snapshot
            .request_heads
            .iter()
            .find(|head| head.boundary == boundary)
            .map(|head| &head.head.headers)
            .or_else(|| {
                snapshot
                    .response_heads
                    .iter()
                    .find(|head| head.boundary == boundary)
                    .map(|head| &head.head.headers)
            })
            .ok_or_else(failed)?;
        let response = snapshot
            .response_heads
            .iter()
            .find(|head| head.boundary == boundary)
            .map(|head| head.head.clone());
        store.register_frozen(
            &metadata,
            headers,
            response,
            Arc::new(Snapshot(Arc::new(data))),
        );
    }
    submitted.acknowledge_non_idempotent = false;
    submitted.acknowledge_credentials = false;
    if submitted.body_source.is_some() {
        submitted.body_source = Some(crate::ComposerBodySource::Captured {
            entry_id: format!("{:032x}", snapshot.exchange_id.0),
        });
    }
    if redact {
        submitted.headers.retain(|field| {
            ![
                "authorization",
                "proxy-authorization",
                "cookie",
                "set-cookie",
            ]
            .iter()
            .any(|name| field.name.eq_ignore_ascii_case(name))
        });
    }
    Ok(ComposerResponse::from_snapshot(
        snapshot, store, origin, submitted,
    ))
}
