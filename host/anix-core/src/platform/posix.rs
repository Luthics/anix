//! Unix (Linux / macOS / BSD) backend for `anix-core`'s OS abstraction boundary.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use super::{
    ChildWaitOutcome, PreparedSandbox, ReadLineOutcome, SideChannelProbe, SideChannelReaders,
};

/// Opaque cross-platform signal wakeup handle (non-blocking self-pipe read FD on Unix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WakeupHandle(RawFd);

impl WakeupHandle {
    pub(super) fn as_raw_fd(self) -> RawFd {
        self.0
    }
}

/// Opaque cross-platform handle identifying an isolated child process tree (PGID on Unix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessGroupId(libc::pid_t);

/// A child process spawned in its own isolated process group (and `PR_SET_PDEATHSIG` on Linux).
#[derive(Debug)]
pub struct IsolatedChild {
    child: Child,
    group: ProcessGroupId,
}

impl IsolatedChild {
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn group_id(&self) -> ProcessGroupId {
        self.group
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn wait_until(
        &mut self,
        deadline: Option<Instant>,
        wakeup: Option<WakeupHandle>,
    ) -> io::Result<ChildWaitOutcome> {
        super::wait_child_until(&mut self.child, deadline, wakeup)
    }

    pub fn terminate_and_wait(&mut self, grace: Duration) -> io::Result<ExitStatus> {
        terminate_child_process_group(&mut self.child, self.group.0, grace)
    }
}

/// Spawn `cmd` in its own isolated process group (`setpgid(0, 0)` + Linux `PR_SET_PDEATHSIG`),
/// optionally applying `sandbox` in the child before `exec`.
pub fn spawn_isolated_child(
    cmd: &mut Command,
    sandbox: Option<&PreparedSandbox>,
) -> io::Result<IsolatedChild> {
    // SAFETY: `getpid(2)` is always safe.
    let parent_pid = unsafe { libc::getpid() };
    let sandbox_cloned = sandbox.cloned();

    // SAFETY: `pre_exec` invokes only async-signal-safe syscalls.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            {
                super::linux::set_pdeathsig_sigkill(parent_pid)?;
            }
            #[cfg(not(target_os = "linux"))]
            let _ = parent_pid;

            if let Some(ref sb) = sandbox_cloned {
                super::apply_prepared_sandbox_in_child(sb)?;
            }
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    let group = ProcessGroupId(child.id() as libc::pid_t);
    Ok(IsolatedChild { child, group })
}

/// Owned write ends for `$ANIX_OUT`, `$ANIX_ERR`, and `$ANIX_CTL` side-channel pipes.
///
/// Closed automatically on drop (whether `spawn_isolated` succeeds, fails, or is never called).
#[derive(Debug)]
pub struct ShellSideChannels {
    out_w: Option<RawFd>,
    err_w: Option<RawFd>,
    ctl_w: Option<RawFd>,
}

impl Drop for ShellSideChannels {
    fn drop(&mut self) {
        // SAFETY: Any remaining write descriptors are exclusively owned by `ShellSideChannels`.
        unsafe {
            if let Some(fd) = self.out_w.take() {
                libc::close(fd);
            }
            if let Some(fd) = self.err_w.take() {
                libc::close(fd);
            }
            if let Some(fd) = self.ctl_w.take() {
                libc::close(fd);
            }
        }
    }
}

/// Create parent/child side-channel pipes for `$ANIX_OUT` (optional), `$ANIX_ERR`, and `$ANIX_CTL`.
pub fn create_shell_side_channels(
    mount_anix_out: bool,
) -> io::Result<(ShellSideChannels, SideChannelReaders)> {
    let out_pipe = if mount_anix_out {
        Some(create_pipe_cloexec()?)
    } else {
        None
    };
    let (err_r, err_w) = match create_pipe_cloexec() {
        Ok(p) => p,
        Err(err) => {
            if let Some((or, ow)) = out_pipe {
                // SAFETY: Closing freshly allocated pipe descriptors on error cleanup.
                unsafe {
                    libc::close(or);
                    libc::close(ow);
                }
            }
            return Err(err);
        }
    };
    let (ctl_r, ctl_w) = match create_pipe_cloexec() {
        Ok(p) => p,
        Err(err) => {
            // SAFETY: Closing freshly allocated pipe descriptors on error cleanup.
            unsafe {
                if let Some((or, ow)) = out_pipe {
                    libc::close(or);
                    libc::close(ow);
                }
                libc::close(err_r);
                libc::close(err_w);
            }
            return Err(err);
        }
    };

    #[cfg(target_os = "linux")]
    unsafe {
        if let Some((_, out_w)) = out_pipe {
            let _ = libc::fchmod(out_w, 0o200);
        }
        let _ = libc::fchmod(err_w, 0o200);
    }

    // SAFETY: Each read FD is exclusively owned by its returned boxed `File`.
    let out_reader = out_pipe.map(|(out_r, _)| -> Box<dyn Read + Send> {
        Box::new(unsafe { File::from_raw_fd(out_r) })
    });
    let err_reader: Box<dyn Read + Send> = Box::new(unsafe { File::from_raw_fd(err_r) });
    let ctl_reader: Box<dyn Read + Send> = Box::new(unsafe { File::from_raw_fd(ctl_r) });

    let channels = ShellSideChannels {
        out_w: out_pipe.map(|(_, w)| w),
        err_w: Some(err_w),
        ctl_w: Some(ctl_w),
    };
    let readers = SideChannelReaders {
        out: out_reader,
        err: err_reader,
        ctl: ctl_reader,
    };
    Ok((channels, readers))
}

impl ShellSideChannels {
    /// Wire side channels into `command` (`ANIX_OUT`=`/dev/fd/4`, `ANIX_ERR`=`/dev/fd/5`,
    /// `ANIX_CTL`=`/dev/fd/6`), spawn in an isolated process group with optional Landlock sandbox,
    /// and immediately close parent write ends so relay threads observe EOF on child exit.
    pub fn spawn_isolated(
        self,
        mut command: Command,
        sandbox: Option<&PreparedSandbox>,
    ) -> io::Result<IsolatedChild> {
        command
            .env("ANIX_ERR", "/dev/fd/5")
            .env("ANIX_CTL", "/dev/fd/6");
        if self.out_w.is_some() {
            command.env("ANIX_OUT", "/dev/fd/4");
        } else {
            command.env_remove("ANIX_OUT");
        }

        // SAFETY: `getpid(2)` is always safe.
        let parent_pid = unsafe { libc::getpid() };
        let sandbox_cloned = sandbox.cloned();
        let out_w_opt = self.out_w;
        let err_w = self.err_w.expect("err_w always initialized");
        let ctl_w = self.ctl_w.expect("ctl_w always initialized");

        // SAFETY: `pre_exec` invokes only async-signal-safe syscalls to isolate PGID, bind FDs,
        // set Linux `PR_SET_PDEATHSIG`, and apply Landlock rules.
        unsafe {
            command.pre_exec(move || {
                if libc::setpgid(0, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }

                #[cfg(target_os = "linux")]
                {
                    super::linux::set_pdeathsig_sigkill(parent_pid)?;
                }
                #[cfg(not(target_os = "linux"))]
                let _ = parent_pid;

                let tmp_out = match out_w_opt {
                    Some(ow) => Some(dup_above_6(ow)?),
                    None => None,
                };
                let tmp_err = dup_above_6(err_w)?;
                let tmp_ctl = dup_above_6(ctl_w)?;

                if let Some(to) = tmp_out {
                    dup2_inheritable(to, 4)?;
                } else {
                    let _ = libc::close(4);
                }
                dup2_inheritable(tmp_err, 5)?;
                dup2_inheritable(tmp_ctl, 6)?;

                if let Some(ref sb) = sandbox_cloned {
                    super::apply_prepared_sandbox_in_child(sb)?;
                }

                Ok(())
            });
        }

        let spawn_res = command.spawn();
        // Close parent's pipe write ends immediately so relay threads observe EOF on child exit.
        drop(self);

        let child = spawn_res?;
        let group = ProcessGroupId(child.id() as libc::pid_t);
        Ok(IsolatedChild { child, group })
    }
}

/// Unix signal backend with non-blocking self-pipe wakeup and double-Ctrl+C child-group guard.
#[derive(Debug)]
pub struct SignalBackend {
    read_fd: RawFd,
    write_fd: RawFd,
    active_child_pgid: Arc<AtomicI32>,
}

impl Drop for SignalBackend {
    fn drop(&mut self) {
        // SAFETY: Both ends are exclusively owned by `SignalBackend`.
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

impl SignalBackend {
    pub fn install(
        sigint: Arc<AtomicBool>,
        sigterm: Arc<AtomicBool>,
        sigusr1: Arc<AtomicBool>,
        sigusr2: Arc<AtomicBool>,
        sigint_exit_code: i32,
    ) -> io::Result<Self> {
        anix_os::ignore_sigpipe();

        let (read_fd, write_fd) = create_pipe_cloexec()?;
        if let Err(err) = set_nonblocking(read_fd).and_then(|_| set_nonblocking(write_fd)) {
            // SAFETY: Close freshly allocated pipe descriptors on error cleanup.
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
            return Err(err);
        }

        let active_child_pgid = Arc::new(AtomicI32::new(0));

        // Double Ctrl+C guard (registered BEFORE flag+wakeup so 1st SIGINT triggers graceful
        // child reaping and 2nd SIGINT immediately SIGKILLs the active child PGID and exits 130).
        let sigint_force = Arc::clone(&sigint);
        let pgid_force = Arc::clone(&active_child_pgid);
        // SAFETY: Handler invokes only POSIX async-signal-safe operations (`Atomic::load`, `kill`, `_exit`).
        unsafe {
            signal_hook::low_level::register(signal_hook::consts::SIGINT, move || {
                if sigint_force.load(Ordering::SeqCst) {
                    let pgid = pgid_force.load(Ordering::SeqCst);
                    if pgid > 0 {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                    libc::_exit(sigint_exit_code);
                }
            })?;
        }

        register_flag_and_wake(signal_hook::consts::SIGINT, sigint, write_fd)?;
        register_flag_and_wake(signal_hook::consts::SIGTERM, sigterm, write_fd)?;
        register_flag_and_wake(signal_hook::consts::SIGUSR1, sigusr1, write_fd)?;
        register_flag_and_wake(signal_hook::consts::SIGUSR2, sigusr2, write_fd)?;

        // Also wake on `SIGCHLD` as a zero-poll fallback if `pidfd_open` is unavailable on old Linux.
        // SAFETY: Handler performs only a non-blocking single-byte `write(2)` (POSIX async-signal-safe).
        unsafe {
            signal_hook::low_level::register(signal_hook::consts::SIGCHLD, move || {
                let b: u8 = b'c';
                let _ = libc::write(write_fd, &b as *const u8 as *const libc::c_void, 1);
            })?;
        }

        Ok(Self {
            read_fd,
            write_fd,
            active_child_pgid,
        })
    }

    pub fn wakeup_handle(&self) -> WakeupHandle {
        WakeupHandle(self.read_fd)
    }

    pub fn drain_wakeup(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: Non-blocking read from owned self-pipe read end.
            let n = unsafe {
                libc::read(
                    self.read_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    pub fn set_active_child(&self, group: ProcessGroupId) {
        self.active_child_pgid.store(group.0, Ordering::SeqCst);
    }

    pub fn clear_active_child(&self) {
        self.active_child_pgid.store(0, Ordering::SeqCst);
    }

    pub fn terminate_active_child(&self, grace: Duration) {
        let pgid = self.active_child_pgid.swap(0, Ordering::SeqCst);
        if pgid > 0 {
            terminate_process_group(pgid, grace);
        }
    }

    pub fn terminate_active_child_and_wait(
        &self,
        child: &mut IsolatedChild,
        grace: Duration,
    ) -> io::Result<ExitStatus> {
        let pgid = self.active_child_pgid.swap(0, Ordering::SeqCst);
        let effective_pgid = if pgid > 0 { pgid } else { child.group.0 };
        terminate_child_process_group(&mut child.child, effective_pgid, grace)
    }
}

fn register_flag_and_wake(
    sig: libc::c_int,
    flag: Arc<AtomicBool>,
    write_fd: RawFd,
) -> io::Result<()> {
    // SAFETY: Handler invokes only `AtomicBool::store` and non-blocking `write(2)` (async-signal-safe).
    unsafe {
        signal_hook::low_level::register(sig, move || {
            flag.store(true, Ordering::SeqCst);
            let b: u8 = b's';
            let _ = libc::write(write_fd, &b as *const u8 as *const libc::c_void, 1);
        })?;
    }
    Ok(())
}

/// Event-driven buffered line reader over a child's `stdout` pipe (zero fixed-interval polling).
#[derive(Debug)]
pub struct InterruptibleLineReader {
    stdout: ChildStdout,
    buf: Vec<u8>,
}

impl InterruptibleLineReader {
    pub fn new(stdout: ChildStdout) -> Self {
        Self {
            stdout,
            buf: Vec::with_capacity(4096),
        }
    }

    pub fn read_line_until(
        &mut self,
        deadline: Instant,
        wakeup: WakeupHandle,
        is_interrupted: impl Fn() -> bool,
        on_wakeup: impl Fn(),
    ) -> io::Result<ReadLineOutcome> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let mut line_bytes: Vec<u8> = self.buf.drain(..=pos).collect();
                if line_bytes.last() == Some(&b'\n') {
                    line_bytes.pop();
                }
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                return Ok(ReadLineOutcome::Line(
                    String::from_utf8_lossy(&line_bytes).into_owned(),
                ));
            }

            if is_interrupted() {
                return Ok(ReadLineOutcome::SignalWakeup);
            }
            if Instant::now() >= deadline {
                return Ok(ReadLineOutcome::TimedOut);
            }

            match poll_readable_or_signal(self.stdout.as_raw_fd(), wakeup.0, Some(deadline))? {
                PollFdOutcome::TimedOut => return Ok(ReadLineOutcome::TimedOut),
                PollFdOutcome::SignalWakeup => {
                    on_wakeup();
                    return Ok(ReadLineOutcome::SignalWakeup);
                }
                PollFdOutcome::FdReady => {
                    let mut chunk = [0u8; 8192];
                    // SAFETY: `chunk` is a valid writable buffer for `read(2)`.
                    let n = unsafe {
                        libc::read(
                            self.stdout.as_raw_fd(),
                            chunk.as_mut_ptr().cast(),
                            chunk.len(),
                        )
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err);
                    }
                    if n == 0 {
                        if !self.buf.is_empty() {
                            let rem = std::mem::take(&mut self.buf);
                            return Ok(ReadLineOutcome::Line(
                                String::from_utf8_lossy(&rem).into_owned(),
                            ));
                        }
                        return Ok(ReadLineOutcome::Eof);
                    }
                    self.buf.extend_from_slice(&chunk[..n as usize]);
                }
            }
        }
    }
}

/// Read `stdin` to EOF while waking immediately on signals via `wakeup`.
pub fn read_stdin_interruptible(
    wakeup: WakeupHandle,
    is_interrupted: impl Fn() -> bool,
    on_wakeup: impl Fn(),
) -> io::Result<Vec<u8>> {
    let fd = libc::STDIN_FILENO;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if is_interrupted() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "interrupted by signal while reading stdin",
            ));
        }
        match poll_readable_or_signal(fd, wakeup.0, None)? {
            PollFdOutcome::SignalWakeup => {
                on_wakeup();
                continue;
            }
            PollFdOutcome::TimedOut => continue,
            PollFdOutcome::FdReady => {}
        }
        // SAFETY: `buf` is a valid writable buffer for `read(2)`.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    Ok(out)
}

/// Drain and immediately close any inherited readable static multi-input FDs (`fd 4..=9`),
/// skipping `skip_fd` if `--trace-fd=<N>` claimed a descriptor in that range.
pub fn drain_inherited_extra_fds(skip_fd: Option<i32>) -> Vec<(i32, String)> {
    let mut extras = Vec::new();
    for fd in 4..=9 {
        if skip_fd == Some(fd) {
            continue;
        }
        if fd_is_readable(fd) {
            let mut buf = Vec::new();
            // SAFETY: `fd` is verified open & readable; wrapping in `File` owns and closes it on drop.
            let mut file = unsafe { File::from_raw_fd(fd) };
            let _ = file.read_to_end(&mut buf);
            drop(file);
            extras.push((fd, String::from_utf8_lossy(&buf).into_owned()));
        }
    }
    extras
}

/// Claim an explicitly configured writable trace FD (`--trace-fd=<N>` / `ANIX_TRACE_FD=<N>`).
pub fn claim_trace_fd(fd: i32) -> Result<File, String> {
    if fd < 3 {
        return Err(format!("invalid trace fd `{fd}` (must be >= 3)"));
    }
    if !fd_is_writable(fd) {
        return Err(format!("trace fd `{fd}` is not open for writing"));
    }
    let _ = set_cloexec(fd);
    // SAFETY: `fd` was explicitly specified by the caller, verified open & writable, and claimed once.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Optional platform environment-configured trace sink (used by Windows `ANIX_TRACE_PIPE`; unused on Unix).
pub fn open_env_trace_sink() -> Option<File> {
    None
}

/// Connected local journal socket stream (Unix domain socket on POSIX).
#[derive(Debug)]
pub struct JournalStream(UnixStream);

impl Write for JournalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Connect to `$XDG_RUNTIME_DIR/anix/journal.sock` if present.
pub fn connect_journal_stream(path: &Path, write_timeout: Duration) -> Option<JournalStream> {
    if !path.exists() {
        return None;
    }
    let stream = UnixStream::connect(path).ok()?;
    let _ = stream.set_write_timeout(Some(write_timeout));
    Some(JournalStream(stream))
}

/// Probe `/dev/fd` mount and anonymous pipe relay round-trip for `anix --doctor`.
pub fn probe_side_channel_relay() -> SideChannelProbe {
    let ok = (|| {
        if !dev_fd_available() {
            return false;
        }
        let Ok((r_fd, w_fd)) = create_pipe_cloexec() else {
            return false;
        };

        let dev_fd_path = format!("/dev/fd/{w_fd}");
        let write_ok = OpenOptions::new()
            .write(true)
            .open(&dev_fd_path)
            .and_then(|mut f| f.write_all(b"anix-doctor-ok"))
            .is_ok();

        // SAFETY: Close original pipe write end so reader sees EOF.
        unsafe {
            libc::close(w_fd);
        }

        // SAFETY: `r_fd` is exclusively owned by this check.
        let mut reader = unsafe { File::from_raw_fd(r_fd) };
        let mut buf = Vec::new();
        let read_ok = reader.read_to_end(&mut buf).is_ok();

        write_ok && read_ok && buf == b"anix-doctor-ok"
    })();

    SideChannelProbe {
        ok,
        ok_message: "/dev/fd mount and anonymous pipe relay operational",
        fail_message: "/dev/fd mount or anonymous pipe relay failed",
        fix_hint: "ensure fdescfs (/dev/fd) or procfs (/proc/self/fd -> /dev/fd) is mounted",
    }
}

/// Sleep up to `duration` using kernel `poll(2)` on `wakeup` (zero fixed-interval polling).
/// Returns `true` if woken early by a signal.
pub fn sleep_or_signal(duration: Duration, wakeup: WakeupHandle) -> bool {
    let deadline = Instant::now() + duration;
    let timeout_ms = deadline_to_poll_ms(Some(deadline));
    if timeout_ms == 0 {
        return false;
    }
    let mut pfd = libc::pollfd {
        fd: wakeup.0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: Valid single-element pollfd slice.
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc > 0 {
        return true;
    }
    if rc == 0 {
        return false;
    }
    io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
}

/// Check whether `/dev/fd` is mounted and accessible (Section 10.3).
pub(super) fn dev_fd_available() -> bool {
    Path::new("/dev/fd").is_dir()
}

/// Set `FD_CLOEXEC` on an open file descriptor.
pub(super) fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: Standard `fcntl(F_GETFD/F_SETFD)` on an open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Convert an optional deadline into exact `poll(2)`/`epoll_wait(2)` timeout milliseconds
/// (`-1` for infinite wait, `0` when already expired).
pub(super) fn deadline_to_poll_ms(deadline: Option<Instant>) -> libc::c_int {
    match deadline {
        None => -1,
        Some(dl) => {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                0
            } else {
                // Round up sub-millisecond remainders to 1ms to avoid busy spin before deadline.
                let ms = rem.as_millis();
                if ms == 0 {
                    1
                } else {
                    ms.min(libc::c_int::MAX as u128) as libc::c_int
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollFdOutcome {
    FdReady,
    SignalWakeup,
    TimedOut,
}

fn fd_is_writable(fd: RawFd) -> bool {
    // SAFETY: `F_GETFL` is read-only and returns -1/EBADF if `fd` is closed.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return false;
    }
    let mode = flags & libc::O_ACCMODE;
    mode == libc::O_WRONLY || mode == libc::O_RDWR
}

fn fd_is_readable(fd: RawFd) -> bool {
    // SAFETY: `F_GETFL` is read-only and returns -1/EBADF if `fd` is closed.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return false;
    }
    let mode = flags & libc::O_ACCMODE;
    mode == libc::O_RDONLY || mode == libc::O_RDWR
}

fn clear_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: Standard `fcntl(F_GETFD/F_SETFD)` on an open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: Standard `fcntl(F_GETFL/F_SETFL)` on an open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn poll_readable_or_signal(
    fd: RawFd,
    sig_fd: RawFd,
    deadline: Option<Instant>,
) -> io::Result<PollFdOutcome> {
    loop {
        let timeout_ms = deadline_to_poll_ms(deadline);
        if timeout_ms == 0 {
            return Ok(PollFdOutcome::TimedOut);
        }
        let mut pfds = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sig_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `pfds` points to 2 initialized `pollfd` entries.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(PollFdOutcome::SignalWakeup);
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(PollFdOutcome::TimedOut);
        }
        if pfds[1].revents != 0 {
            return Ok(PollFdOutcome::SignalWakeup);
        }
        if pfds[0].revents != 0 {
            return Ok(PollFdOutcome::FdReady);
        }
    }
}

fn create_pipe_cloexec() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-int buffer for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if let Err(err) = set_cloexec(fds[0]).and_then(|_| set_cloexec(fds[1])) {
        // SAFETY: Both descriptors are open pipe ends owned by this function.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err(err);
    }
    Ok((fds[0], fds[1]))
}

fn dup_above_6(fd: RawFd) -> io::Result<RawFd> {
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates `fd` to the lowest unused FD >= 7 with CLOEXEC.
    let new_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 7) };
    if new_fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(new_fd)
    }
}

fn dup2_inheritable(src: RawFd, dst: RawFd) -> io::Result<()> {
    // SAFETY: `dup2` atomically duplicates `src` onto `dst` with `FD_CLOEXEC` cleared when `src != dst`.
    if unsafe { libc::dup2(src, dst) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if src == dst {
        clear_cloexec(dst)?;
    }
    Ok(())
}

fn terminate_child_process_group(
    child: &mut Child,
    pgid: libc::pid_t,
    grace: Duration,
) -> io::Result<ExitStatus> {
    if pgid > 0 {
        // SAFETY: Signalling isolated child process group `-pgid`.
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + grace;
    let reaped_status = match super::wait_child_until(child, Some(deadline), None)? {
        ChildWaitOutcome::Exited(st) => Some(st),
        ChildWaitOutcome::TimedOut | ChildWaitOutcome::SignalWakeup => child.try_wait()?,
    };

    if let Some(st) = reaped_status {
        // Fast path: if no other process survives in `-pgid`, return immediately.
        // SAFETY: Signal 0 probes whether any live member remains in `-pgid`.
        if pgid <= 0 || unsafe { libc::kill(-pgid, 0) } == -1 {
            return Ok(st);
        }
        // Orphaned grandchildren survived after the direct child exited: wait out remaining grace
        // then escalate to `SIGKILL` to avoid leaking background members.
        let rem = deadline.saturating_duration_since(Instant::now());
        if !rem.is_zero() {
            let step = rem.min(Duration::from_millis(100));
            while Instant::now() < deadline {
                // SAFETY: Signal 0 checks whether any member remains in `-pgid`.
                if unsafe { libc::kill(-pgid, 0) } == -1 {
                    return Ok(st);
                }
                let wait_ms = deadline_to_poll_ms(Some((Instant::now() + step).min(deadline)));
                if wait_ms <= 0 {
                    break;
                }
                // SAFETY: `poll` with null fds / 0 nfds acts as a POSIX millisecond timer.
                unsafe {
                    libc::poll(std::ptr::null_mut(), 0, wait_ms);
                }
            }
        }
        // SAFETY: Escalate to `SIGKILL` for any remaining members of `-pgid`.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
        return Ok(st);
    }

    if pgid > 0 {
        // SAFETY: Escalate to `SIGKILL` for any remaining members of `-pgid`.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    child.wait()
}

fn terminate_process_group(pgid: libc::pid_t, grace: Duration) {
    if pgid <= 0 {
        return;
    }
    // SAFETY: Signalling isolated child process group `-pgid`.
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        // SAFETY: Signal 0 checks whether any process remains in the group.
        if unsafe { libc::kill(-pgid, 0) } == -1 {
            return;
        }
        let step = Duration::from_millis(50);
        let wait_ms = deadline_to_poll_ms(Some((Instant::now() + step).min(deadline)));
        if wait_ms <= 0 {
            break;
        }
        // SAFETY: `poll` with null fds / 0 nfds acts as a POSIX millisecond timer.
        unsafe {
            libc::poll(std::ptr::null_mut(), 0, wait_ms);
        }
    }
    // SAFETY: Escalate to `SIGKILL` for any remaining members of `-pgid`.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}
