//! Stable, exclusively leased `AppContainer` SIDs without Windows profiles.

use super::{Handle, SandboxIdentity, wide};
use std::{
    fs,
    io::ErrorKind,
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        DuplicateHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
        ERROR_INVALID_HANDLE, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, GetLastError, LocalFree,
        SetLastError,
    },
    NetworkManagement::WindowsFirewall::NetworkIsolationGetAppContainerConfig,
    Security::{
        Authorization::ConvertSidToStringSidW,
        EqualSid, FreeSid,
        Isolation::{DeriveAppContainerSidFromAppContainerName, GetAppContainerFolderPath},
        PSID, SID_AND_ATTRIBUTES,
    },
    System::{
        Com::CoTaskMemFree,
        Memory::{GetProcessHeap, HeapFree},
        Registry::{
            HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_OPTION_OPEN_LINK, RegCloseKey, RegOpenKeyExW,
        },
        Threading::{CreateMutexW, GetCurrentProcess},
    },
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

// An unregistered SID can still have orphaned storage. Treat these known
// locations as a veto on reuse, never a prerequisite for a one-use SID.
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
        let packages = dirs::data_local_dir().map(|root| root.join("Packages"));
        Self::select(identity.namespace, packages.as_deref(), |candidate, _| {
            policy.exempts(candidate)
        })
    }

    fn select(
        namespace: &str,
        packages: Option<&Path>,
        mut exempt: impl FnMut(&Self, &str) -> bool,
    ) -> Result<Self, String> {
        // AppContainer names are case-insensitive, kernel object names are
        // case-sensitive. Every spelling of a SID must take the same lease.
        let namespace = namespace.to_ascii_lowercase();
        let pool_size = if packages.is_some() { SLOTS } else { 0 };
        for slot in 0..pool_size + FRESH_ATTEMPTS {
            // The pool limits the number of stable names, not concurrency.
            // Supervisors still enforce their own worker limits.
            let name = if slot < pool_size {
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
                && (slot >= pool_size || packages.is_some_and(|root| storage_absent(root, &name)))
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
fn unavailable_storage_root_skips_reuse() {
    // Cover both a failed known-folder lookup and a root whose contents
    // cannot be inspected. Neither should prevent a fresh launch.
    for root in [None, Some(Path::new("invalid\0root"))] {
        let mut fresh = false;
        let _identity = Identity::select("MissingRootTest", root, |_, name| {
            fresh = name.starts_with("Transmog.Ephemeral.");
            assert!(root.is_some() || fresh);
            false
        })
        .unwrap();
        assert!(fresh);
    }
}

#[test]
fn a_loopback_exception_skips_only_the_affected_identity() {
    let mut lookups = 0;
    let _selected = Identity::select("ExemptionTest", Some(Path::new(".")), |_, _| {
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
        let identity = Identity::select("OverflowTest", Some(Path::new(".")), |_, name| {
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
    assert!(Identity::select("OverflowTest", Some(Path::new(".")), |_, _| true).is_err());
}
