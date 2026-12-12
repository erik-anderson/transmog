use std::sync::Arc;
use webview2_com::{
    AcceleratorKeyPressedEventHandler, BasicAuthenticationRequestedEventHandler,
    DownloadStartingEventHandler,
    Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_PERMISSION_STATE_DENY,
        COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
        COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL, ICoreWebView2_4, ICoreWebView2_10,
        ICoreWebView2_13, ICoreWebView2_22, ICoreWebView2Controller, ICoreWebView2Environment,
        ICoreWebView2Settings2, ICoreWebView2Settings4, ICoreWebView2Settings5,
        ICoreWebView2WebResourceRequest, ICoreWebView2WebResourceRequestedEventArgs,
        ICoreWebView2WebResourceResponse,
    },
    NavigationCompletedEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, WebResourceRequestedEventHandler, take_pwstr,
};
use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, E_POINTER, HWND},
        System::{
            Com::{IStream, STREAM_SEEK_SET},
            Threading::GetCurrentThreadId,
        },
        UI::{Shell::SHCreateMemStream, WindowsAndMessaging::GetWindowThreadProcessId},
    },
    core::{BOOL, HSTRING, Interface, PWSTR, Result},
};

/// A frozen browser-compatible response produced by the trusted capture facade.
#[derive(Clone)]
pub struct CapturedResponse {
    /// Captured status code.
    pub status: u16,
    /// Valid HTTP reason text.
    pub reason: String,
    /// Repaired browser headers, including the render-only policy.
    pub headers: String,
    /// Immutable decoded body, prepared before browser creation.
    pub body: Arc<[u8]>,
}
/// Pure lookup. It must not perform I/O, access live app state or execute traffic.
pub type Lookup = Arc<dyn Fn(&PreviewRequest) -> Option<CapturedResponse> + Send + Sync>;
/// Bounded request facts obtained before any network request is permitted.
#[derive(Clone, Debug)]
pub struct PreviewRequest {
    /// Requested method.
    pub method: String,
    /// Original browser URL.
    pub url: String,
    /// Available request headers; none means native inspection failed or exceeded budget.
    pub headers: Option<Vec<(String, String)>>,
    /// SHA-256 of complete encoded body bytes; none means unavailable/over budget.
    pub body_sha256: Option<String>,
    /// True for a document request, including frame navigation.
    pub document: bool,
}
const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;

/// Installs fail-closed resource interception before navigating from about:blank.
///
/// Call from Tauri's `with_webview` UI-thread callback for a fresh isolated profile.
/// The host must configure its private deny-only proxy, with no bypasses, before
/// creating this webview. Missing resources use that endpoint for network failure.
/// All event handlers live with the COM webview. Unsupported interception fails
/// before navigation; the host must destroy the hidden window on any error.
///
/// # Errors
/// Returns wrong UI-thread, unavailable runtime, policy or interception failures.
#[allow(clippy::too_many_lines)]
pub fn attach(
    controller: &ICoreWebView2Controller,
    environment: &ICoreWebView2Environment,
    lookup: Lookup,
    scripts: bool,
    url: &str,
    user_agent: Option<&str>,
    navigation_failed: Arc<dyn Fn() + Send + Sync>,
) -> Result<()> {
    // SAFETY: The caller owns these COM references. ParentWindow writes into an
    // initialized HWND slot; the Win32 query only reads that valid window handle.
    // No interface is used beyond this check if its owning thread differs.
    unsafe {
        let mut parent = HWND::default();
        controller.ParentWindow(&raw mut parent)?;
        if GetWindowThreadProcessId(parent, None) != GetCurrentThreadId() {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                -2_147_417_842,
            )));
        }
    }
    // SAFETY: All following COM operations run on the verified owning UI thread.
    // Interfaces are owned clones, HSTRING values stay alive for each call, and
    // COM retains callback interfaces until the webview is closed and released.
    unsafe {
        let core = controller.CoreWebView2()?;
        // Refuse a runtime/host fallback to a persistent browsing session.
        let mut private = BOOL::default();
        core.cast::<ICoreWebView2_13>()?
            .Profile()?
            .IsInPrivateModeEnabled(&raw mut private)?;
        if !private.as_bool() {
            return Err(windows::core::Error::from_hresult(E_ACCESSDENIED));
        }

        let settings = core.Settings()?;
        if let Some(user_agent) = user_agent {
            settings
                .cast::<ICoreWebView2Settings2>()?
                .SetUserAgent(&HSTRING::from(user_agent))?;
        }
        settings.SetIsScriptEnabled(scripts)?;
        settings.SetIsWebMessageEnabled(false)?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetAreDefaultScriptDialogsEnabled(false)?;
        settings.SetAreDefaultContextMenusEnabled(true)?;
        settings.SetAreDevToolsEnabled(true)?;
        settings
            .cast::<ICoreWebView2Settings4>()?
            .SetIsPasswordAutosaveEnabled(false)?;
        settings
            .cast::<ICoreWebView2Settings5>()?
            .SetIsGeneralAutofillEnabled(false)?;
        let mut token = 0;
        let reload = core.clone();
        controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let mut key = 0;
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN;
                    args.VirtualKey(&raw mut key)?;
                    args.KeyEventKind(&raw mut kind)?;
                    if key == 0x74 && kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN {
                        args.SetHandled(true)?;
                        reload.Reload()?;
                    }
                }
                Ok(())
            })),
            &raw mut token,
        )?;
        let request_failed = navigation_failed.clone();
        core.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let mut success = windows::core::BOOL::default();
                    let mut status = COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED;
                    args.IsSuccess(&raw mut success)?;
                    if !success.as_bool() {
                        args.WebErrorStatus(&raw mut status)?;
                        if status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                            navigation_failed();
                        }
                    }
                }
                Ok(())
            })),
            &raw mut token,
        )?;
        core.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                }
                Ok(())
            })),
            &raw mut token,
        )?;
        core.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetCancel(true)?;
                }
                Ok(())
            })),
            &raw mut token,
        )?;
        core.cast::<ICoreWebView2_10>()?
            .add_BasicAuthenticationRequested(
                &BasicAuthenticationRequestedEventHandler::create(Box::new(|_, args| {
                    if let Some(args) = args {
                        args.SetCancel(true)?;
                    }
                    Ok(())
                })),
                &raw mut token,
            )?;
        core.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                }
                Ok(())
            })),
            &raw mut token,
        )?;
        core.cast::<ICoreWebView2_22>()?
            .AddWebResourceRequestedFilterWithRequestSourceKinds(
                &HSTRING::from("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?;
        let response_environment = environment.clone();
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |sender, args| {
            let Some(args) = args else {
                if let Some(sender) = sender {
                    sender.Stop()?;
                }
                return Ok(());
            };
            match resource_response(&response_environment, &args, &lookup) {
                Ok(Some(response)) => {
                    if args.SetResponse(&response).is_err()
                        && let Some(sender) = sender
                    {
                        sender.Stop()?;
                    }
                }
                Ok(None) => {
                    // Leave the response unset: the mandatory private deny proxy closes
                    // the transport without an HTTP response. It never contacts origins.
                }
                Err(_) => {
                    let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
                    args.ResourceContext(&raw mut context)?;
                    if context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT {
                        request_failed();
                    }
                    if let Some(sender) = sender {
                        sender.Stop()?;
                    }
                }
            }
            Ok(())
        }));
        core.add_WebResourceRequested(&handler, &raw mut token)?;
        core.Navigate(&HSTRING::from(url))?;
    }
    Ok(())
}
fn response_stream(bytes: &[u8]) -> Result<IStream> {
    u32::try_from(bytes.len()).map_err(|_| windows::core::Error::from_hresult(E_POINTER))?;
    // SAFETY: SHCreateMemStream copies the slice during the call. The checked
    // length fits the API, and the returned COM reference owns its storage.
    unsafe { SHCreateMemStream(Some(bytes)) }
        .ok_or_else(|| windows::core::Error::from_hresult(E_POINTER))
}

fn resource_response(
    environment: &ICoreWebView2Environment,
    args: &ICoreWebView2WebResourceRequestedEventArgs,
    lookup: &Lookup,
) -> Result<Option<ICoreWebView2WebResourceResponse>> {
    // SAFETY: Called only by WebView2 on the owning UI thread. Request getters
    // allocate CoTaskMem strings into initialized slots; take_pwstr copies and
    // frees each allocation once. COM keeps the memory stream alive after
    // creating the response. Each response has an independent seek position.
    unsafe {
        let request = args.Request()?;
        let mut uri = PWSTR::null();
        let mut method = PWSTR::null();
        request.Uri(&raw mut uri)?;
        let uri = take_pwstr(uri);
        request.Method(&raw mut method)?;
        let method = take_pwstr(method);
        let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
        args.ResourceContext(&raw mut context)?;
        let facts = PreviewRequest {
            method: method.clone(),
            url: uri,
            headers: request_headers(&request).ok(),
            body_sha256: request_body_hash(&request, &method).ok().flatten(),
            document: context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
        };
        let Some(resource) = lookup(&facts) else {
            return Ok(None);
        };
        if facts.document && matches!(resource.status, 204 | 205 | 304) {
            return Err(windows::core::Error::from_hresult(E_POINTER));
        }
        if !(200..=599).contains(&resource.status)
            || resource.reason.contains(['\r', '\n', '\0'])
            || resource.headers.contains('\0')
        {
            return Ok(None);
        }
        let body = response_stream(&resource.body)?;
        environment
            .CreateWebResourceResponse(
                &body,
                i32::from(resource.status),
                &HSTRING::from(resource.reason),
                &HSTRING::from(resource.headers),
            )
            .map(Some)
    }
}
fn request_headers(request: &ICoreWebView2WebResourceRequest) -> Result<Vec<(String, String)>> {
    // SAFETY: Request and iterator belong to this UI-thread callback. Output
    // slots are initialized; each CoTaskMem string is copied/freed once, even
    // when an iterator getter fails. No COM interface crosses threads.
    unsafe {
        let iterator = request.Headers()?.GetIterator()?;
        let mut has = windows::core::BOOL::default();
        iterator.HasCurrentHeader(&raw mut has)?;
        let mut result = Vec::new();
        let mut bytes = 0;
        while has.as_bool() {
            let mut name = PWSTR::null();
            let mut value = PWSTR::null();
            let status = iterator.GetCurrentHeader(&raw mut name, &raw mut value);
            let name = take_pwstr(name);
            let value = take_pwstr(value);
            status?;
            bytes += name.len() + value.len();
            if bytes > 64 * 1024 || result.len() >= 512 {
                return Err(windows::core::Error::from_hresult(E_POINTER));
            }
            result.push((name, value));
            iterator.MoveNext(&raw mut has)?;
        }
        Ok(result)
    }
}
fn request_body_hash(
    request: &ICoreWebView2WebResourceRequest,
    method: &str,
) -> Result<Option<String>> {
    use sha2::{Digest, Sha256};
    // SAFETY: The request is used only on its owning UI thread. A cloned stream
    // has its own seek position. If cloning is unsupported we may consume the
    // original: every path supplies a synthetic response or stops navigation;
    // the body is never forwarded to a network endpoint.
    // Read receives initialized, correctly sized writable storage and a live
    // byte-count slot. The returned count is checked before slicing. Inspection
    // is bounded; failures leave the body preference unavailable.
    unsafe {
        let content = match request.Content() {
            Ok(content) => content,
            Err(error) if error.code() == E_POINTER || matches!(method, "GET" | "HEAD") => {
                return Ok(Some(hex::encode(Sha256::digest([]))));
            }
            Err(error) => return Err(error),
        };
        let stream = content.Clone().unwrap_or(content);
        let _ = stream.Seek(0, STREAM_SEEK_SET, None);
        let mut digest = Sha256::new();
        let mut bytes = 0;
        let mut buffer = vec![0_u8; 16 * 1024];
        loop {
            let mut count = 0_u32;
            stream
                .Read(
                    buffer.as_mut_ptr().cast(),
                    u32::try_from(buffer.len()).expect("bounded buffer"),
                    Some(&raw mut count),
                )
                .ok()?;
            let count = usize::try_from(count).expect("bounded native count");
            if count > buffer.len() {
                return Ok(None);
            }
            if count == 0 {
                break;
            }
            bytes += count;
            if bytes > MAX_REQUEST_BYTES {
                return Ok(None);
            }
            digest.update(&buffer[..count]);
        }
        Ok(Some(hex::encode(digest.finalize())))
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;

    #[test]
    fn response_stream_owns_bytes_and_supports_reloads_and_empty_responses() {
        let mut source = vec![0, 254, 255];
        let first = response_stream(&source).unwrap();
        let second = response_stream(&source).unwrap();
        source.fill(9);
        drop(source);
        let read = |stream: &IStream| {
            let mut output = [0_u8; 3];
            let mut count = 0;
            // SAFETY: The output buffer holds three bytes. Both the stream
            // and the count slot are alive on this thread for the entire call.
            unsafe {
                stream
                    .Read(output.as_mut_ptr().cast(), 3, Some(&raw mut count))
                    .ok()
                    .unwrap();
            }
            output[..usize::try_from(count).unwrap()].to_vec()
        };
        assert_eq!(read(&first), [0, 254, 255]);
        assert_eq!(read(&first), [] as [u8; 0]);
        assert_eq!(read(&second), [0, 254, 255]);
        assert_eq!(read(&response_stream(&[]).unwrap()), [] as [u8; 0]);
    }
}
