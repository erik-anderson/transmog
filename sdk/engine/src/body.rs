//! Owned typed body results. No body JSON or base64 crosses the native boundary.
use super::{ApplicationHandle, MAX_INPUT_BYTES, contain, error, state};
use transmog_app::{AppError, BodyBytePage, BodyRangeRequest, ErrorCategory};

/// Owns one shared Application byte page or its original structured error.
pub struct BodyPageHandle {
    pub value: Result<BodyBytePage, AppError>,
}

/// Reads a bounded body page with numeric offsets and the existing validation.
///
/// # Safety
/// The application and both UTF-8 input slices must remain live for the call.
pub unsafe fn read_body_range(
    handle: *const ApplicationHandle,
    session: &[u8],
    boundary: &[u8],
    offset: u64,
    max_bytes: usize,
) -> *mut BodyPageHandle {
    let value = contain(|| {
        let state = unsafe { state(handle) }?;
        if session.len().saturating_add(boundary.len()) > MAX_INPUT_BYTES {
            return Err(error(
                ErrorCategory::Limit,
                "SDK input exceeds 262144 bytes",
            ));
        }
        // Crubit represents missing C inputs as empty slices. Reject them
        // before the application checks whether body retention is enabled.
        if session.is_empty() || boundary.is_empty() {
            return Err(error(
                ErrorCategory::InvalidInput,
                "body reads require a session ID and boundary",
            ));
        }
        let session = std::str::from_utf8(session)
            .map_err(|_| error(ErrorCategory::InvalidInput, "session ID must be UTF-8"))?;
        let boundary = std::str::from_utf8(boundary)
            .map_err(|_| error(ErrorCategory::InvalidInput, "body boundary must be UTF-8"))?;
        // BodyRangeRequest retains its desktop input schema and error behavior.
        // Only that small input adapter formats text; no JSON is produced here.
        state
            .runtime
            .block_on(state.application.read_body_range(BodyRangeRequest {
                session_id: session.into(),
                boundary: boundary.into(),
                offset: offset.to_string(),
                max_bytes: Some(max_bytes),
            }))
    });
    Box::into_raw(Box::new(BodyPageHandle { value }))
}

/// Reports operation success; null is an empty/failed owner.
///
/// # Safety
/// A non-null owner must remain live for this call.
pub unsafe fn body_page_succeeded(handle: *const BodyPageHandle) -> i32 {
    unsafe { handle.as_ref() }
        .is_some_and(|page| page.value.is_ok())
        .into()
}

/// Releases one owner exactly once; null is accepted.
///
/// # Safety
/// A non-null owner must be exclusive, with no borrowed views still in use.
pub unsafe fn body_page_release(handle: *mut BodyPageHandle) {
    if !handle.is_null() {
        drop(unsafe { Box::from_raw(handle) });
    }
}
