//! Unix `/bin/sh` isolated process-group execution backend (`setsid`, `pidfd`/`kqueue`, self-pipe).

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{FromRawFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anix_proto::exit_code::ExitCode;
use uuid::Uuid;

use super::{
    ANTI_HANG_ENV, ExecError, ExecOptions, ExecOutcome, PREVIEW_READ_TAIL_BYTES,
    deliver_reap_notify_once, emit_hold_ctl, ensure_jobs_dir, read_file_tail,
};

// Shorter than `anix`'s 3s child grace so `msh` always escalates SIGKILL to `/bin/sh`
// cleanly before `anix` ever escalates SIGKILL to `msh`.
const KILL_GRACE_PERIOD: Duration = Duration::from_secs(2);

/// Outer POSIX shell wrapper that runs `$1` via `/bin/sh -c`, atomically writes its exit
/// status to `$2`, and when backgrounded (`$3` exists) with `$ANIX_INBOX` (`$7`), invokes
/// `msh --reap-notify` to deliver an atomic Maildir completion message releasing the `hold`.
const JOB_WRAPPER: &str = "\
/bin/sh -c \"$1\" sh; _rc=$?; \
printf '%s\\n' \"$_rc\" > \"$2.tmp\" && mv -f \"$2.tmp\" \"$2\"; \
if [ -n \"$7\" ] && [ -f \"$3\" ]; then \"$4\" --reap-notify \"$5\" \"$_rc\" \"$6\" \"$7\" \"$8\" \"$1\" >/dev/null 2>&1 || true; fi; \
exit \"$_rc\"";

static SIG_WAKE_WR: AtomicI32 = AtomicI32::new(-1);
static GOT_SIGINT: AtomicBool = AtomicBool::new(false);
static GOT_SIGTERM: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(sig: libc::c_int) {
    match sig {
        libc::SIGINT => GOT_SIGINT.store(true, Ordering::SeqCst),
        libc::SIGTERM => GOT_SIGTERM.store(true, Ordering::SeqCst),
        _ => {}
    }
    let fd = SIG_WAKE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = 1u8;
        // SAFETY: `write(2)` on a non-blocking pipe FD is async-signal-safe.
        unsafe {
            let _ = libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

struct SignalWakeup {
    rd: RawFd,
    wr: RawFd,
}

impl SignalWakeup {
    fn install() -> io::Result<Self> {
        let (rd, wr) = create_nonblock_pipe_cloexec()?;
        GOT_SIGINT.store(false, Ordering::SeqCst);
        GOT_SIGTERM.store(false, Ordering::SeqCst);
        SIG_WAKE_WR.store(wr, Ordering::SeqCst);

        // SAFETY: Installing async-signal-safe C signal handlers for SIGINT, SIGTERM, SIGCHLD.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_signal as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
            let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            let _ = libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut());
        }

        Ok(Self { rd, wr })
    }

    fn fd(&self) -> RawFd {
        self.rd
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: Non-blocking read from owned self-pipe read end.
            let n = unsafe { libc::read(self.rd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for SignalWakeup {
    fn drop(&mut self) {
        SIG_WAKE_WR.store(-1, Ordering::SeqCst);
        // SAFETY: Owned FDs closed once on drop.
        unsafe {
            libc::close(self.rd);
            libc::close(self.wr);
        }
    }
}

pub(super) fn run_command_with_options(
    command: &str,
    opts: &ExecOptions,
) -> Result<ExecOutcome, ExecError> {
    let sig = SignalWakeup::install().map_err(ExecError::Setup)?;
    ensure_jobs_dir(&opts.jobs_dir).map_err(ExecError::Setup)?;

    let job_id = format!("j_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let log_path = opts.jobs_dir.join(format!("{job_id}.log"));
    let exit_file = opts.jobs_dir.join(format!("{job_id}.exit"));
    let exit_tmp = opts.jobs_dir.join(format!("{job_id}.exit.tmp"));
    let bg_flag = opts.jobs_dir.join(format!("{job_id}.bg"));
    let sent_flag = opts.jobs_dir.join(format!("{job_id}.sent"));

    let log_file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .map_err(ExecError::Setup)?;

    let log_fd = std::os::unix::io::AsRawFd::as_raw_fd(&log_file);
    let stdout_fd = dup_cloexec(log_fd).map_err(ExecError::Setup)?;
    let stderr_fd = dup_cloexec(log_fd).map_err(|e| {
        // SAFETY: `stdout_fd` is owned by us.
        unsafe { libc::close(stdout_fd) };
        ExecError::Setup(e)
    })?;
    drop(log_file);

    // SAFETY: `stdout_fd` and `stderr_fd` are newly duplicated descriptors owned exclusively by us.
    let stdout_stdio = unsafe { Stdio::from_raw_fd(stdout_fd) };
    let stderr_stdio = unsafe { Stdio::from_raw_fd(stderr_fd) };

    // SAFETY: `getpid(2)` is always safe.
    let parent_pid = unsafe { libc::getpid() };
    let immediate_bg = opts.timeout_sec == 0 && !opts.kill_on_timeout;
    let bind_pdeathsig = opts.kill_on_timeout;

    if immediate_bg {
        let _ = fs::write(&bg_flag, b"1");
    }

    let msh_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("msh"));
    let inbox_arg = opts
        .inbox_dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(JOB_WRAPPER)
        .arg("sh")
        .arg(command)
        .arg(&exit_file)
        .arg(&bg_flag)
        .arg(&msh_exe)
        .arg(&job_id)
        .arg(&log_path)
        .arg(&inbox_arg)
        .arg(&sent_flag)
        .stdin(Stdio::null())
        .stdout(stdout_stdio)
        .stderr(stderr_stdio);

    for &(k, v) in ANTI_HANG_ENV {
        cmd.env(k, v);
    }

    if immediate_bg {
        cmd.env_remove("ANIX_OUT")
            .env_remove("ANIX_ERR")
            .env_remove("ANIX_CTL");
    }

    // SAFETY: `pre_exec` executes only async-signal-safe syscalls.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 && libc::setpgid(0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }

            if immediate_bg {
                let _ = libc::close(4);
                let _ = libc::close(5);
                let _ = libc::close(6);
            }

            #[cfg(target_os = "linux")]
            if bind_pdeathsig {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent_pid {
                    libc::_exit(1);
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = (parent_pid, bind_pdeathsig);

            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = fs::remove_file(&log_path);
            let _ = fs::remove_file(&bg_flag);
            return Err(ExecError::Spawn(err));
        }
    };
    drop(cmd);

    let child_pid = child.id();
    let child_pgid = child_pid as libc::pid_t;

    if immediate_bg {
        emit_hold_ctl(&job_id, opts.hold_deadline_sec, command);
        return Ok(ExecOutcome::Backgrounded {
            job_id,
            pid: child_pid,
            pgid: child_pid,
            log_path,
            exit_file,
            preview_bytes: Vec::new(),
            waited_sec: 0,
            immediate: true,
        });
    }

    let deadline = Instant::now() + Duration::from_secs(opts.timeout_sec);
    let mut timed_out = false;
    let mut got_sig: Option<i32> = None;

    let final_status: Option<ExitStatus> = loop {
        if let Some(st) = child.try_wait().map_err(ExecError::Wait)? {
            break Some(st);
        }
        if GOT_SIGINT.load(Ordering::SeqCst) {
            got_sig = Some(ExitCode::SigInt.as_i32());
            break Some(terminate_process_group(child_pgid, &mut child, sig.fd())?);
        }
        if GOT_SIGTERM.load(Ordering::SeqCst) {
            got_sig = Some(ExitCode::SigTerm.as_i32());
            break Some(terminate_process_group(child_pgid, &mut child, sig.fd())?);
        }
        if Instant::now() >= deadline {
            if let Some(st) = child.try_wait().map_err(ExecError::Wait)? {
                break Some(st);
            }
            timed_out = true;
            if opts.kill_on_timeout {
                break Some(terminate_process_group(child_pgid, &mut child, sig.fd())?);
            } else {
                break None;
            }
        }

        match wait_child_until(&mut child, Some(deadline), sig.fd()).map_err(ExecError::Wait)? {
            WaitOutcome::Exited(st) => break Some(st),
            WaitOutcome::SignalWakeup => {
                sig.drain();
                continue;
            }
            WaitOutcome::TimedOut => continue,
        }
    };

    if timed_out && !opts.kill_on_timeout {
        let _ = fs::write(&bg_flag, b"1");
        let preview_bytes = read_file_tail(&log_path, PREVIEW_READ_TAIL_BYTES).unwrap_or_default();
        emit_hold_ctl(&job_id, opts.hold_deadline_sec, command);
        if let Some(ref inbox_dir) = opts.inbox_dir
            && let Ok(raw_rc) = fs::read_to_string(&exit_file)
            && let Ok(rc) = raw_rc.trim().parse::<i32>()
        {
            deliver_reap_notify_once(&job_id, rc, &log_path, inbox_dir, &sent_flag, command);
        }
        return Ok(ExecOutcome::Backgrounded {
            job_id,
            pid: child_pid,
            pgid: child_pid,
            log_path,
            exit_file,
            preview_bytes,
            waited_sec: opts.timeout_sec,
            immediate: false,
        });
    }

    let raw_output = fs::read(&log_path).unwrap_or_default();
    let _ = fs::remove_file(&log_path);
    let _ = fs::remove_file(&exit_file);
    let _ = fs::remove_file(&exit_tmp);
    let _ = fs::remove_file(&bg_flag);
    let _ = fs::remove_file(&sent_flag);

    if timed_out {
        return Ok(ExecOutcome::TimedOutKilled {
            raw_output,
            timeout_sec: opts.timeout_sec,
        });
    }
    if let Some(sig_exit) = got_sig {
        return Ok(ExecOutcome::Signaled {
            raw_output,
            exit_code: sig_exit,
        });
    }

    let status = final_status.expect("completed child always has ExitStatus");
    let exit_code = if let Some(code) = status.code() {
        code
    } else if let Some(s) = status.signal() {
        128 + s
    } else {
        ExitCode::RuntimeError.as_i32()
    };

    Ok(ExecOutcome::Completed {
        raw_output,
        exit_code,
    })
}

#[derive(Debug)]
enum WaitOutcome {
    Exited(ExitStatus),
    TimedOut,
    SignalWakeup,
}

fn deadline_to_poll_ms(deadline: Option<Instant>) -> libc::c_int {
    match deadline {
        None => -1,
        Some(dl) => {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                0
            } else {
                let ms = rem.as_millis().max(1);
                ms.min(libc::c_int::MAX as u128) as libc::c_int
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn wait_child_until(
    child: &mut Child,
    deadline: Option<Instant>,
    sig_fd: RawFd,
) -> io::Result<WaitOutcome> {
    if let Some(st) = child.try_wait()? {
        return Ok(WaitOutcome::Exited(st));
    }
    let pid = child.id() as libc::pid_t;
    // SAFETY: `pidfd_open(pid, 0)` returns a pollable FD that becomes readable upon exit.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    if pidfd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(WaitOutcome::Exited(child.wait()?));
        }
        return wait_child_poll_sigfd(child, deadline, sig_fd);
    }
    let pidfd = pidfd as RawFd;
    let _ = set_cloexec(pidfd);

    // SAFETY: `epoll_create1(EPOLL_CLOEXEC)` creates an isolated kernel epoll instance.
    let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epfd < 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(pidfd) };
        return Err(err);
    }

    let mut ev_pid = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: 1,
    };
    let mut ev_sig = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: 2,
    };
    if unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, pidfd, &mut ev_pid) } < 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(epfd);
            libc::close(pidfd);
        }
        return Err(err);
    }
    let _ = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, sig_fd, &mut ev_sig) };

    let outcome = loop {
        if let Some(st) = child.try_wait()? {
            break Ok(WaitOutcome::Exited(st));
        }
        let timeout_ms = deadline_to_poll_ms(deadline);
        if timeout_ms == 0 {
            break Ok(WaitOutcome::TimedOut);
        }
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 2];
        // SAFETY: Valid writable array of 2 `epoll_event` entries.
        let n = unsafe { libc::epoll_wait(epfd, events.as_mut_ptr(), 2, timeout_ms) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                if let Some(st) = child.try_wait()? {
                    break Ok(WaitOutcome::Exited(st));
                }
                break Ok(WaitOutcome::SignalWakeup);
            }
            break Err(err);
        }
        if n == 0 {
            if let Some(st) = child.try_wait()? {
                break Ok(WaitOutcome::Exited(st));
            }
            break Ok(WaitOutcome::TimedOut);
        }
        if let Some(st) = child.try_wait()? {
            break Ok(WaitOutcome::Exited(st));
        }
        if events[..n as usize].iter().any(|e| e.u64 == 2) {
            break Ok(WaitOutcome::SignalWakeup);
        }
    };

    // SAFETY: Close kernel handles unconditionally.
    unsafe {
        libc::close(epfd);
        libc::close(pidfd);
    }
    outcome
}

#[cfg(target_os = "macos")]
fn wait_child_until(
    child: &mut Child,
    deadline: Option<Instant>,
    sig_fd: RawFd,
) -> io::Result<WaitOutcome> {
    if let Some(st) = child.try_wait()? {
        return Ok(WaitOutcome::Exited(st));
    }

    // SAFETY: `kqueue(2)` creates an isolated kernel event queue.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return wait_child_poll_sigfd(child, deadline, sig_fd);
    }
    let _ = set_cloexec(kq);

    let pid = child.id() as usize;
    let changes = [
        libc::kevent {
            ident: pid,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        },
        libc::kevent {
            ident: sig_fd as usize,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        },
    ];

    // SAFETY: Registering `EVFILT_PROC` and `EVFILT_READ` on `kq`.
    let reg_rc = unsafe {
        libc::kevent(
            kq,
            changes.as_ptr(),
            changes.len() as libc::c_int,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if reg_rc < 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(kq) };
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(WaitOutcome::Exited(child.wait()?));
        }
        return wait_child_poll_sigfd(child, deadline, sig_fd);
    }

    let outcome = loop {
        if let Some(st) = child.try_wait()? {
            break Ok(WaitOutcome::Exited(st));
        }
        let ts = match deadline {
            None => None,
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break Ok(WaitOutcome::TimedOut);
                }
                Some(libc::timespec {
                    tv_sec: rem.as_secs() as libc::time_t,
                    tv_nsec: rem.subsec_nanos() as libc::c_long,
                })
            }
        };
        let ts_ptr = ts.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
        let mut events: [libc::kevent; 2] = unsafe { std::mem::zeroed() };
        // SAFETY: Valid writable event array and optional timespec pointer.
        let n = unsafe {
            libc::kevent(
                kq,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                ts_ptr,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                if let Some(st) = child.try_wait()? {
                    break Ok(WaitOutcome::Exited(st));
                }
                break Ok(WaitOutcome::SignalWakeup);
            }
            break Err(err);
        }
        if n == 0 {
            if let Some(st) = child.try_wait()? {
                break Ok(WaitOutcome::Exited(st));
            }
            break Ok(WaitOutcome::TimedOut);
        }
        if let Some(st) = child.try_wait()? {
            break Ok(WaitOutcome::Exited(st));
        }
        if events[..n as usize]
            .iter()
            .any(|e| e.filter == libc::EVFILT_READ)
        {
            break Ok(WaitOutcome::SignalWakeup);
        }
    };

    // SAFETY: Close owned kqueue FD unconditionally.
    unsafe { libc::close(kq) };
    outcome
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn wait_child_until(
    child: &mut Child,
    deadline: Option<Instant>,
    sig_fd: RawFd,
) -> io::Result<WaitOutcome> {
    wait_child_poll_sigfd(child, deadline, sig_fd)
}

fn wait_child_poll_sigfd(
    child: &mut Child,
    deadline: Option<Instant>,
    sig_fd: RawFd,
) -> io::Result<WaitOutcome> {
    if let Some(st) = child.try_wait()? {
        return Ok(WaitOutcome::Exited(st));
    }
    let timeout_ms = deadline_to_poll_ms(deadline);
    if timeout_ms == 0 {
        return Ok(WaitOutcome::TimedOut);
    }
    let mut pfd = libc::pollfd {
        fd: sig_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: Valid single-element `pollfd`.
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if let Some(st) = child.try_wait()? {
        return Ok(WaitOutcome::Exited(st));
    }
    if rc == 0 {
        return Ok(WaitOutcome::TimedOut);
    }
    Ok(WaitOutcome::SignalWakeup)
}

fn terminate_process_group(
    pgid: libc::pid_t,
    child: &mut Child,
    sig_fd: RawFd,
) -> Result<ExitStatus, ExecError> {
    if pgid > 0 {
        // SAFETY: Sending SIGTERM to the isolated child process group `-pgid`.
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
    }
    let grace_end = Instant::now() + KILL_GRACE_PERIOD;
    let mut reaped_status: Option<ExitStatus> = None;

    loop {
        if reaped_status.is_none()
            && let Some(st) = child.try_wait().map_err(ExecError::Wait)?
        {
            reaped_status = Some(st);
        }
        if let Some(st) = reaped_status {
            // SAFETY: Signal 0 only probes whether any member remains in `-pgid`.
            if pgid <= 0 || unsafe { libc::kill(-pgid, 0) } == -1 {
                return Ok(st);
            }
            let rem = grace_end.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let wait_ms = rem.as_millis().clamp(1, 50) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd: sig_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                let _ = libc::poll(&mut pfd, 1, wait_ms);
            }
            continue;
        }
        if Instant::now() >= grace_end {
            break;
        }
        match wait_child_until(child, Some(grace_end), sig_fd).map_err(ExecError::Wait)? {
            WaitOutcome::Exited(st) => reaped_status = Some(st),
            WaitOutcome::SignalWakeup => continue,
            WaitOutcome::TimedOut => break,
        }
    }

    if pgid > 0 {
        // SAFETY: Escalate to SIGKILL for the entire isolated process group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    match reaped_status {
        Some(st) => Ok(st),
        None => child.wait().map_err(ExecError::Wait),
    }
}

fn create_nonblock_pipe_cloexec() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &fd in &fds {
        if let Err(err) = set_cloexec(fd).and_then(|()| set_nonblock(fd)) {
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(err);
        }
    }
    Ok((fds[0], fds[1]))
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: `F_SETFD(FD_CLOEXEC)` on valid FD.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblock(fd: RawFd) -> io::Result<()> {
    // SAFETY: Query and set `O_NONBLOCK` on valid FD.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn dup_cloexec(fd: RawFd) -> io::Result<RawFd> {
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates `fd` atomically with `FD_CLOEXEC`.
    let new_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if new_fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(new_fd)
    }
}
