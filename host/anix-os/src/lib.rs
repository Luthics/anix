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
#[cfg(all(windows, target_arch = "x86", feature = "legacy-win9x"))]
mod windows_legacy;

#[cfg(all(windows, target_arch = "x86", feature = "legacy-win9x"))]
pub use windows_legacy::{LegacyWindowsAllocator, mask_legacy_float_exceptions};

/// Install the 16-byte-aligned global allocator required on 32-bit legacy Windows (Win9x/NT4).
/// Expands to nothing on all other targets and default builds.
#[cfg(all(windows, target_arch = "x86", feature = "legacy-win9x"))]
#[macro_export]
macro_rules! install_legacy_win9x_allocator {
    () => {
        #[global_allocator]
        static _ANIX_LEGACY_WIN9X_ALLOCATOR: $crate::LegacyWindowsAllocator =
            $crate::LegacyWindowsAllocator;
    };
}

/// Install the 16-byte-aligned global allocator required on 32-bit legacy Windows (Win9x/NT4).
/// Expands to nothing on all other targets and default builds.
#[cfg(not(all(windows, target_arch = "x86", feature = "legacy-win9x")))]
#[macro_export]
macro_rules! install_legacy_win9x_allocator {
    () => {};
}

/// Perform one-time process initialization required on 32-bit legacy Windows (Win9x/NT4).
/// No-op on all other targets and default builds.
#[inline]
pub fn init_legacy_win9x() {
    #[cfg(all(windows, target_arch = "x86", feature = "legacy-win9x"))]
    windows_legacy::mask_legacy_float_exceptions();
}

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

#[cfg(unix)]
pub use unix::isatty as supports_ansi;

/// Write a diagnostic with native console attributes when available.
#[cfg(unix)]
pub fn with_native_stderr_style<T>(write: impl FnOnce() -> T) -> T {
    write()
}

#[cfg(windows)]
pub use windows::{
    configure_detached_child, create_tmp_0600, current_ppid, current_uid, decode_oem_console_text,
    default_editor, default_runtime_dir, default_script_ext, discover_home_dir, ensure_dir_mode,
    exec_or_run, exit_status_code, ignore_sigpipe, is_executable_file, is_hook_masked, isatty,
    lock_file_exclusive_nonblocking, open_ctl_writer, open_interactive_tty, open_private_file,
    rename_atomic, resolve_exe_candidate, run_editor_on_tty, set_file_cloexec, supports_ansi,
    temp_dir, verify_dir_private_mode, verify_strict_owner_and_mode, with_native_stderr_style,
    write_atomic_0600,
};
