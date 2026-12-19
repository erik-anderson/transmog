//! Create an unregistered lowbox token and verify the actual process token.
//! A lowbox token by itself does not opt out of ALL APPLICATION PACKAGES.

use super::{Handle, wide};
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::{HANDLE, LocalFree},
    Security::{
        AccessCheck, Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
        CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, DuplicateToken, EqualSid, GENERIC_MAPPING,
        GetTokenInformation, PRIVILEGE_SET, PSID, SECURITY_CAPABILITIES, SECURITY_MAX_SID_SIZE,
        SecurityImpersonation, TOKEN_APPCONTAINER_INFORMATION, TOKEN_DUPLICATE, TOKEN_GROUPS,
        TOKEN_QUERY, TokenAppContainerSid, TokenCapabilities, TokenIsAppContainer,
    },
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

fn open(process: HANDLE) -> Result<Handle, String> {
    let mut token = null_mut();
    // SAFETY: the caller keeps process live and the output is writable.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY | TOKEN_DUPLICATE, &raw mut token) } == 0 {
        return Err("sandbox process token unavailable".into());
    }
    Ok(Handle(token))
}

// See Chromium base/win/access_token.cc, AccessToken::CreateAppContainer.
type CreateAppContainerToken =
    unsafe extern "system" fn(HANDLE, *mut SECURITY_CAPABILITIES, *mut HANDLE) -> i32;

pub(super) fn create(sid: PSID) -> Result<Handle, String> {
    // SAFETY: GetCurrentProcess returns a borrowed pseudo-handle.
    let primary = open(unsafe { GetCurrentProcess() })?;
    let mut restricted = null_mut();
    // SAFETY: primary is live. No SID or privilege arrays are supplied.
    if unsafe {
        CreateRestrictedToken(
            primary.0,
            DISABLE_MAX_PRIVILEGE,
            0,
            null(),
            0,
            null(),
            0,
            null(),
            &raw mut restricted,
        )
    } == 0
    {
        return Err("sandbox token restriction failed".into());
    }
    let restricted = Handle(restricted);
    // This export is absent from the public SDK. Resolve only from the
    // already loaded OS module and refuse to launch if it is unavailable.
    // SAFETY: kernelbase is a process-lifetime system module. Both names
    // are terminated. Never pass a null module to GetProcAddress.
    let create: CreateAppContainerToken = unsafe {
        let module = GetModuleHandleW(wide("kernelbase.dll").as_ptr());
        if module.is_null() {
            return Err("sandbox token provider unavailable".into());
        }
        let proc = GetProcAddress(module, c"CreateAppContainerToken".as_ptr().cast())
            .ok_or("sandbox token API unavailable")?;
        std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateAppContainerToken>(proc)
    };
    let mut capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: sid,
        ..Default::default()
    };
    let mut token = null_mut();
    // SAFETY: the leased SID and restricted token outlive the call. The
    // capability list is empty and the output receives an owned handle.
    if unsafe { create(restricted.0, &raw mut capabilities, &raw mut token) } == 0
        || token.is_null()
    {
        return Err("sandbox AppContainer token creation failed".into());
    }
    Ok(Handle(token))
}

// Test the effective access decision rather than relying on token info class
// 46, which can return ERROR_INVALID_PARAMETER even on an LPAC. Everyone gets
// both rights on the user side. On the package side bit 1 requires ALL
// APPLICATION PACKAGES and bit 2 requires ALL RESTRICTED APPLICATION PACKAGES.
// These checks use only an in-memory descriptor and never change any ACL.
fn verify_lpac(token: &Handle) -> Result<(), String> {
    let mut copy = null_mut();
    // SAFETY: AccessCheck needs an impersonation token. No thread impersonates it.
    if unsafe { DuplicateToken(token.0, SecurityImpersonation, &raw mut copy) } == 0 {
        return Err("sandbox token duplication failed".into());
    }
    let copy = Handle(copy);
    let sddl = wide("O:SYG:SYD:(A;;0x3;;;WD)(A;;0x1;;;S-1-15-2-1)(A;;0x2;;;S-1-15-2-2)");
    let mut descriptor = null_mut();
    // SAFETY: terminated SDDL and a writable output for the allocated descriptor.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &raw mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err("sandbox access descriptor unavailable".into());
    }
    let matches = [(1, false), (2, true)]
        .into_iter()
        .all(|(right, expected)| {
            let mut privileges = PRIVILEGE_SET::default();
            let mut size = u32::try_from(size_of::<PRIVILEGE_SET>()).unwrap();
            let mut granted = 0;
            let mut allowed = 0;
            // SAFETY: all inputs remain live, the outputs are writable, and
            // neither requested bit is a generic right. Any API failure rejects.
            let ok = unsafe {
                AccessCheck(
                    descriptor,
                    copy.0,
                    right,
                    &GENERIC_MAPPING::default(),
                    &raw mut privileges,
                    &raw mut size,
                    &raw mut granted,
                    &raw mut allowed,
                )
            };
            ok != 0 && (allowed != 0) == expected && granted == if expected { right } else { 0 }
        });
    // SAFETY: the conversion allocated descriptor with LocalAlloc.
    unsafe { LocalFree(descriptor) };
    if !matches {
        return Err("sandbox LPAC policy verification failed".into());
    }
    Ok(())
}

pub(super) fn verify(process: HANDLE, expected: Option<PSID>) -> Result<(), String> {
    let token = open(process)?;
    let mut app_container = 0_u32;
    let mut returned = 0_u32;
    // SAFETY: the token and fixed-size output storage are valid.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenIsAppContainer,
            (&raw mut app_container).cast(),
            u32::try_from(size_of::<u32>()).unwrap(),
            &raw mut returned,
        )
    } == 0
        || app_container == 0
    {
        return Err("helper process is not an AppContainer".into());
    }
    if let Some(expected) = expected {
        // TokenAppContainerSid writes the SID after the aligned header.
        #[repr(C)]
        struct Container {
            header: TOKEN_APPCONTAINER_INFORMATION,
            sid: [u8; SECURITY_MAX_SID_SIZE as usize],
        }
        let mut info = Container {
            header: TOKEN_APPCONTAINER_INFORMATION::default(),
            sid: [0; SECURITY_MAX_SID_SIZE as usize],
        };
        // SAFETY: the output covers the header and the maximum SID. Compare
        // the returned SID while both its storage and the lease are live.
        let matches = unsafe {
            GetTokenInformation(
                token.0,
                TokenAppContainerSid,
                (&raw mut info).cast(),
                u32::try_from(size_of::<Container>()).unwrap(),
                &raw mut returned,
            ) != 0
                && !info.header.TokenAppContainer.is_null()
                && EqualSid(info.header.TokenAppContainer, expected) != 0
        };
        if !matches {
            return Err("sandbox process identity mismatch".into());
        }
    }
    let mut capabilities = TOKEN_GROUPS::default();
    // SAFETY: an empty list fits. A larger result fails closed.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenCapabilities,
            (&raw mut capabilities).cast(),
            u32::try_from(size_of::<TOKEN_GROUPS>()).unwrap(),
            &raw mut returned,
        )
    } == 0
        || capabilities.GroupCount != 0
    {
        return Err("helper process capabilities are not empty".into());
    }
    verify_lpac(&token)
}

#[test]
fn lowbox_without_the_process_opt_out_does_not_pass_as_lpac() {
    let identity = super::Identity::acquire(super::SandboxIdentity {
        namespace: "TokenTest",
    })
    .unwrap();
    let token = create(identity.sid).unwrap();
    assert_eq!(
        verify_lpac(&token).unwrap_err(),
        "sandbox LPAC policy verification failed"
    );
}
