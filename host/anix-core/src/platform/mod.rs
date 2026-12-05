//! Cross-platform OS runtime abstraction boundary for `anix-core`.
//!
//! Isolates all OS-specific primitives (signals/self-pipe wakeup, isolated process groups /
//! Job Objects, side-channel pipes / Named Pipes, event-driven child waits, directory watchers,
//! trace FD/socket sinks, and optional Linux Landlock sandboxing) behind one clean boundary so
//! all business modules stay OS-agnostic.

use std::fmt;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::time::Instant;

#[cfg(unix)]
mod posix;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(all(unix, not(target_os = "linux")))]
mod macos;

#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{DirWatcher, PreparedSandbox};

#[cfg(all(unix, not(target_os = "linux")))]
pub use macos::{DirWatcher, PreparedSandbox};

#[cfg(windows)]
pub use windows::{
    DirWatcher, InterruptibleLineReader, IsolatedChild, JournalStream, PreparedSandbox,
    ProcessGroupId, ShellSideChannels, SignalBackend, WakeupHandle, claim_trace_fd,
    connect_journal_stream, create_shell_side_channels, drain_inherited_extra_fds,
    open_env_trace_sink, probe_side_channel_relay, read_stdin_interruptible, sleep_or_signal,
    spawn_isolated_child,
};

#[cfg(unix)]
pub use posix::{
    InterruptibleLineReader, IsolatedChild, JournalStream, ProcessGroupId, ShellSideChannels,
    SignalBackend, WakeupHandle, claim_trace_fd, connect_journal_stream,
    create_shell_side_channels, drain_inherited_extra_fds, open_env_trace_sink,
    probe_side_channel_relay, read_stdin_interruptible, sleep_or_signal, spawn_isolated_child,
};

/// Landlock sandbox enforcement policy (Section 10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxPolicy {
    #[default]
    Off,
    BestEffort,
    Strict,
}

/// Detected OS runtime capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformCapabilities {
    pub dev_fd_available: bool,
    pub pidfd_supported: bool,
    pub landlock_abi: Option<u32>,
}

/// Result of an event-driven child process wait (v1.1 §6.3).
#[derive(Debug)]
pub enum ChildWaitOutcome {
    Exited(ExitStatus),
    TimedOut,
    SignalWakeup,
}

/// Result of an event-driven, deadline-bounded line read from a child's stdout stream.
#[derive(Debug)]
pub enum ReadLineOutcome {
    Line(String),
    Eof,
    TimedOut,
    SignalWakeup,
}

/// Result of `anix --doctor` side-channel relay self-test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideChannelProbe {
    pub ok: bool,
    pub ok_message: &'static str,
    pub fail_message: &'static str,
    pub fix_hint: &'static str,
}

/// Parent-side readers for a shell child's `$ANIX_OUT`, `$ANIX_ERR`, and `$ANIX_CTL` channels.
pub struct SideChannelReaders {
    pub out: Option<Box<dyn Read + Send>>,
    pub err: Box<dyn Read + Send>,
    pub ctl: Box<dyn Read + Send>,
}

impl fmt::Debug for SideChannelReaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SideChannelReaders")
            .field("out_mounted", &self.out.is_some())
            .finish_non_exhaustive()
    }
}

/// Event-driven wait for `child` to exit, `deadline` to expire, or `wakeup` to fire.
///
/// Uses `pidfd_open + epoll` on Linux and `kqueue (EVFILT_PROC / NOTE_EXIT)` on macOS/BSD
/// with exact remaining timeout (zero fixed-interval polling, v1.1 §6.3).
pub fn wait_child_until(
    child: &mut Child,
    deadline: Option<Instant>,
    wakeup: Option<WakeupHandle>,
) -> io::Result<ChildWaitOutcome> {
    #[cfg(target_os = "linux")]
    {
        linux::wait_child_until(child, deadline, wakeup)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        macos::wait_child_until(child, deadline, wakeup)
    }
    #[cfg(windows)]
    {
        windows::wait_child_until(child, deadline, wakeup)
    }
}

/// Probe runtime capabilities cleanly without mutating process state.
pub fn probe_capabilities() -> PlatformCapabilities {
    #[cfg(target_os = "linux")]
    {
        linux::probe_capabilities()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        macos::probe_capabilities()
    }
    #[cfg(windows)]
    {
        windows::probe_capabilities()
    }
}

/// Prepare Landlock rules (if enabled) in parent process prior to spawning shell children.
pub fn prepare_sandbox(
    policy: SandboxPolicy,
    cwd: &Path,
    runtime_dir: &Path,
) -> Result<Option<PreparedSandbox>, String> {
    #[cfg(target_os = "linux")]
    {
        linux::prepare_sandbox(policy, cwd, runtime_dir)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        macos::prepare_sandbox(policy, cwd, runtime_dir)
    }
    #[cfg(windows)]
    {
        windows::prepare_sandbox(policy, cwd, runtime_dir)
    }
}

/// Apply prepared sandbox inside child `pre_exec`.
///
/// # Safety
/// Must be called after `fork()` in child process prior to `execve()`.
#[cfg(unix)]
pub(super) unsafe fn apply_prepared_sandbox_in_child(sb: &PreparedSandbox) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: Delegated to Linux Landlock syscalls in child context.
        unsafe { linux::apply_prepared_sandbox_in_child(sb) }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // SAFETY: No-op on non-Linux.
        unsafe { macos::apply_prepared_sandbox_in_child(sb) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_platform_capabilities() {
        let _caps = probe_capabilities();
        #[cfg(unix)]
        assert!(
            _caps.dev_fd_available,
            "/dev/fd must exist on POSIX platforms"
        );
        #[cfg(target_os = "linux")]
        {
            assert!(
                _caps.pidfd_supported,
                "Linux >= 5.13 should support pidfd_open"
            );
            assert!(
                _caps.landlock_abi.unwrap_or(0) >= 1,
                "Expected Landlock ABI >= 1 on Linux test host"
            );
        }
    }
}
