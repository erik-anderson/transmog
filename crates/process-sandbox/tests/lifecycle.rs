//! Exercise real `AppContainer` leases, storage restrictions and cancellation.

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    use transmog_process_sandbox::{SandboxIdentity, sandbox_bootstrap};

    match std::env::args().nth(1).as_deref() {
        Some("--sandboxed") => probe::worker(),
        Some(mode @ ("--bootstrap" | "--bootstrap-alias" | "--bootstrap-overflow")) => {
            let identity = SandboxIdentity {
                namespace: if mode == "--bootstrap-alias" {
                    "lifecycletest"
                } else {
                    "LifecycleTest"
                },
            };
            std::process::exit(sandbox_bootstrap(identity, 128 * 1024 * 1024).unwrap());
        }
        Some("--owner") => probe::owner(),
        _ => probe::run(),
    }
}

#[cfg(windows)]
mod probe {
    use std::{
        fs::{self, OpenOptions},
        io::{BufRead, BufReader, ErrorKind, Write},
        os::windows::{
            fs::OpenOptionsExt as _,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt as _,
        },
        path::{Path, PathBuf},
        process::{Command, Stdio},
        time::Duration,
    };
    use transmog_process_sandbox::SupervisedChild;
    use windows_sys::Win32::{
        Foundation::{
            E_ACCESSDENIED, E_INVALIDARG, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
            ERROR_SUCCESS, LocalFree, WAIT_ABANDONED, WAIT_OBJECT_0,
        },
        Security::{
            Authorization::ConvertSidToStringSidW,
            EqualSid, FreeSid, GetTokenInformation,
            Isolation::{
                DeriveAppContainerSidFromAppContainerName, GetAppContainerFolderPath,
                GetAppContainerRegistryLocation,
            },
            TOKEN_APPCONTAINER_INFORMATION, TOKEN_QUERY, TokenAppContainerSid,
        },
        Storage::FileSystem::{
            DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_APPEND_DATA, FILE_DELETE_CHILD,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE, FILE_READ_DATA,
            FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
        },
        System::{
            Com::CoTaskMemFree,
            JobObjects::{
                JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_UILIMIT_DESKTOP,
                JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
                JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES,
                JOB_OBJECT_UILIMIT_READCLIPBOARD, JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS,
                JOB_OBJECT_UILIMIT_WRITECLIPBOARD, JOBOBJECT_BASIC_UI_RESTRICTIONS,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
                JobObjectExtendedLimitInformation, QueryInformationJobObject,
            },
            Registry::{
                HKEY_CURRENT_USER, KEY_CREATE_SUB_KEY, KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE,
                KEY_SET_VALUE, REG_CREATED_NEW_KEY, REG_OPTION_OPEN_LINK, REG_OPTION_VOLATILE,
                RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegOpenKeyExW,
            },
            SystemServices::MAXIMUM_ALLOWED,
            Threading::{
                CREATE_NO_WINDOW, CreateMutexW, OpenProcess, OpenProcessToken,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
                ReleaseMutex, TerminateProcess, WaitForSingleObject,
            },
        },
    };

    const STORAGE: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Storage";

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }

    fn moniker(slot: u32) -> String {
        format!("Transmog.Derived.lifecycletest.{slot}")
    }

    fn sid_for_slot(slot: u32) -> windows_sys::Win32::Security::PSID {
        let mut sid = std::ptr::null_mut();
        // SAFETY: the argument is terminated and the output receives an owned SID.
        assert_eq!(
            unsafe {
                DeriveAppContainerSidFromAppContainerName(
                    wide(&moniker(slot)).as_ptr(),
                    &raw mut sid,
                )
            },
            0
        );
        assert!(!sid.is_null());
        sid
    }

    const FRESH: u32 = u32::MAX;

    fn actual_slot(pid: u32) -> u32 {
        let process = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION);
        let mut token = std::ptr::null_mut();
        // SAFETY: query the live worker using aligned storage for the header and SID.
        unsafe {
            assert_ne!(
                OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &raw mut token),
                0
            );
            let token = OwnedHandle::from_raw_handle(token);
            let mut data = [0_usize; 32];
            let mut written = 0;
            assert_ne!(
                GetTokenInformation(
                    token.as_raw_handle(),
                    TokenAppContainerSid,
                    data.as_mut_ptr().cast(),
                    u32::try_from(size_of_val(&data)).unwrap(),
                    &raw mut written
                ),
                0
            );
            let actual =
                (*data.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer;
            assert!(!actual.is_null());
            // Query the actual SID even when the worker exhausted the stable pool.
            assert_unregistered(actual);
            for slot in 0..64 {
                let expected = sid_for_slot(slot);
                let same = EqualSid(expected, actual) != 0;
                FreeSid(expected);
                if same {
                    return slot;
                }
            }
        }
        FRESH
    }

    fn assert_unregistered(sid: windows_sys::Win32::Security::PSID) {
        let mut sid_text = std::ptr::null_mut();
        let mut folder = std::ptr::null_mut();
        // SAFETY: all inputs and output pointers remain live during the queries.
        unsafe {
            assert_ne!(ConvertSidToStringSidW(sid, &raw mut sid_text), 0);
            let result = GetAppContainerFolderPath(sid_text, &raw mut folder);
            CoTaskMemFree(folder.cast());
            LocalFree(sid_text.cast());
            assert!(matches!(result.cast_unsigned(), 0x8007_0002 | 0x8007_0003));
        }
    }

    fn assert_slot_unregistered(slot: u32) {
        let sid = sid_for_slot(slot);
        assert_unregistered(sid);
        // SAFETY: sid_for_slot returned an owned SID.
        unsafe { FreeSid(sid) };
    }

    fn package_path(slot: u32) -> PathBuf {
        dirs::data_local_dir()
            .expect("the lifecycle fixture needs the current user's local app data folder")
            .join("Packages")
            .join(moniker(slot))
    }

    fn assert_profileless(slot: u32) {
        assert_slot_unregistered(slot);
        assert_eq!(
            fs::symlink_metadata(package_path(slot)).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let name = moniker(slot);
        let mut key = std::ptr::null_mut();
        // SAFETY: open only. The key must not exist in the supervising user account.
        let result = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide(&format!(r"{STORAGE}\{name}")).as_ptr(),
                REG_OPTION_OPEN_LINK,
                KEY_QUERY_VALUE,
                &raw mut key,
            )
        };
        if result == ERROR_SUCCESS {
            // SAFETY: close the unexpected key before reporting the failed assertion.
            unsafe { RegCloseKey(key) };
        }
        assert!(matches!(
            result,
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND
        ));
    }

    fn assert_worker_job() {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let mut ui = JOBOBJECT_BASIC_UI_RESTRICTIONS::default();
        // SAFETY: a null handle queries this process's immediate job, even
        // on build agents with an outer job. Each output matches its class.
        unsafe {
            assert_ne!(
                QueryInformationJobObject(
                    std::ptr::null_mut(),
                    JobObjectExtendedLimitInformation,
                    (&raw mut limits).cast(),
                    u32::try_from(size_of_val(&limits)).unwrap(),
                    std::ptr::null_mut(),
                ),
                0
            );
            assert_ne!(
                QueryInformationJobObject(
                    std::ptr::null_mut(),
                    JobObjectBasicUIRestrictions,
                    (&raw mut ui).cast(),
                    u32::try_from(size_of_val(&ui)).unwrap(),
                    std::ptr::null_mut(),
                ),
                0
            );
        }
        let required = JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        assert_eq!(limits.BasicLimitInformation.LimitFlags & required, required);
        assert_eq!(limits.BasicLimitInformation.ActiveProcessLimit, 1);
        assert_eq!(limits.ProcessMemoryLimit, 128 * 1024 * 1024);
        let restrictions = JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_EXITWINDOWS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD;
        assert_eq!(ui.UIRestrictionsClass & restrictions, restrictions);
    }

    fn assert_worker_storage() {
        for name in [
            "TRANSMOG_SANDBOX_SUPERVISOR",
            "TRANSMOG_ACCESS_KEY",
            "LOCALAPPDATA",
            "APPDATA",
            "USERPROFILE",
            "TEMP",
            "TMP",
        ] {
            assert!(std::env::var_os(name).is_none());
        }
        // With no temp environment Windows can return a system directory.
        // Test each right independently so a single denied bit cannot mask a grant.
        let temp = std::env::temp_dir();
        for right in [
            FILE_ADD_FILE,
            FILE_ADD_SUBDIRECTORY,
            FILE_WRITE_EA,
            FILE_WRITE_ATTRIBUTES,
            FILE_DELETE_CHILD,
            DELETE,
            WRITE_DAC,
            WRITE_OWNER,
        ] {
            let error = OpenOptions::new()
                .access_mode(right)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&temp)
                .expect_err("worker acquired write access to its temp directory");
            assert!(
                matches!(
                    error.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::NotFound
                ),
                "temp directory access {right:#x}: {error}"
            );
        }
        for right in [
            MAXIMUM_ALLOWED,
            KEY_QUERY_VALUE,
            KEY_ENUMERATE_SUB_KEYS,
            KEY_SET_VALUE,
            KEY_CREATE_SUB_KEY,
            DELETE,
            WRITE_DAC,
            WRITE_OWNER,
        ] {
            let mut key = std::ptr::null_mut();
            // SAFETY: the output is writable and no keys are created.
            let code = unsafe { GetAppContainerRegistryLocation(right, &raw mut key) };
            if !key.is_null() {
                // SAFETY: close any unexpected registry handle before failing the test.
                unsafe { RegCloseKey(key) };
            }
            assert!(key.is_null());
            assert!(
                matches!(code, E_ACCESSDENIED | E_INVALIDARG)
                    || matches!(code.cast_unsigned(), 0x8007_0002 | 0x8007_0003),
                "AppContainer registry access {right:#x}: {code:#x}"
            );
        }
    }

    pub(super) fn worker() {
        transmog_process_sandbox::verify_current_process().unwrap();
        assert_worker_job();
        assert_worker_storage();
        println!("{}", std::process::id());
        let mut checked = 0;
        for path in std::io::stdin().lines() {
            check_canary_access(Path::new(&path.unwrap()), false);
            checked += 1;
        }
        println!("denied {checked}");
        std::io::stdout().flush().unwrap();
        std::thread::sleep(Duration::from_secs(30));
    }

    fn check_canary_access(file: &Path, allowed: bool) {
        // Run identical opens outside the sandbox first, so a sharing
        // violation or a restricted test directory cannot mask a regression.
        let check = |result: std::io::Result<fs::File>| {
            if allowed {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
            }
        };
        // Request only one right at a time. DELETE_ON_CLOSE would also
        // require DELETE, so its denial alone would not prove write isolation.
        for right in [FILE_READ_DATA, FILE_WRITE_DATA, FILE_APPEND_DATA] {
            check(OpenOptions::new().access_mode(right).open(file));
        }
        for right in [FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY] {
            check(
                OpenOptions::new()
                    .access_mode(right)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(file.parent().unwrap()),
            );
        }
    }

    struct Worker {
        child: SupervisedChild,
        slot: u32,
        pid: u32,
    }

    fn start(mode: &str) -> Worker {
        let mut child = SupervisedChild::spawn(
            Command::new(std::env::current_exe().unwrap())
                .creation_flags(CREATE_NO_WINDOW)
                .arg(mode)
                // Supervisor settings never reach the worker.
                .env("LOCALAPPDATA", std::env::temp_dir())
                .env("TRANSMOG_ACCESS_KEY", "sandbox-test-only")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit()),
        )
        .unwrap();
        let mut output = BufReader::new(child.take_stdout().unwrap()).lines();
        let ready = output.next().expect("worker did not start").unwrap();
        let pid = ready.parse().unwrap();
        let slot = actual_slot(pid);
        assert_eq!(slot == FRESH, mode == "--bootstrap-overflow");
        if slot != FRESH {
            assert_profileless(slot);
        }
        // Use ordinary inherited permissions in a private fixture. Never open
        // the real desktop profile or give its location to the test process.
        let app = tempfile::Builder::new()
            .prefix("Transmog.SandboxTest-")
            .tempdir_in(dirs::data_local_dir().unwrap())
            .unwrap();
        let extensions = app.path().join("extensions");
        fs::create_dir(&extensions).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let paths = [
            temp.path().join("private.tmp"),
            app.path().join("mcp-workspace-access.json"),
            extensions.join("main.js"),
        ];
        let mut input = child.take_stdin().unwrap();
        for path in &paths {
            fs::File::create_new(path)
                .unwrap()
                .write_all(b"private")
                .unwrap();
            assert_eq!(fs::read(path).unwrap(), b"private");
            check_canary_access(path, true);
            writeln!(input, "{}", path.display()).unwrap();
        }
        drop(input);
        assert_eq!(
            output.next().unwrap().unwrap(),
            format!("denied {}", paths.len())
        );
        temp.close().unwrap();
        app.close().unwrap();
        Worker { child, slot, pid }
    }

    // Pin the actual process before requesting shutdown. Looking it up
    // afterwards by PID can observe a different process on a busy machine.
    fn open_process(pid: u32, access: u32) -> OwnedHandle {
        // SAFETY: the test still owns this live process.
        let process = unsafe { OpenProcess(access, 0, pid) };
        assert!(!process.is_null(), "{}", std::io::Error::last_os_error());
        // SAFETY: OpenProcess returned a non-null, owned kernel handle.
        unsafe { OwnedHandle::from_raw_handle(process) }
    }

    fn assert_exited(process: &OwnedHandle) {
        // SAFETY: the handle remains live and has SYNCHRONIZE access.
        let status = unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) };
        assert_eq!(status, WAIT_OBJECT_0);
    }

    // Simulate a leftover using a new volatile test key. Never adopt or
    // remove a pre-existing key, including on a failed assertion.
    struct RegistryMarker(Vec<u16>);

    impl RegistryMarker {
        fn create(slot: u32) -> Self {
            let path = wide(&format!(r"{STORAGE}\{}", moniker(slot)));
            let mut key = std::ptr::null_mut();
            let mut disposition = 0;
            // SAFETY: the path is terminated and both outputs are writable.
            // Close the returned key before the bootstrap inspects the profile.
            unsafe {
                let result = RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    std::ptr::null(),
                    REG_OPTION_VOLATILE,
                    KEY_QUERY_VALUE,
                    std::ptr::null(),
                    &raw mut key,
                    &raw mut disposition,
                );
                assert_eq!(result, ERROR_SUCCESS);
                RegCloseKey(key);
            }
            assert_eq!(disposition, REG_CREATED_NEW_KEY);
            Self(path)
        }
    }

    impl Drop for RegistryMarker {
        fn drop(&mut self) {
            // SAFETY: the live, terminated path names only this test's key.
            let result = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, self.0.as_ptr()) };
            assert_eq!(result, ERROR_SUCCESS);
        }
    }

    pub(super) fn owner() {
        let first = start("--bootstrap");
        let second = start("--bootstrap-alias");
        assert_ne!(first.slot, second.slot, "live workers shared an identity");
        let worker = open_process(first.pid, PROCESS_SYNCHRONIZE);
        drop(first.child);
        assert_exited(&worker);
        let replacement = start("--bootstrap");
        assert_eq!(first.slot, replacement.slot);

        let worker = open_process(replacement.pid, PROCESS_SYNCHRONIZE);
        let bootstrap = open_process(
            replacement.child.id(),
            PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
        );
        // SAFETY: this is the bootstrap just launched by this test, pinned
        // by replacement.child. Simulate a crash before it can reap the job.
        assert_ne!(
            unsafe { TerminateProcess(bootstrap.as_raw_handle(), 71) },
            0
        );
        assert_exited(&bootstrap);
        assert_exited(&worker);
        drop(replacement.child);
        drop(second.child);

        assert_profileless(first.slot);
        // A pre-existing store must cause the slot to be skipped even if
        // there is no registered profile for its SID.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(package_path(first.slot))
            .unwrap();
        assert_slot_unregistered(first.slot);
        let alternate = start("--bootstrap");
        assert_ne!(
            first.slot, alternate.slot,
            "reused existing package storage"
        );
        drop(alternate);
        drop(file);
        assert_profileless(first.slot);
        let marker = RegistryMarker::create(first.slot);
        assert_slot_unregistered(first.slot);
        let second = start("--bootstrap");
        assert_ne!(first.slot, second.slot, "reused existing registry storage");
        drop(marker);
        let replacement = start("--bootstrap");
        assert_eq!(first.slot, replacement.slot);
        println!(
            "{} {} {} {}",
            second.child.id(),
            second.pid,
            replacement.child.id(),
            replacement.pid
        );
        std::io::stdout().flush().unwrap();
        // Let the test parent acquire its process handles before exiting.
        let mut ready = String::new();
        std::io::stdin().read_line(&mut ready).unwrap();
        assert_eq!(ready.trim(), "ready");
        // Deliberately bypass every destructor in the supervising process.
        std::process::exit(0);
    }

    pub(super) fn run() {
        // Independent Cargo runs share the same test identities. Serialize
        // their fixtures so one cannot claim the slot the other just freed
        // or write a storage marker while the other is using that slot.
        let name: Vec<u16> = r"Global\Transmog.Tests.WorkerLifecycle"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // SAFETY: name is terminated, default security, non-inheritable.
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        assert!(!mutex.is_null());
        // SAFETY: the mutex is an owned handle and this thread waits for it.
        let fixture = unsafe { OwnedHandle::from_raw_handle(mutex) };
        // SAFETY: fixture remains live throughout the wait.
        let status = unsafe { WaitForSingleObject(fixture.as_raw_handle(), 60_000) };
        assert!(matches!(status, WAIT_OBJECT_0 | WAIT_ABANDONED));

        let mut owner = Command::new(std::env::current_exe().unwrap())
            .arg("--owner")
            // The fixture and bootstrap must both use the Windows known folder.
            .env("LOCALAPPDATA", std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut output = String::new();
        BufReader::new(owner.stdout.take().unwrap())
            .read_line(&mut output)
            .unwrap();
        let processes: Vec<_> = output
            .split_whitespace()
            .map(|pid| open_process(pid.parse().unwrap(), PROCESS_SYNCHRONIZE))
            .collect();
        assert_eq!(processes.len(), 4);
        writeln!(owner.stdin.take().unwrap(), "ready").unwrap();
        assert!(owner.wait().unwrap().success());
        for process in &processes {
            assert_exited(process);
        }
        let worker = start("--bootstrap");
        let slot = worker.slot;
        drop(worker);
        assert_profileless(slot);
        // Reserve every stable test identity without launching 64 processes.
        // The actual worker must still start and pass the same storage probes.
        let leases: Vec<_> = (0..64)
            .map(|index| {
                let name = wide(&format!(r"Global\{}", moniker(index)));
                // SAFETY: a terminated test-only name and no inherited handle.
                let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
                assert!(!handle.is_null());
                // SAFETY: each successful call transfers one handle.
                unsafe { OwnedHandle::from_raw_handle(handle) }
            })
            .collect();
        drop(start("--bootstrap-overflow"));
        drop(leases);
        let next = start("--bootstrap");
        assert_eq!(slot, next.slot);
        drop(next);
        // SAFETY: this thread acquired the mutex and still holds its handle.
        assert_ne!(unsafe { ReleaseMutex(fixture.as_raw_handle()) }, 0);
    }
}
