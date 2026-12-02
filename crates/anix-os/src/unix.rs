//! Unix (Linux / macOS / BSD) implementation of `anix-os` Layer 0 primitives.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode as StdExitCode, ExitStatus, Stdio};

use uuid::Uuid;

use crate::StdStream;

pub fn discover_home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn current_uid() -> u32 {
    // SAFETY: `geteuid(2)` cannot fail.
    unsafe { libc::geteuid() }
}

pub fn current_ppid() -> u32 {
    // SAFETY: `getppid(2)` cannot fail.
    unsafe { libc::getppid() as u32 }
}

pub fn default_runtime_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/anix-{}", current_uid()))
}

pub fn temp_dir() -> PathBuf {
    PathBuf::from("/tmp")
}

pub fn exit_status_code(status: ExitStatus, fallback: i32) -> i32 {
    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        fallback
    }
}

pub fn verify_dir_private_mode(path: &Path) -> Result<(), String> {
    let mode = fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0);
    if mode != 0o700 {
        return Err(format!("has mode {mode:04o} (expected 0700)"));
    }
    Ok(())
}

pub fn default_editor() -> &'static str {
    "vi"
}

pub fn default_script_ext() -> &'static str {
    "sh"
}

pub fn isatty(stream: StdStream) -> bool {
    let fd = match stream {
        StdStream::Stdin => libc::STDIN_FILENO,
        StdStream::Stdout => libc::STDOUT_FILENO,
        StdStream::Stderr => libc::STDERR_FILENO,
    };
    // SAFETY: `isatty(3)` is safe for standard stdio descriptors.
    unsafe { libc::isatty(fd) == 1 }
}

pub fn ignore_sigpipe() {
    // SAFETY: Setting `SIGPIPE` disposition to `SIG_IGN` is standard POSIX hygiene.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

pub fn ensure_dir_mode(path: &Path, mode: u32) -> io::Result<()> {
    if !path.exists() {
        fs::create_dir_all(path)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

pub fn open_private_file(opts: &mut OpenOptions, path: &Path) -> io::Result<File> {
    opts.mode(0o600).open(path)
}

pub fn rename_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    fs::rename(src, dst)
}

pub fn write_atomic_0600(dest: &Path, content: &[u8]) -> io::Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("/tmp"));
    if !parent.exists() {
        fs::create_dir_all(parent)?;
    }
    let tmp = parent.join(format!(".tmp_{}", Uuid::new_v4()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let mut f = open_private_file(&mut opts, &tmp)?;
    f.write_all(content)?;
    f.sync_all()?;
    drop(f);
    rename_atomic(&tmp, dest).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

pub fn create_tmp_0600(prefix: &str, ext: &str) -> io::Result<(PathBuf, File)> {
    let path = PathBuf::from(format!("/tmp/{prefix}_{}.{ext}", Uuid::new_v4()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let file = open_private_file(&mut opts, &path)?;
    Ok((path, file))
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

pub fn resolve_exe_candidate(candidate: &Path) -> Option<PathBuf> {
    is_executable_file(candidate).then(|| candidate.to_path_buf())
}

pub fn is_hook_masked(path: &Path) -> bool {
    if let Ok(target) = fs::read_link(path)
        && target == Path::new("/dev/null")
    {
        return true;
    }
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == 0)
}

pub fn verify_strict_owner_and_mode(path: &Path) -> Result<(), String> {
    let Ok(meta) = fs::metadata(path) else {
        return Ok(());
    };
    let euid = current_uid();
    let uid = meta.uid();
    if uid != euid && uid != 0 {
        return Err(format!(
            "owned by uid {uid} (expected current euid {euid} or root 0)"
        ));
    }
    let mode = meta.mode();
    if (mode & 0o022) != 0 {
        return Err(format!(
            "unsafe group/world-writable permissions {:04o} (run `chmod go-w`)",
            mode & 0o7777
        ));
    }
    Ok(())
}

pub fn lock_file_exclusive_nonblocking(file: &File) -> io::Result<bool> {
    // SAFETY: `flock` on a valid open file descriptor.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Ok(true)
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

pub fn set_file_cloexec(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: Standard `fcntl(F_GETFD/F_SETFD)` on an open file descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn open_interactive_tty() -> io::Result<(File, File)> {
    let reader = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    let writer = reader.try_clone()?;
    Ok((reader, writer))
}

pub fn run_editor_on_tty(editor: &str, path: &Path) -> io::Result<ExitStatus> {
    let tty_in = OpenOptions::new().read(true).open("/dev/tty")?;
    let tty_out = OpenOptions::new().write(true).open("/dev/tty")?;
    let tty_err = OpenOptions::new().write(true).open("/dev/tty")?;
    let mut parts = editor.split_whitespace();
    let prog = parts.next().unwrap_or("vi");
    let mut cmd = Command::new(prog);
    for arg in parts {
        cmd.arg(arg);
    }
    cmd.arg(path)
        .stdin(Stdio::from(tty_in))
        .stdout(Stdio::from(tty_out))
        .stderr(Stdio::from(tty_err))
        .status()
}

pub fn exec_or_run(program: &Path, args: &[String], tool_label: &str) -> StdExitCode {
    let err = Command::new(program).args(args).exec();
    eprintln!(
        "{tool_label}: failed to exec `{}`: {err}",
        program.display()
    );
    StdExitCode::from(1)
}

/// Configure a child command to run detached from the parent session and without inheriting
/// parent side-channel FDs (`3..=9` on Unix).
pub fn configure_detached_child(cmd: &mut Command) {
    // SAFETY: `pre_exec` invokes only async-signal-safe syscalls (`setsid`, `close`).
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            for fd in 3..=9 {
                let _ = libc::close(fd);
            }
            Ok(())
        });
    }
}

/// Open `$ANIX_CTL` for writing a JSONL control frame.
pub fn open_ctl_writer(path: &str) -> io::Result<File> {
    OpenOptions::new().write(true).open(path)
}
