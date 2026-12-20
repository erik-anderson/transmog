//! Small audited Win32 boundary used before any hostile input is read.

use std::{
    ffi::c_void,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
            JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS,
            JOB_OBJECT_UILIMIT_EXITWINDOWS, JOB_OBJECT_UILIMIT_GLOBALATOMS,
            JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
            JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
            JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        SystemInformation::GetWindowsDirectoryW,
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
            GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
            PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
            ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
            WaitForSingleObject,
        },
        WindowsProgramming::PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT,
    },
};

use crate::SandboxIdentity;

mod shutdown;
pub use shutdown::Shutdown;
use shutdown::Supervisor;

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this wrapper exclusively owns a valid kernel handle.
            unsafe { CloseHandle(self.0) };
        }
    }
}

mod identity;
mod token;
use identity::Identity;

/// Tests whether the native network probe can use Rust's socket APIs.
///
/// # Panics
/// Fails the probe if initialization fails unexpectedly or sockets are
/// available despite the initialization failure.
#[cfg(feature = "network-probe")]
pub fn winsock_available_for_probe() -> bool {
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, INVALID_SOCKET, IPPROTO_TCP, IPPROTO_UDP, SOCK_DGRAM, SOCK_STREAM, WSACleanup,
        WSADATA, WSAGetLastError, WSANOTINITIALISED, WSASYSCALLFAILURE, WSAStartup, socket,
    };

    // Rust's std::net panics if WSAStartup fails. An LPAC without registry
    // capabilities can fail here before Winsock loads its providers.
    let mut data = std::mem::MaybeUninit::<WSADATA>::uninit();
    // SAFETY: the output buffer has the required size and alignment.
    let status = unsafe { WSAStartup(0x0202, data.as_mut_ptr()) };
    if status == 0 {
        // SAFETY: balance this probe's successful initialization.
        assert_eq!(unsafe { WSACleanup() }, 0);
        return true;
    }
    assert_eq!(status, WSASYSCALLFAILURE);
    for (kind, protocol) in [(SOCK_STREAM, IPPROTO_TCP), (SOCK_DGRAM, IPPROTO_UDP)] {
        // SAFETY: only scalar socket arguments. Read the thread's error
        // immediately after the expected failed socket creation.
        unsafe {
            let handle = socket(i32::from(AF_INET), kind, protocol);
            let error = WSAGetLastError();
            assert_eq!(handle, INVALID_SOCKET);
            assert_eq!(error, WSANOTINITIALISED);
        }
    }
    false
}

struct AttributeList {
    bytes: Vec<usize>,
    initialized: bool,
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: initialization succeeded and the aligned backing allocation
        // remains live for this call.
        if self.initialized {
            unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
        }
    }
}

impl AttributeList {
    fn as_ptr(&mut self) -> windows_sys::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST {
        self.bytes.as_mut_ptr().cast()
    }
}

#[allow(clippy::too_many_lines)] // The linear Win32 setup keeps every pointer lifetime auditable.
pub(super) fn bootstrap(
    identity: SandboxIdentity,
    process_memory_bytes: usize,
    mode: super::SandboxMode,
) -> Result<i32, String> {
    const ATTRIBUTE_COUNT: u32 = 3;
    let supervisor = Supervisor::connect()?;
    let identity = Identity::acquire(identity)?;
    let primary = token::create(identity.sid)?;
    let job = create_job(process_memory_bytes)?;
    let job_handles = [job.0];
    // SAFETY: the bootstrap receives these three handles from its trusted launcher.
    let standard = unsafe {
        [
            GetStdHandle(STD_INPUT_HANDLE),
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        ]
    };
    if standard
        .iter()
        .any(|handle| handle.is_null() || *handle == INVALID_HANDLE_VALUE)
    {
        return Err("sandbox IPC handles are unavailable".to_owned());
    }
    let mut inherited = Vec::new();
    for handle in standard {
        if !inherited.contains(&handle) {
            inherited.push(handle);
        }
    }

    // All attribute values, including the LPAC opt-out, must stay live
    // until DeleteProcThreadAttributeList.
    let policy = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
    let mut attribute_bytes = 0_usize;
    // SAFETY: the documented sizing call intentionally passes a null buffer.
    unsafe {
        InitializeProcThreadAttributeList(null_mut(), ATTRIBUTE_COUNT, 0, &raw mut attribute_bytes)
    };
    if attribute_bytes == 0 {
        return Err("AppContainer attribute sizing failed".to_owned());
    }
    let words = attribute_bytes.div_ceil(size_of::<usize>());
    let mut attributes = AttributeList {
        bytes: vec![0_usize; words],
        initialized: false,
    };
    // SAFETY: the aligned allocation has the exact requested byte capacity.
    if unsafe {
        InitializeProcThreadAttributeList(
            attributes.as_ptr(),
            ATTRIBUTE_COUNT,
            0,
            &raw mut attribute_bytes,
        )
    } == 0
    {
        return Err("AppContainer attribute initialization failed".to_owned());
    }
    attributes.initialized = true;
    // Assign containment atomically with creation. A bootstrap killed between
    // CreateProcessAsUserW and a later AssignProcessToJobObject could orphan a suspended
    // child holding IPC handles, making cancellation wait forever.
    for (key, pointer, bytes) in [
        (
            PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
            (&raw const policy).cast::<c_void>(),
            size_of::<u32>(),
        ),
        (
            PROC_THREAD_ATTRIBUTE_JOB_LIST,
            job_handles.as_ptr().cast::<c_void>(),
            size_of::<HANDLE>(),
        ),
        (
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            inherited.as_ptr().cast::<c_void>(),
            inherited.len() * size_of::<HANDLE>(),
        ),
    ] {
        // SAFETY: both arrays and their handles outlive the attribute list.
        if unsafe {
            UpdateProcThreadAttribute(
                attributes.as_ptr(),
                0,
                key as usize,
                pointer.cast_mut(),
                bytes,
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err("sandbox process containment setup failed".to_owned());
        }
    }
    let executable = std::env::current_exe().map_err(|_| "host executable is unavailable")?;
    let mut command_line = command_line(&executable, mode);
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb =
        u32::try_from(size_of::<STARTUPINFOEXW>()).map_err(|_| "startup structure is invalid")?;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = standard[0];
    startup.StartupInfo.hStdOutput = standard[1];
    startup.StartupInfo.hStdError = standard[2];
    startup.lpAttributeList = attributes.as_ptr();
    let mut process: PROCESS_INFORMATION = unsafe { zeroed() };
    let environment = minimal_environment()?;
    let executable_wide = wide_path(&executable);
    let flags = CREATE_SUSPENDED
        | CREATE_NO_WINDOW
        | CREATE_UNICODE_ENVIRONMENT
        | EXTENDED_STARTUPINFO_PRESENT;
    // SAFETY: every pointer remains valid for the duration of CreateProcessAsUserW;
    // the child starts suspended before untrusted bytes can be processed.
    if unsafe {
        CreateProcessAsUserW(
            primary.0,
            executable_wide.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            environment.as_ptr().cast(),
            null(),
            (&raw const startup.StartupInfo),
            &raw mut process,
        )
    } == 0
    {
        // SAFETY: immediately reads the calling thread's last-error value.
        let code = unsafe { GetLastError() };
        return Err(format!("AppContainer process creation failed ({code})"));
    }
    let process_handle = Handle(process.hProcess);
    let thread_handle = Handle(process.hThread);
    // Any setup error after creation must close the job and reap the child,
    // including failures before the first thread resumes.
    let cancelled = token::verify(process_handle.0, Some(identity.sid))
        .and_then(|()| identity.pin_to_worker(&process_handle))
        .and_then(|()| {
            // SAFETY: thread_handle is the primary suspended thread.
            if unsafe { ResumeThread(thread_handle.0) } == u32::MAX {
                return Err("sandboxed helper process could not resume".into());
            }
            match &supervisor {
                Some(supervisor) => supervisor.wait(&process_handle),
                None => Ok(false),
            }
        });
    if cancelled != Ok(false) {
        // Closing the sole job handle kills even a hung worker. Keep the
        // bootstrap alive to reap it and release the identity on every path.
        drop(job);
    }
    // SAFETY: process_handle remains valid for the whole wait.
    if unsafe { WaitForSingleObject(process_handle.0, INFINITE) } != WAIT_OBJECT_0 {
        return Err("sandboxed helper process wait failed".to_owned());
    }
    cancelled?;
    let mut exit_code = 70_u32;
    // SAFETY: output storage and process handle are valid.
    unsafe { GetExitCodeProcess(process_handle.0, &raw mut exit_code) };
    Ok(i32::try_from(exit_code).unwrap_or(70))
}

fn create_job(process_memory_bytes: usize) -> Result<Handle, String> {
    // SAFETY: null security attributes/name request an anonymous job.
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err("sandbox Job Object creation failed".to_owned());
    }
    let job = Handle(raw);
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.ProcessMemoryLimit = process_memory_bytes;
    // SAFETY: fixed-size information structure is fully initialized.
    if unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                .map_err(|_| "Job Object limit structure is invalid")?,
        )
    } == 0
    {
        return Err("sandbox Job Object limits failed".to_owned());
    }
    let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
        UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_EXITWINDOWS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    };
    // SAFETY: fixed-size UI information structure is fully initialized.
    if unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectBasicUIRestrictions,
            (&raw const ui).cast(),
            u32::try_from(size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>())
                .map_err(|_| "Job Object UI structure is invalid")?,
        )
    } == 0
    {
        return Err("sandbox Job Object UI restrictions failed".to_owned());
    }
    Ok(job)
}

pub(super) fn verify_current_process() -> Result<(), String> {
    // SAFETY: the current process pseudo-handle is always valid.
    let process = unsafe { GetCurrentProcess() };
    let mut in_job = 0;
    // SAFETY: the output is writable. A null job queries membership in any job.
    if unsafe { IsProcessInJob(process, null_mut(), &raw mut in_job) } == 0 || in_job == 0 {
        return Err("helper process is not in a Job Object".into());
    }
    token::verify(process, None)?;
    // The bootstrap supplies only Windows system paths. A leaked user path
    // or credential violates that contract. Probe storage rights in the
    // lifecycle test so Windows' temp and registry APIs cannot block startup.
    for key in [
        "TRANSMOG_ACCESS_KEY",
        "LOCALAPPDATA",
        "APPDATA",
        "USERPROFILE",
        "TEMP",
        "TMP",
    ] {
        if std::env::var_os(key).is_some() {
            return Err("unexpected sandbox environment".into());
        }
    }
    Ok(())
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn wide_path(value: &Path) -> Vec<u16> {
    value.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn command_line(executable: &Path, mode: super::SandboxMode) -> Vec<u16> {
    let mut value = String::from("\"");
    value.push_str(&executable.to_string_lossy());
    value.push('"');
    if matches!(mode, super::SandboxMode::Extension) {
        value.push_str(" --extension");
    }
    value.push_str(" --sandboxed");
    wide(&value)
}

fn minimal_environment() -> Result<Vec<u16>, String> {
    let mut buffer = vec![0_u16; 32_768];
    // SAFETY: the mutable UTF-16 buffer has the advertised capacity.
    let length = unsafe {
        GetWindowsDirectoryW(
            buffer.as_mut_ptr(),
            u32::try_from(buffer.len()).map_err(|_| "Windows path buffer is invalid")?,
        )
    } as usize;
    if length == 0 || length >= buffer.len() {
        return Err("Windows directory is unavailable".to_owned());
    }
    buffer.truncate(length);
    let directory =
        String::from_utf16(&buffer).map_err(|_| "Windows directory encoding is invalid")?;
    let mut environment = Vec::new();
    for item in [
        format!("SystemRoot={directory}"),
        format!("WINDIR={directory}"),
    ] {
        environment.extend(item.encode_utf16());
        environment.push(0);
    }
    environment.push(0);
    Ok(environment)
}
