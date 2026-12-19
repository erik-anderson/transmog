//! Stable, exclusively leased `AppContainer` SIDs without Windows profiles.

use super::{Handle, SandboxIdentity, wide};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::ErrorKind,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        DuplicateHandle, E_ACCESSDENIED, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
        ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
        GetLastError, LocalFree, SetLastError,
    },
    NetworkManagement::WindowsFirewall::NetworkIsolationGetAppContainerConfig,
    Security::{
        Authorization::ConvertSidToStringSidW,
        EqualSid, FreeSid,
        Isolation::{
            DeriveAppContainerSidFromAppContainerName, GetAppContainerFolderPath,
            GetAppContainerRegistryLocation,
        },
        PSID, SID_AND_ATTRIBUTES,
    },
    Storage::FileSystem::{
        DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_DELETE_CHILD,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES, FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
    },
    System::{
        Com::CoTaskMemFree,
        Memory::{GetProcessHeap, HeapFree},
        Registry::{
            HKEY_CURRENT_USER, KEY_CREATE_SUB_KEY, KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE,
            KEY_SET_VALUE, REG_OPTION_OPEN_LINK, RegCloseKey, RegOpenKeyExW,
        },
        Threading::{CreateMutexW, GetCurrentProcess},
    },
    UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath},
};

// Match the largest single supervisor's process limit. Use a separate
// namespace from every previously registered Transmog AppContainer.
const SLOTS: u32 = 64;
// Bound retries for the very unlikely case of a collision in the one-shot
// namespace. No Windows profile is created, including on the overflow path.
const FRESH_ATTEMPTS: u32 = 3;

fn fresh_name() -> Result<String, String> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| "sandbox identity randomness unavailable")?;
    Ok(format!(
        "Transmog.Ephemeral.{:032x}",
        u128::from_le_bytes(nonce)
    ))
}

fn local_app_data() -> Result<PathBuf, String> {
    let mut path = null_mut();
    // SAFETY: request the current user's folder and consume the owned output.
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, null_mut(), &raw mut path) };
    if result < 0 || path.is_null() {
        // SAFETY: CoTaskMemFree also accepts a null pointer.
        unsafe { CoTaskMemFree(path.cast()) };
        return Err("sandbox profile folder is unavailable".into());
    }
    // SAFETY: the successful call supplied a terminated string.
    unsafe {
        let mut len = 0;
        while *path.add(len) != 0 {
            len += 1;
        }
        let folder = OsString::from_wide(std::slice::from_raw_parts(path, len));
        CoTaskMemFree(path.cast());
        Ok(folder.into())
    }
}

// A missing file or key is safe. An inaccessible or inconsistent entry
// disqualifies only that SID, so continue looking for a clean one.
fn storage_absent(packages: &Path, name: &str) -> bool {
    if !matches!(fs::symlink_metadata(packages.join(name)), Err(e) if e.kind() == ErrorKind::NotFound)
    {
        return false;
    }
    let path = wide(&format!(
        r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Storage\{name}"
    ));
    let mut key = null_mut();
    // SAFETY: a terminated path, open only, and writable handle storage.
    match unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            REG_OPTION_OPEN_LINK,
            KEY_QUERY_VALUE,
            &raw mut key,
        )
    } {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => true,
        ERROR_SUCCESS => {
            // SAFETY: the successful open transferred ownership.
            unsafe { RegCloseKey(key) };
            false
        }
        _ => false,
    }
}

// Take one read-only snapshot per launch. An exempt pool must not cause
// dozens of separate firewall queries before reaching a one-use SID.
struct LoopbackPolicy {
    entries: *mut SID_AND_ATTRIBUTES,
    count: usize,
}

impl LoopbackPolicy {
    fn read() -> Result<Self, String> {
        let mut count = 0;
        let mut entries = null_mut();
        // SAFETY: the outputs receive a count and a Windows-owned allocation.
        let status =
            unsafe { NetworkIsolationGetAppContainerConfig(&raw mut count, &raw mut entries) };
        if status != ERROR_SUCCESS || (entries.is_null() && count != 0) {
            return Err("sandbox loopback policy is unavailable".into());
        }
        Ok(Self {
            entries,
            count: count as usize,
        })
    }

    fn entries(&self) -> &[SID_AND_ATTRIBUTES] {
        if self.count == 0 {
            return &[];
        }
        // SAFETY: a successful query supplied count initialized entries,
        // retained until Drop. The empty case can have a null pointer.
        unsafe { std::slice::from_raw_parts(self.entries, self.count) }
    }

    fn exempts(&self, candidate: &Identity) -> bool {
        self.entries().iter().any(|entry| {
            // SAFETY: both SIDs remain live for the comparison.
            !entry.Sid.is_null() && unsafe { EqualSid(candidate.sid, entry.Sid) != 0 }
        })
    }
}

impl Drop for LoopbackPolicy {
    fn drop(&mut self) {
        // SAFETY: NetworkIsolationGetAppContainerConfig transfers each SID
        // and the containing array separately, all on the process heap.
        unsafe {
            let heap = GetProcessHeap();
            for entry in self.entries() {
                if !entry.Sid.is_null() {
                    HeapFree(heap, 0, entry.Sid);
                }
            }
            if !self.entries.is_null() {
                HeapFree(heap, 0, self.entries.cast());
            }
        }
    }
}

pub(super) struct Identity {
    pub(super) sid: PSID,
    lease: Handle,
}

impl Identity {
    pub(super) fn acquire(identity: SandboxIdentity) -> Result<Self, String> {
        let policy = LoopbackPolicy::read()?;
        Self::select(identity.namespace, |candidate, _| policy.exempts(candidate))
    }

    fn select(
        namespace: &str,
        mut exempt: impl FnMut(&Self, &str) -> bool,
    ) -> Result<Self, String> {
        // AppContainer names are case-insensitive, kernel object names are
        // case-sensitive. Every spelling of a SID must take the same lease.
        let namespace = namespace.to_ascii_lowercase();
        let packages = local_app_data()?.join("Packages");
        for slot in 0..SLOTS + FRESH_ATTEMPTS {
            // The pool limits the number of stable names, not concurrency.
            // Supervisors still enforce their own worker limits.
            let name = if slot < SLOTS {
                format!("Transmog.Derived.{namespace}.{slot}")
            } else {
                fresh_name()?
            };
            // The mutex's existence is the lease. Use the global namespace so
            // concurrent desktop sessions cannot assign the same SID twice.
            let lock = wide(&format!(r"Global\{name}"));
            // SAFETY: the terminated name stays live, and the mutex is non-inheritable.
            let lease = Handle(unsafe {
                SetLastError(ERROR_SUCCESS);
                CreateMutexW(null(), 0, lock.as_ptr())
            });
            // SAFETY: read immediately after CreateMutexW.
            let status = unsafe { GetLastError() };
            if status == ERROR_ALREADY_EXISTS
                || (lease.0.is_null()
                    && matches!(status, ERROR_ACCESS_DENIED | ERROR_INVALID_HANDLE))
            {
                continue;
            }
            if lease.0.is_null() {
                return Err("sandbox identity reservation failed".into());
            }
            let mut sid = null_mut();
            let moniker = wide(&name);
            // SAFETY: moniker is terminated. Derivation returns only an
            // owned SID. Never provision or register an AppContainer profile.
            if unsafe { DeriveAppContainerSidFromAppContainerName(moniker.as_ptr(), &raw mut sid) }
                < 0
                || sid.is_null()
            {
                return Err("sandbox identity derivation failed".into());
            }
            let identity = Self { sid, lease };
            // Ignore an exempt slot and try the next one. Never require
            // elevation or overwrite a user's loopback settings on launch.
            if !exempt(&identity, &name)
                && identity.unregistered()?
                && storage_absent(&packages, &name)
            {
                return Ok(identity);
            }
        }
        Err("could not verify an isolated sandbox identity".into())
    }

    // A forced bootstrap exit can close its mutex before Windows finishes
    // terminating the job. Pin the lease from inside the suspended process
    // as well. The copy confers no rights to wait on or change the mutex.
    pub(super) fn pin_to_worker(&self, process: &Handle) -> Result<(), String> {
        let mut copy = null_mut();
        // SAFETY: both handles are live and the output is writable. The copy
        // belongs to the worker's handle table and closes on worker exit.
        if unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.lease.0,
                process.0,
                &raw mut copy,
                0,
                0,
                0,
            )
        } == 0
        {
            return Err("sandbox identity retention failed".into());
        }
        Ok(())
    }

    fn unregistered(&self) -> Result<bool, String> {
        let mut sid = null_mut();
        // SAFETY: the SID is owned until Drop finishes. The output is writable.
        if unsafe { ConvertSidToStringSidW(self.sid, &raw mut sid) } == 0 {
            return Err("sandbox identity conversion failed".into());
        }
        let mut path = null_mut();
        // SAFETY: the SID string is terminated. Both buffers use their documented allocators.
        unsafe {
            let result = GetAppContainerFolderPath(sid, &raw mut path);
            LocalFree(sid.cast());
            CoTaskMemFree(path.cast());
            // Require evidence of absence. A registered profile or an
            // inconclusive lookup makes this candidate unavailable.
            Ok(matches!(result.cast_unsigned(), 0x8007_0002 | 0x8007_0003))
        }
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        // SAFETY: DeriveAppContainerSidFromAppContainerName returned an owned SID.
        unsafe { FreeSid(self.sid) };
    }
}

#[test]
fn existing_package_path_disqualifies_the_identity() {
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

    let root = std::env::temp_dir();
    let name = fresh_name().unwrap();
    assert!(storage_absent(&root, &name));
    let marker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(root.join(&name))
        .unwrap();
    assert!(!storage_absent(&root, &name));
    drop(marker);
    assert!(storage_absent(&root, &name));
}

#[test]
fn a_loopback_exception_skips_only_the_affected_identity() {
    let mut lookups = 0;
    let _selected = Identity::select("ExemptionTest", |_, _| {
        lookups += 1;
        lookups == 1
    })
    .unwrap();
    assert_eq!(lookups, 2);
}

#[test]
fn exempt_pool_uses_distinct_profileless_identities_and_checks_them_too() {
    let select = || {
        let mut checked_fresh = false;
        let identity = Identity::select("OverflowTest", |_, name| {
            if name.starts_with("Transmog.Derived.") {
                return true;
            }
            assert!(name.starts_with("Transmog.Ephemeral."));
            checked_fresh = true;
            false
        })
        .unwrap();
        assert!(checked_fresh);
        assert!(identity.unregistered().unwrap());
        identity
    };
    let first = select();
    let second = select();
    // SAFETY: both identities own their SIDs throughout the comparison.
    assert_eq!(unsafe { EqualSid(first.sid, second.sid) }, 0);
    assert!(Identity::select("OverflowTest", |_, _| true).is_err());
}

pub(super) fn verify_storage() -> Result<(), String> {
    // The worker receives no user or application storage locations. On
    // Windows the temp API can still return the system directory. Check
    // individual write rights there without trying to create anything.
    for key in ["LOCALAPPDATA", "APPDATA", "USERPROFILE", "TEMP", "TMP"] {
        if std::env::var_os(key).is_some() {
            return Err("unexpected sandbox storage environment".into());
        }
    }
    let temp = std::env::temp_dir();
    for access in [
        FILE_ADD_FILE,
        FILE_ADD_SUBDIRECTORY,
        FILE_WRITE_EA,
        FILE_WRITE_ATTRIBUTES,
        FILE_DELETE_CHILD,
        DELETE,
        WRITE_DAC,
        WRITE_OWNER,
    ] {
        match OpenOptions::new()
            .access_mode(access)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&temp)
        {
            Err(e) if matches!(e.kind(), ErrorKind::PermissionDenied | ErrorKind::NotFound) => (),
            _ => {
                return Err(format!(
                    "sandbox temp directory access check failed ({access})"
                ));
            }
        }
    }
    for access in [
        KEY_QUERY_VALUE,
        KEY_ENUMERATE_SUB_KEYS,
        KEY_SET_VALUE,
        KEY_CREATE_SUB_KEY,
        DELETE,
        WRITE_DAC,
        WRITE_OWNER,
    ] {
        let mut key = null_mut();
        // SAFETY: key is writable, and any returned registry handle is closed.
        let result = unsafe { GetAppContainerRegistryLocation(access, &raw mut key) };
        if !key.is_null() {
            // SAFETY: this key was returned by GetAppContainerRegistryLocation.
            unsafe { RegCloseKey(key) };
        }
        if result != E_ACCESSDENIED && !matches!(result.cast_unsigned(), 0x8007_0002 | 0x8007_0003)
        {
            return Err(format!("sandbox registry access check failed ({access})"));
        }
    }
    Ok(())
}
