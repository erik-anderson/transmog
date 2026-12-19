#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

//! Shared, narrowly scoped operating-system boundary for hostile-input helper
//! processes. It grants no `AppContainer` capabilities and exposes only inherited
//! standard handles.

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::Shutdown;

#[cfg(all(windows, feature = "network-probe"))]
pub use windows::winsock_available_for_probe;

/// A worker whose supervisor must stop and reap it even on early returns.
pub struct SupervisedChild {
    child: std::process::Child,
    #[cfg(windows)]
    shutdown: Option<Shutdown>,
}

impl SupervisedChild {
    /// Launches a sandbox bootstrap with a private shutdown signal.
    ///
    /// # Errors
    /// Returns the signal setup or process creation error.
    #[cfg(windows)]
    pub fn spawn(command: &mut std::process::Command) -> std::io::Result<Self> {
        let shutdown = Shutdown::configure(command)?;
        Ok(Self {
            child: command.spawn()?,
            shutdown: Some(shutdown),
        })
    }

    /// Adopts a development worker that runs directly without a bootstrap.
    pub fn development(child: std::process::Child) -> Self {
        Self {
            child,
            #[cfg(windows)]
            shutdown: None,
        }
    }

    /// Returns the process ID of the bootstrap or direct development worker.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Takes the supervisor's end of the worker input pipe.
    pub fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin.take()
    }

    /// Takes the supervisor's end of the worker output pipe.
    pub fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }
}

impl Drop for SupervisedChild {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(shutdown) = self.shutdown.take()
            && shutdown.stop_and_wait(&self.child)
        {
            let _ = self.child.wait();
            return;
        }
        // Direct development workers and unresponsive bootstraps still have a
        // hard termination path. Closing the bootstrap's job kills its worker.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Trusted labels for a pool of reusable `AppContainer` identities.
#[derive(Clone, Copy, Debug)]
pub struct SandboxIdentity {
    /// Short ASCII worker namespace, such as `Script` or `Preview`.
    pub namespace: &'static str,
}

/// Trusted worker entry point preserved when the sandbox re-executes its binary.
#[derive(Clone, Copy, Debug)]
pub enum SandboxMode {
    /// The binary's default worker protocol.
    Default,
    /// The extension protocol in the shared JavaScript host.
    Extension,
}

/// Re-executes the current helper binary inside an exclusively leased zero-capability
/// `AppContainer` and a kill-on-close Job Object.
///
/// The child receives only inherited standard handles and the `--sandboxed`
/// argument. `process_memory_bytes` is the exact Job Object process limit.
///
/// # Errors
/// Returns a redaction-safe platform or resource setup failure.
pub fn sandbox_bootstrap(
    identity: SandboxIdentity,
    process_memory_bytes: usize,
) -> Result<i32, String> {
    sandbox_bootstrap_with_mode(identity, process_memory_bytes, SandboxMode::Default)
}

/// Re-executes a trusted worker mode inside the same zero-capability boundary.
///
/// # Errors
/// Returns a redaction-safe platform or resource setup failure.
pub fn sandbox_bootstrap_with_mode(
    identity: SandboxIdentity,
    process_memory_bytes: usize,
    mode: SandboxMode,
) -> Result<i32, String> {
    if identity.namespace.is_empty()
        || identity.namespace.len() > 32
        || !identity
            .namespace
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric())
        || process_memory_bytes < 64 * 1024 * 1024
    {
        return Err("sandbox configuration is invalid".to_owned());
    }
    #[cfg(windows)]
    {
        windows::bootstrap(identity, process_memory_bytes, mode)
    }
    #[cfg(not(windows))]
    {
        let _ = (identity, process_memory_bytes, mode);
        Err("the helper sandbox is supported only on Windows".to_owned())
    }
}

/// Verifies that the current helper is inside both an `AppContainer` and a Job
/// Object before it reads hostile input.
///
/// # Errors
/// Returns a redaction-safe failure when either boundary is absent.
pub fn verify_current_process() -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::verify_current_process()
    }
    #[cfg(not(windows))]
    {
        Err("the helper sandbox is supported only on Windows".to_owned())
    }
}
