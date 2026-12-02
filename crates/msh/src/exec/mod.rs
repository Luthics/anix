//! Cross-platform shell execution facade for `msh` (Section 7.1).
//!
//! Shared OS-agnostic policy (`ExecOptions`, `ExecOutcome`, `ExecError`), `$ANIX_CTL` `Hold`
//! emission, and idempotent Maildir completion notifications live here; OS-specific shell
//! runners live in `unix.rs` (and future `windows.rs`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anix_proto::ctl::{CtlFrame, MAX_CTL_FRAME_BYTES};
use anix_proto::maildir::{MaildirEnvelope, MaildirHeaders};
use thiserror::Error;
use uuid::Uuid;

use crate::ansi;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

pub const DEFAULT_TIMEOUT_SEC: u64 = 120;
pub const DEFAULT_HOLD_DEADLINE_SEC: u64 = 3600;
pub(crate) const PREVIEW_READ_TAIL_BYTES: u64 = 64 * 1024;
const MAX_CTL_CMD_CHARS: usize = 512;

/// Anti-hang environment variables forcefully injected into every shell child.
pub(crate) const ANTI_HANG_ENV: &[(&str, &str)] = &[
    ("NONINTERACTIVE", "1"),
    ("DEBIAN_FRONTEND", "noninteractive"),
    ("PAGER", "cat"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("TERM", "dumb"),
    ("NO_COLOR", "1"),
];

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("failed to create signal/job resources: {0}")]
    Setup(#[source] io::Error),
    #[error("failed to spawn shell: {0}")]
    Spawn(#[source] io::Error),
    #[error("failed to wait for child process: {0}")]
    Wait(#[source] io::Error),
}

/// Execution policy resolved from environment variables.
#[derive(Debug, Clone)]
pub struct ExecOptions {
    pub timeout_sec: u64,
    pub kill_on_timeout: bool,
    pub hold_deadline_sec: u64,
    pub inbox_dir: Option<PathBuf>,
    pub jobs_dir: PathBuf,
}

impl ExecOptions {
    pub fn from_env() -> Self {
        let timeout_sec = std::env::var("ANIX_EXEC_TIMEOUT_SEC")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| std::env::var("MSH_TIMEOUT_SEC").ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_TIMEOUT_SEC);
        let kill_on_timeout = std::env::var("ANIX_EXEC_KILL_ON_TIMEOUT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| std::env::var("MSH_KILL_ON_TIMEOUT").ok())
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let hold_deadline_sec = std::env::var("MSH_HOLD_DEADLINE_SEC")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_HOLD_DEADLINE_SEC);
        let inbox_dir = std::env::var("ANIX_INBOX")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let effective_timeout = if kill_on_timeout && timeout_sec == 0 {
            1
        } else {
            timeout_sec
        };
        let jobs_dir = resolve_jobs_dir();
        Self {
            timeout_sec: effective_timeout,
            kill_on_timeout,
            hold_deadline_sec,
            inbox_dir,
            jobs_dir,
        }
    }
}

/// Execution outcome returned to `msh` CLI formatter.
#[derive(Debug)]
pub enum ExecOutcome {
    /// Finished within foreground wait window.
    Completed { raw_output: Vec<u8>, exit_code: i32 },
    /// Exceeded `timeout_sec` with `kill_on_timeout = true` and was terminated.
    TimedOutKilled {
        raw_output: Vec<u8>,
        timeout_sec: u64,
    },
    /// Interrupted by `SIGINT` (130) or `SIGTERM` (143) while waiting in foreground.
    Signaled { raw_output: Vec<u8>, exit_code: i32 },
    /// Exceeded `timeout_sec` with `kill_on_timeout = false` (or `timeout_sec == 0`):
    /// process group continues running in background.
    Backgrounded {
        job_id: String,
        pid: u32,
        pgid: u32,
        log_path: PathBuf,
        exit_file: PathBuf,
        preview_bytes: Vec<u8>,
        waited_sec: u64,
        immediate: bool,
    },
}

/// Resolve `MSH_TIMEOUT_SEC` (accepts `0` for immediate background; defaults to `120`).
pub fn timeout_from_env() -> u64 {
    ExecOptions::from_env().timeout_sec
}

/// Execute `command` using the platform's isolated shell backend.
pub fn run_command_with_options(
    command: &str,
    opts: &ExecOptions,
) -> Result<ExecOutcome, ExecError> {
    #[cfg(unix)]
    {
        unix::run_command_with_options(command, opts)
    }
    #[cfg(windows)]
    {
        windows::run_command_with_options(command, opts)
    }
}

#[cfg(windows)]
pub fn run_win_watch_job(
    job_id: &str,
    exit_file: &Path,
    bg_flag: &Path,
    log_path: &Path,
    inbox_dir: &str,
    sent_flag: &Path,
    command: &str,
) -> i32 {
    windows::run_win_watch_job(
        job_id, exit_file, bg_flag, log_path, inbox_dir, sent_flag, command,
    )
}

/// Convenience wrapper preserving simple library call signature.
pub fn run_command(command: &str, timeout_sec: u64) -> Result<ExecOutcome, ExecError> {
    let mut opts = ExecOptions::from_env();
    opts.timeout_sec = if opts.kill_on_timeout && timeout_sec == 0 {
        1
    } else {
        timeout_sec
    };
    run_command_with_options(command, &opts)
}

/// Resolve job log/exit directory (`MSH_JOBS_DIR` -> `$XDG_RUNTIME_DIR/anix/jobs` -> default runtime dir).
fn resolve_jobs_dir() -> PathBuf {
    if let Ok(raw) = std::env::var("MSH_JOBS_DIR")
        && !raw.trim().is_empty()
    {
        return PathBuf::from(raw.trim());
    }
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR")
        && !rt.trim().is_empty()
    {
        return PathBuf::from(rt.trim()).join("anix/jobs");
    }
    anix_os::default_runtime_dir().join("jobs")
}

#[cfg(unix)]
pub(crate) fn ensure_jobs_dir(dir: &Path) -> io::Result<()> {
    anix_os::ensure_dir_mode(dir, 0o700)
}

/// Best-effort emit `CtlFrame::Hold` on `$ANIX_CTL` if running inside `anix` (v0.4.0).
pub(crate) fn emit_hold_ctl(job_id: &str, deadline_sec: u64, cmd: &str) {
    let Ok(ctl_path) = std::env::var("ANIX_CTL") else {
        return;
    };
    if ctl_path.trim().is_empty() {
        return;
    }

    let short_cmd = truncate_chars(cmd, MAX_CTL_CMD_CHARS);
    let mut frame = CtlFrame::Hold {
        id: job_id.to_owned(),
        deadline_sec: deadline_sec.max(1),
        label: Some(short_cmd),
    };
    let Ok(mut line) = serde_json::to_string(&frame) else {
        return;
    };
    if line.len() + 1 > MAX_CTL_FRAME_BYTES {
        frame = CtlFrame::Hold {
            id: job_id.to_owned(),
            deadline_sec: deadline_sec.max(1),
            label: Some(truncate_chars(cmd, 64)),
        };
        let Ok(smaller) = serde_json::to_string(&frame) else {
            return;
        };
        line = smaller;
        if line.len() + 1 > MAX_CTL_FRAME_BYTES {
            return;
        }
    }
    line.push('\n');

    if let Ok(mut f) = anix_os::open_ctl_writer(&ctl_path) {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

/// Atomically deliver a Maildir completion notification for a backgrounded job exactly once
/// (guarded by `create_new` on `sent_flag`), releasing the parent's `hold` lease.
pub fn deliver_reap_notify_once(
    job_id: &str,
    exit_code: i32,
    log_path: &Path,
    inbox_dir: &Path,
    sent_flag: &Path,
    cmd: &str,
) {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    if anix_os::open_private_file(&mut opts, sent_flag).is_err() {
        // Another caller already claimed delivery.
        return;
    }

    let tail = read_log_tail_text(log_path, 20, 2048);
    let short_cmd = truncate_chars(cmd, MAX_CTL_CMD_CHARS);
    let mut body = format!(
        "Background job {job_id} finished (exit_code={exit_code}, cmd=`{short_cmd}`).\nFull log: {}",
        log_path.display()
    );
    if !tail.is_empty() {
        body.push_str("\n--- tail ---\n");
        body.push_str(&tail);
    }

    let envelope = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some(format!("msh-job-{job_id}")),
            reply_to: None,
            in_reply_to: Some(job_id.to_owned()),
            from: Some("msh".into()),
            control: None,
            exit_code: Some(exit_code),
            media: Vec::new(),
        },
        body,
    };

    let _ = deliver_maildir_atomic(inbox_dir, &envelope);
}

fn deliver_maildir_atomic(dir: &Path, envelope: &MaildirEnvelope) -> io::Result<()> {
    anix_os::ensure_dir_mode(dir, 0o700)?;
    for sub in ["tmp", "new", "cur", "done"] {
        anix_os::ensure_dir_mode(&dir.join(sub), 0o700)?;
    }

    let ts_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let rand = &Uuid::new_v4().simple().to_string()[..12];
    let filename = format!("{ts_ns:020}-{pid}-{rand}.msg");
    let tmp_path = dir.join("tmp").join(&filename);
    let new_path = dir.join("new").join(&filename);

    let encoded = envelope.format();
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let mut f = anix_os::open_private_file(&mut opts, &tmp_path)?;
    f.write_all(encoded.as_bytes())?;
    f.sync_data()?;
    drop(f);
    anix_os::rename_atomic(&tmp_path, &new_path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp_path);
    })
}

fn read_log_tail_text(path: &Path, max_lines: usize, max_bytes: usize) -> String {
    let Ok(raw) = read_file_tail(path, (max_bytes as u64).saturating_mul(4).max(8192)) else {
        return String::new();
    };
    if raw.is_empty() {
        return String::new();
    }
    let probe = &raw[..raw.len().min(8192)];
    if probe.contains(&0) {
        return "[binary output; inspect log file directly]".to_owned();
    }
    let text = String::from_utf8_lossy(&raw);
    let cleaned = ansi::clean_ansi_and_cr(&text);
    let lines: Vec<&str> = cleaned.lines().collect();
    let tail_slice = if lines.len() > max_lines {
        &lines[lines.len() - max_lines..]
    } else {
        &lines[..]
    };
    let joined = tail_slice.join("\n");
    if joined.len() <= max_bytes {
        return joined;
    }
    let mut start = joined.len() - max_bytes;
    while start < joined.len() && !joined.is_char_boundary(start) {
        start += 1;
    }
    joined[start..].to_owned()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn read_file_tail(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > max_bytes {
        file.seek(SeekFrom::Start(len - max_bytes))?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(buf)
}
