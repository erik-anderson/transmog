//! Shared debugger transport for workers with distinct authenticated protocols.

use super::{
    DebugCommand, DebugEvent, MAX_DEBUG_COMMANDS, ReplyReader, Session, SessionBinding, Stopper,
};
use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

/// Why a live debugger could not reserve a worker.
#[derive(Debug, PartialEq, Eq)]
pub enum AttachError {
    /// The ownership lock is unavailable.
    Unavailable,
    /// The worker or session has stopped, or another controller owns it.
    Rejected,
    /// The worker did not accept the attachment into its bounded queue.
    Busy,
}

/// Classification supplied by the worker's protocol adapter.
pub enum WorkerReply<T> {
    /// Ordinary reply for the supervisor, including console output.
    Ordinary(T),
    /// Debugger event with the expected wire identity.
    Event(DebugEvent),
    /// Debugger frame with an invalid token or protocol version.
    Invalid,
}

/// The current controller and independent termination path of one worker.
/// The reader follows ownership changes without retaining a session or process.
#[derive(Clone)]
pub struct WorkerDebugger {
    owner: SessionBinding,
    failed: Arc<AtomicBool>,
    stop: Stopper,
}

impl WorkerDebugger {
    /// Shares the worker's failure flag and keeps only a weak process handle.
    pub fn new<P: Send + Sync + 'static>(
        initial: Option<&Arc<Session>>,
        failed: &Arc<AtomicBool>,
        process: &Arc<P>,
        terminate: fn(&P),
    ) -> Self {
        let process = Arc::downgrade(process);
        let failure = Arc::clone(failed);
        let terminating = AtomicBool::new(false);
        Self {
            owner: Arc::new(Mutex::new(initial.map_or_else(Weak::new, Arc::downgrade))),
            failed: Arc::clone(failed),
            stop: Arc::new(move || {
                // A fatal reply can mark the worker failed before waking its
                // caller. That flag alone does not mean termination has run.
                failure.store(true, Ordering::Release);
                if !terminating.swap(true, Ordering::AcqRel)
                    && let Some(process) = process.upgrade()
                {
                    terminate(&process);
                }
            }),
        }
    }

    /// Current owner, including a controller completing its final operation.
    pub fn owner(&self) -> Option<Arc<Session>> {
        self.owner.lock().ok()?.upgrade()
    }

    /// Controller still accepting work on this worker.
    pub fn live(&self) -> Option<Arc<Session>> {
        self.owner().filter(|session| !session.is_closed())
    }

    /// Retires the worker and its owner even when an attachment is still in the
    /// task queue and no reader has started. Publish failure before looking up
    /// the owner so a concurrent attachment cannot escape cleanup.
    pub fn shutdown(&self) {
        (self.stop)();
        if let Some(session) = self.owner() {
            session.stop("Debugger worker exited");
        }
    }

    /// Reserves an idle binding only if the nonblocking submission succeeds.
    /// The submission must only enqueue the session, without waiting for the worker.
    /// # Errors
    /// Rejects a failed, owned or busy worker and a closed controller.
    pub fn attach(
        &self,
        session: Arc<Session>,
        submit: impl FnOnce(Arc<Session>) -> bool,
    ) -> Result<(), AttachError> {
        // Dropping the last session reference can run application callbacks.
        // Keep both references alive until after the ownership lock is released.
        let binding = Arc::clone(&session);
        let previous;
        let mut owner = self.owner.lock().map_err(|_| AttachError::Unavailable)?;
        previous = owner.upgrade();
        if session.is_closed()
            || self.failed.load(Ordering::Acquire)
            || previous.as_ref().is_some_and(|current| !current.detached())
        {
            return Err(AttachError::Rejected);
        }
        if !submit(session) {
            return Err(AttachError::Busy);
        }
        *owner = Arc::downgrade(&binding);
        drop(owner);
        let stop = Arc::clone(&self.stop);
        binding.bind_stop(move || stop());
        Ok(())
    }

    /// Starts bounded control delivery independently of the ordinary worker queue.
    /// # Errors
    /// Returns the thread creation error if the control writer cannot start.
    pub fn bind_control(
        &self,
        session: &Arc<Session>,
        name: &'static str,
        mut write: impl FnMut(DebugCommand) -> bool + Send + 'static,
    ) -> std::io::Result<()> {
        let (sender, receiver) = mpsc::sync_channel(MAX_DEBUG_COMMANDS);
        let owner = Arc::downgrade(session);
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                for command in receiver {
                    if !write(command) {
                        if let Some(session) = owner.upgrade() {
                            session.stop("Debugger control transport closed");
                        }
                        break;
                    }
                }
            })?;
        let stop = Arc::clone(&self.stop);
        session.bind(
            move |command| sender.try_send(command).is_ok(),
            move || stop(),
        );
        Ok(())
    }
}

impl<R: std::io::Read + Send + 'static, T: Send + 'static> ReplyReader<R, T> {
    /// Filters debug events from the ordinary reply queue using the current owner.
    /// # Errors
    /// Returns an error if the reader thread cannot start.
    pub fn enable_debug(
        &mut self,
        debugger: &WorkerDebugger,
        classify: impl Fn(T) -> WorkerReply<T> + Send + 'static,
    ) -> Result<(), String> {
        let debug = debugger.clone();
        let closing = debugger.clone();
        self.enable(
            move |reply| {
                let frame = classify(reply);
                if let WorkerReply::Ordinary(reply) = frame {
                    return Ok(Some(reply));
                }
                let session = debug.owner().ok_or("Debugger owner unavailable")?;
                if let WorkerReply::Event(event) = frame
                    && session.accept(event).is_ok()
                {
                    return Ok(None);
                }
                session.stop("Debugger worker protocol failed");
                Err("Invalid debugger worker output".into())
            },
            move || closing.shutdown(),
        )
    }

    /// Idle workers block until the first attachment. Once the reader is active,
    /// check for independent debugger termination even without another task.
    pub fn next_task<U>(
        &self,
        receiver: &mpsc::Receiver<Option<U>>,
        failed: &AtomicBool,
    ) -> Option<U> {
        if !self.debugging() {
            return receiver.recv().ok().flatten();
        }
        while !failed.load(Ordering::Acquire) {
            match receiver.recv_timeout(Duration::from_millis(25)) {
                Ok(task) => return task,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        None
    }
}
