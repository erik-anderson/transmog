//! Out-of-band cancellation must work even when the worker is stuck in native
//! code or its protocol pipes are full. Only the trusted bootstrap sees these
//! names and handles. The worker gets the usual minimal environment and stdio.

use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::{Child, Command},
    ptr::null,
};

use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0},
    System::Threading::{
        CreateEventW, INFINITE, OpenEventW, OpenProcess, PROCESS_SYNCHRONIZE,
        SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
    },
};

use super::{Handle, wide};

const SUPERVISOR: &str = "TRANSMOG_SANDBOX_SUPERVISOR";

fn event_name(pid: u32, nonce: u128) -> Vec<u16> {
    wide(&format!(r"Local\Transmog.Stop.{pid}.{nonce:032x}"))
}

/// A supervisor's private stop signal. Dropping it cancels the worker.
#[must_use]
pub struct Shutdown(OwnedHandle);

impl Shutdown {
    /// Maximum time to allow the bootstrap to finish after cancellation.
    pub const GRACE: std::time::Duration = std::time::Duration::from_secs(2);

    /// Arms cancellation before spawning a bootstrap, after clearing its environment.
    ///
    /// # Errors
    /// Returns an error if a fresh event could not be created.
    pub fn configure(command: &mut Command) -> io::Result<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        let nonce = u128::from_le_bytes(bytes);
        let pid = std::process::id();
        let name = event_name(pid, nonce);
        // SAFETY: terminated name, default security, non-inheritable manual-reset event.
        let raw = unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: read immediately after the successful CreateEventW call.
        let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        // SAFETY: CreateEventW returned an owned, valid handle.
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        if existing {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        command.env(SUPERVISOR, format!("{pid}.{nonce}"));
        Ok(Self(event))
    }

    pub(crate) fn stop_and_wait(self, child: &Child) -> bool {
        drop(self);
        let millis = u32::try_from(Self::GRACE.as_millis()).expect("bounded grace period");
        // SAFETY: the borrowed child process handle stays valid throughout the wait.
        unsafe { WaitForSingleObject(child.as_raw_handle(), millis) == WAIT_OBJECT_0 }
    }
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        // SAFETY: the event remains owned until after this call.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }
}

pub(super) struct Supervisor {
    stop: Handle,
    process: Handle,
}

impl Supervisor {
    pub(super) fn connect() -> Result<Option<Self>, String> {
        let Some(value) = std::env::var_os(SUPERVISOR) else {
            // Standalone sandbox probes have no supervising application.
            return Ok(None);
        };
        let (pid, nonce) = value
            .to_str()
            .and_then(|value| value.split_once('.'))
            .and_then(|(pid, nonce)| Some((pid.parse().ok()?, nonce.parse().ok()?)))
            .ok_or("invalid sandbox supervisor")?;
        let name = event_name(pid, nonce);
        // SAFETY: wait-only, non-inheritable handles. Open the process first so
        // its lifetime is pinned before checking the per-launch event. If the
        // supervisor already dropped the event, fail before leasing an identity.
        let process = Handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) });
        // SAFETY: name is terminated and lives through the call.
        let stop = Handle(unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) });
        if process.0.is_null() || stop.0.is_null() {
            return Err("sandbox supervisor is unavailable".into());
        }
        Ok(Some(Self { stop, process }))
    }

    pub(super) fn wait(&self, worker: &Handle) -> Result<bool, String> {
        let handles: [HANDLE; 3] = [worker.0, self.stop.0, self.process.0];
        // SAFETY: all three owned handles remain live for the entire wait.
        match unsafe { WaitForMultipleObjects(3, handles.as_ptr(), 0, INFINITE) } {
            WAIT_OBJECT_0 => Ok(false),
            1 | 2 => Ok(true),
            _ => Err("sandbox supervisor wait failed".into()),
        }
    }
}
