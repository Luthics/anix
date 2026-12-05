//! OS signal handling with event-driven wakeup and active child-group reaping:
//! `SIGINT` (130), `SIGTERM` (143), `SIGUSR1` (compact), `SIGUSR2` (IR JSONL snapshot) (v1.1 §§6.3 & 6.4).

use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anix_proto::exit_code::ExitCode;
use anix_proto::ir::IrStream;

use crate::platform::{IsolatedChild, ProcessGroupId, SignalBackend, WakeupHandle};

const CHILD_KILL_GRACE: Duration = Duration::from_secs(3);

/// Shared atomic signal flags, event-loop wakeup handle, and active child process-group registry.
#[derive(Debug, Clone)]
pub struct SignalState {
    pub sigint: Arc<AtomicBool>,
    pub sigterm: Arc<AtomicBool>,
    pub sigusr1: Arc<AtomicBool>,
    pub sigusr2: Arc<AtomicBool>,
    backend: Arc<SignalBackend>,
}

impl SignalState {
    /// Register signal handlers (`SIGINT`, `SIGTERM`, `SIGUSR1`, `SIGUSR2`, `SIGCHLD` on Unix;
    /// console control handler on Windows) with event-driven wakeup.
    pub fn install() -> std::io::Result<Self> {
        let sigint = Arc::new(AtomicBool::new(false));
        let sigterm = Arc::new(AtomicBool::new(false));
        let sigusr1 = Arc::new(AtomicBool::new(false));
        let sigusr2 = Arc::new(AtomicBool::new(false));

        let backend = SignalBackend::install(
            Arc::clone(&sigint),
            Arc::clone(&sigterm),
            Arc::clone(&sigusr1),
            Arc::clone(&sigusr2),
            ExitCode::SigInt.as_i32(),
        )?;

        Ok(Self {
            sigint,
            sigterm,
            sigusr1,
            sigusr2,
            backend: Arc::new(backend),
        })
    }

    /// Opaque event-loop wakeup handle signaled on any handled OS signal.
    pub fn wakeup_handle(&self) -> WakeupHandle {
        self.backend.wakeup_handle()
    }

    /// Drain pending wakeups so the handle returns to idle.
    pub fn drain_wakeup(&self) {
        self.backend.drain_wakeup();
    }

    pub fn set_active_child(&self, group: ProcessGroupId) {
        self.backend.set_active_child(group);
    }

    pub fn clear_active_child(&self) {
        self.backend.clear_active_child();
    }

    /// Check whether `SIGINT` or `SIGTERM` has been received.
    pub fn termination_exit_code(&self) -> Option<ExitCode> {
        if self.sigint.load(Ordering::SeqCst) {
            Some(ExitCode::SigInt)
        } else if self.sigterm.load(Ordering::SeqCst) {
            Some(ExitCode::SigTerm)
        } else {
            None
        }
    }

    /// Atomically consume a pending `SIGUSR1` compact request.
    pub fn take_compact_request(&self) -> bool {
        self.sigusr1.swap(false, Ordering::SeqCst)
    }

    /// Atomically consume a pending `SIGUSR2` snapshot dump request.
    pub fn take_snapshot_request(&self) -> bool {
        self.sigusr2.swap(false, Ordering::SeqCst)
    }

    /// Gracefully terminate the currently active child process group (Provider / `msh`):
    /// `SIGTERM` → wait up to 3s → `SIGKILL`.
    pub fn terminate_active_child(&self) {
        self.backend.terminate_active_child(CHILD_KILL_GRACE);
    }

    /// Gracefully terminate and reap `child`'s process group (`SIGTERM` → event-driven wait up to 3s → `SIGKILL`).
    pub fn terminate_active_child_and_wait(
        &self,
        child: &mut IsolatedChild,
    ) -> std::io::Result<ExitStatus> {
        self.backend
            .terminate_active_child_and_wait(child, CHILD_KILL_GRACE)
    }
}

/// Atomically dump the current in-memory Canonical IR JSONL snapshot on `SIGUSR2`
/// to `<temp_dir>/anix_<pid>_<epoch_ms>.ctx.jsonl` (mode `0600`) and report the path to `fd 2`.
pub fn dump_ir_snapshot(stream: &IrStream) -> std::io::Result<PathBuf> {
    let jsonl = stream
        .to_jsonl()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let path = anix_os::temp_dir().join(format!(
        "anix_{}_{}.ctx.jsonl",
        std::process::id(),
        anix_os::timestamp_epoch_ms()
    ));
    anix_os::write_atomic_0600(&path, jsonl.as_bytes())?;
    eprintln!("{}", path.display());
    Ok(path)
}
