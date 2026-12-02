//! Shared Layer 0 OS abstraction primitives for `anix-core`, `anix-tools`, and `msh`.
//!
//! Keeps filesystem permissions, private temp files, executable lookup, strict-mode ownership
//! checks, file locking, interactive TTY access, process exec/replacement, and wall-clock
//! timestamps behind one clean OS boundary so higher layers stay OS-agnostic.

use std::time::{SystemTime, UNIX_EPOCH};

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

/// Standard OS stdio stream selector for `isatty` checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdStream {
    Stdin,
    Stdout,
    Stderr,
}

/// Format current UTC time as RFC 3339 (e.g. `2026-11-24T13:30:00.123Z`).
pub fn timestamp_rfc3339_utc() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

/// Return current Unix epoch time in milliseconds.
pub fn timestamp_epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(unix)]
pub use unix::{
    configure_detached_child, create_tmp_0600, current_ppid, current_uid, default_editor,
    default_runtime_dir, default_script_ext, discover_home_dir, ensure_dir_mode, exec_or_run,
    exit_status_code, ignore_sigpipe, is_executable_file, is_hook_masked, isatty,
    lock_file_exclusive_nonblocking, open_ctl_writer, open_interactive_tty, open_private_file,
    rename_atomic, resolve_exe_candidate, run_editor_on_tty, set_file_cloexec, temp_dir,
    verify_dir_private_mode, verify_strict_owner_and_mode, write_atomic_0600,
};

#[cfg(windows)]
pub use windows::{
    configure_detached_child, create_tmp_0600, current_ppid, current_uid, default_editor,
    default_runtime_dir, default_script_ext, discover_home_dir, ensure_dir_mode, exec_or_run,
    exit_status_code, ignore_sigpipe, is_executable_file, is_hook_masked, isatty,
    lock_file_exclusive_nonblocking, open_ctl_writer, open_interactive_tty, open_private_file,
    rename_atomic, resolve_exe_candidate, run_editor_on_tty, set_file_cloexec, temp_dir,
    verify_dir_private_mode, verify_strict_owner_and_mode, write_atomic_0600,
};
