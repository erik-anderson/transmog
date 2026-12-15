//! Private Crubit bindings for application handles and borrowed views. All domain behavior lives in transmog-app.
#![deny(unsafe_op_in_unsafe_fn)]
use transmog_sdk_engine as engine;

/// Creates an owned application handle.
pub fn application_create() -> *mut u8 {
    engine::application_create().cast()
}

/// Creates an application with the existing product body store.
pub fn application_create_with_body_store(path: &[u8]) -> *mut u8 {
    engine::application_create_with_body_store(path).cast()
}

macro_rules! handle_call {
    ($name:ident, $result:ty) => {
        /// Projects the corresponding engine ownership adapter.
        ///
        /// # Safety
        /// The handle must be live and not concurrently released; release consumes it.
        pub unsafe fn $name(handle: *mut u8) -> $result {
            unsafe { engine::$name(handle.cast()) }
        }
    };
}
handle_call!(application_valid, i32);
handle_call!(application_release, ());
handle_call!(release, ());
handle_call!(succeeded, i32);
handle_call!(session_updates_valid, i32);
handle_call!(session_updates_release, ());
handle_call!(body_page_succeeded, i32);
handle_call!(body_page_release, ());

macro_rules! operation {
    ($name:ident) => {
        /// Executes the matching application operation.
        ///
        /// # Safety
        /// The application must be live throughout the call, without concurrent release.
        pub unsafe fn $name(handle: *mut u8) -> *mut u8 {
            unsafe { engine::$name(handle.cast()).cast() }
        }
    };
}
operation!(status);
operation!(product_state);
operation!(stop_proxy);
operation!(shutdown);
operation!(session_updates_status);

macro_rules! input_operation {
    ($name:ident) => {
        /// Executes the matching application operation using its existing schema.
        ///
        /// # Safety
        /// The application must remain live throughout the call.
        pub unsafe fn $name(handle: *mut u8, input: &[u8]) -> *mut u8 {
            unsafe { engine::$name(handle.cast(), input).cast() }
        }
    };
}
input_operation!(session_detail);
input_operation!(release_traffic_view);

macro_rules! typed_operation {
    ($name:ident) => {
        /// Converts the generated view to the canonical Rust model before invoking Application.
        ///
        /// # Safety
        /// The application and the complete aligned input view must remain live/readable.
        pub unsafe fn $name(handle: *mut u8, input: *const u8) -> *mut u8 {
            unsafe { engine::$name(handle.cast(), input).cast() }
        }
    };
}
typed_operation!(save_product_state);
typed_operation!(start_proxy);
typed_operation!(query_sessions);
typed_operation!(query_traffic_view);

/// Constructs the existing Rust startup defaults.
pub fn default_proxy_start_request() -> *mut u8 {
    engine::default_proxy_start_request().cast()
}
/// Constructs the existing Rust query defaults.
pub fn default_session_query_input() -> *mut u8 {
    engine::default_session_query_input().cast()
}
/// Private generated-layout verification before exposing model views.
pub fn model_layout(index: usize) -> usize {
    engine::model_layout(index)
}
/// Borrows a model view of the requested kind, or null when the kind differs.
///
/// # Safety
/// The result owner must remain live during this call and all use of the view.
pub unsafe fn result_model(handle: *mut u8, kind: u32) -> *const u8 {
    unsafe { engine::result_model(handle.cast(), kind) }
}

/// Reads an owned typed page from the shared Application operation.
///
/// # Safety
/// Application and UTF-8 session/boundary inputs must remain live for this call.
pub unsafe fn read_body_range(
    handle: *mut u8,
    session: &[u8],
    boundary: &[u8],
    offset: u64,
    max_bytes: usize,
) -> *mut u8 {
    unsafe { engine::read_body_range(handle.cast(), session, boundary, offset, max_bytes).cast() }
}

/// A zero-copy snapshot. Crubit verifies the Rust and C++ layouts of these fields.
#[repr(C)]
#[derive(Default)]
pub struct BodyView<'a> {
    pub bytes: &'a [u8],
    pub offset: u64,
    pub total_bytes: u64,
    pub read_limit: usize,
    pub length_known: bool,
    pub exchange_id: &'a [u8],
    pub boundary: &'a [u8],
    pub observed_bytes: u64,
    pub wire_body_bytes: Option<u64>,
    pub retained_bytes: u64,
    pub availability: u32,
    pub media_type: Option<&'a [u8]>,
    pub charset: Option<&'a [u8]>,
    pub content_coding_count: usize,
    pub sha256: Option<&'a [u8]>,
    pub reason: Option<&'a [u8]>,
}

#[repr(C)]
#[derive(Default)]
pub struct BodyError<'a> {
    pub category: u32,
    pub message: &'a [u8],
    pub retryable: bool,
}

/// # Safety
/// A non-null body page must remain live throughout the use of the returned view.
pub unsafe fn body_page_view<'a>(handle: *mut u8) -> BodyView<'a> {
    let owner = unsafe { handle.cast::<engine::BodyPageHandle>().as_ref() };
    let Some(page) = owner.and_then(|owner| owner.value.as_ref().ok()) else {
        return BodyView::default();
    };
    let meta = &page.metadata;
    BodyView {
        bytes: &page.bytes,
        offset: page.offset,
        total_bytes: page.total_bytes,
        read_limit: page.read_limit,
        length_known: meta.length_known,
        exchange_id: meta.exchange_id.as_bytes(),
        boundary: meta.boundary.as_bytes(),
        observed_bytes: meta.observed_bytes,
        wire_body_bytes: meta.wire_body_bytes,
        retained_bytes: meta.retained_bytes,
        availability: engine::body_availability_number(&meta.availability),
        media_type: meta.media_type.as_deref().map(str::as_bytes),
        charset: meta.charset.as_deref().map(str::as_bytes),
        content_coding_count: meta.content_codings.len(),
        sha256: meta.sha256.as_deref().map(str::as_bytes),
        reason: meta.reason.as_deref().map(str::as_bytes),
    }
}

/// # Safety
/// A non-null body page must remain live throughout the use of the error message.
pub unsafe fn body_page_error<'a>(handle: *mut u8) -> BodyError<'a> {
    let owner = unsafe { handle.cast::<engine::BodyPageHandle>().as_ref() };
    let Some(error) = owner.and_then(|owner| owner.value.as_ref().err()) else {
        return BodyError::default();
    };
    BodyError {
        category: engine::error_category_number(&error.category),
        message: error.message.as_bytes(),
        retryable: error.retryable,
    }
}

/// # Safety
/// A non-null body page must remain live throughout the use of the returned bytes.
pub unsafe fn body_page_coding<'a>(handle: *mut u8, index: usize) -> &'a [u8] {
    unsafe { handle.cast::<engine::BodyPageHandle>().as_ref() }
        .and_then(|owner| owner.value.as_ref().ok())
        .and_then(|page| page.metadata.content_codings.get(index))
        .map_or(&[], String::as_bytes)
}

/// Reads the shared traffic view's bounded row window.
///
/// # Safety
/// The application and readable ID bytes must remain live throughout the call.
pub unsafe fn traffic_view_rows(
    handle: *mut u8,
    input: &[u8],
    offset: usize,
    limit: usize,
) -> *mut u8 {
    unsafe { engine::traffic_view_rows(handle.cast(), input, offset, limit).cast() }
}

/// Creates a callback subscription; addresses stay private to the native adapter.
///
/// # Safety
/// The application must be live, and callback/context must satisfy the engine contract.
pub unsafe fn subscribe_session_updates(
    handle: *mut u8,
    callback: usize,
    context: usize,
) -> *mut u8 {
    unsafe { engine::subscribe_session_updates(handle.cast(), callback, context).cast() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::BodyPageHandle;
    use transmog_app::{
        AppError, BodyAvailability, BodyBytePage, ErrorCategory, StoredBodyMetadata,
    };

    #[test]
    fn borrowed_view_preserves_exact_bytes_metadata_and_structured_errors() {
        let length = (1_u64 << 53) + 19;
        let metadata = StoredBodyMetadata {
            length_known: false,
            exchange_id: "session".into(),
            boundary: "client-response",
            observed_bytes: length + 1,
            wire_body_bytes: None,
            retained_bytes: length,
            availability: BodyAvailability::Capturing,
            media_type: Some("application/octet-stream".into()),
            charset: Some(String::new()),
            content_codings: vec!["gzip".into(), "br".into()],
            sha256: None,
            reason: Some("reason".into()),
        };
        let handle = Box::into_raw(Box::new(BodyPageHandle {
            value: Ok(BodyBytePage {
                metadata,
                total_bytes: length,
                offset: length - 3,
                bytes: vec![0, 255, 1],
                read_limit: 65536,
            }),
        }))
        .cast();
        unsafe {
            assert_eq!(body_page_succeeded(handle), 1);
            let page = body_page_view(handle);
            assert_eq!(page.bytes, &[0, 255, 1]);
            assert_eq!(page.offset, length - 3);
            assert_eq!(page.total_bytes, length);
            assert_eq!(page.read_limit, 65536);
            assert_eq!(page.availability, 1);
            assert!(!page.length_known);
            assert_eq!(page.observed_bytes, length + 1);
            assert_eq!(page.retained_bytes, length);
            assert_eq!(page.wire_body_bytes, None);
            assert_eq!(page.exchange_id, b"session");
            assert_eq!(page.boundary, b"client-response");
            assert_eq!(
                page.media_type,
                Some(b"application/octet-stream".as_slice())
            );
            assert_eq!(page.charset, Some(b"".as_slice()));
            assert_eq!(page.sha256, None);
            assert_eq!(page.reason, Some(b"reason".as_slice()));
            assert_eq!(page.content_coding_count, 2);
            assert_eq!(body_page_coding(handle, 0), b"gzip");
            assert_eq!(body_page_coding(handle, 1), b"br");
            assert!(body_page_coding(handle, 2).is_empty());
            assert_eq!(body_page_error(handle).category, 0);
            body_page_release(handle);
        }
        for (category, number) in [
            (ErrorCategory::PasswordRequired, 1),
            (ErrorCategory::InvalidPassword, 2),
            (ErrorCategory::InvalidInput, 3),
            (ErrorCategory::Unsupported, 4),
            (ErrorCategory::Canceled, 5),
            (ErrorCategory::Conflict, 6),
            (ErrorCategory::Limit, 7),
            (ErrorCategory::Unavailable, 8),
            (ErrorCategory::Retryable, 9),
            (ErrorCategory::Internal, 10),
        ] {
            let handle = Box::into_raw(Box::new(BodyPageHandle {
                value: Err(AppError {
                    exception: None,
                    logs: Vec::new(),
                    category,
                    message: "original message".into(),
                    retryable: true,
                }),
            }))
            .cast();
            unsafe {
                assert_eq!(body_page_succeeded(handle), 0);
                let error = body_page_error(handle);
                assert_eq!(error.category, number);
                assert!(error.retryable);
                assert_eq!(error.message, b"original message");
                assert!(body_page_view(handle).bytes.is_empty());
                body_page_release(handle);
            }
        }
    }
}
