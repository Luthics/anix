//! Native Windows runtime implementation of `anix-core` platform primitives
//! (`WinJob`, `WaitForMultipleObjects`, `FindFirstChangeNotificationW`,
//! `SetConsoleCtrlHandler`, Named Pipes for side channels & trace, and
//! event-driven child stdout/stdin readers).

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use uuid::Uuid;
use windows_sys::Win32::Foundation::{
    BOOL, CloseHandle, ERROR_BROKEN_PIPE, ERROR_CALL_NOT_IMPLEMENTED, ERROR_NO_DATA,
    ERROR_NOT_SUPPORTED, ERROR_PIPE_CONNECTED, FALSE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FindCloseChangeNotification,
    FindFirstChangeNotificationW, FindNextChangeNotification, PIPE_ACCESS_INBOUND, ReadFile,
};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, CreatePipe, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CreateEventW, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, ResetEvent, SetEvent, TerminateProcess, WaitForMultipleObjects,
    WaitForSingleObject,
};

use super::{
    ChildWaitOutcome, PlatformCapabilities, ReadLineOutcome, SandboxPolicy, SideChannelProbe,
    SideChannelReaders,
};

#[derive(Debug, Clone, Copy)]
pub struct WakeupHandle(pub(crate) isize);

#[derive(Debug, Clone)]
pub struct ProcessGroupId {
    pub pid: u32,
    pub job: Option<Arc<WinJob>>,
}

pub fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

pub fn probe_capabilities() -> PlatformCapabilities {
    PlatformCapabilities {
        dev_fd_available: false,
        pidfd_supported: false,
        landlock_abi: None,
    }
}

#[derive(Debug, Clone)]
pub struct PreparedSandbox;

pub fn prepare_sandbox(
    policy: SandboxPolicy,
    _cwd: &Path,
    _runtime_dir: &Path,
) -> Result<Option<PreparedSandbox>, String> {
    match policy {
        SandboxPolicy::Off => Ok(None),
        SandboxPolicy::Strict => {
            Err("Landlock LSM sandbox is only supported on Linux >= 5.13 (--sandbox=strict)".into())
        }
        SandboxPolicy::BestEffort => {
            eprintln!(
                "anix: warning: Landlock LSM is unavailable on Windows; running without kernel sandbox"
            );
            Ok(None)
        }
    }
}

/// Owned Win32 manual-reset Event handle used for zero-polling signal wakeups.
#[derive(Debug)]
pub struct WinEvent {
    handle: isize,
}

impl WinEvent {
    pub fn new_manual_reset() -> io::Result<Self> {
        // SAFETY: Creating an unnamed manual-reset Win32 Event object.
        let h = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle: h as isize })
    }

    pub fn raw(&self) -> WakeupHandle {
        WakeupHandle(self.handle)
    }

    pub fn signal(&self) {
        // SAFETY: Valid owned Win32 Event handle.
        unsafe {
            let _ = SetEvent(self.handle as HANDLE);
        }
    }

    pub fn reset(&self) {
        // SAFETY: Valid owned Win32 Event handle.
        unsafe {
            let _ = ResetEvent(self.handle as HANDLE);
        }
    }
}

impl Drop for WinEvent {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: Closing owned Win32 Event handle once.
            unsafe {
                CloseHandle(self.handle as HANDLE);
            }
        }
    }
}

/// Owned Win32 Job Object handle for clean process-tree lifecycle management.
#[derive(Debug)]
pub struct WinJob {
    handle: isize,
}

impl WinJob {
    pub fn create(kill_on_close: bool) -> io::Result<Self> {
        // SAFETY: Creating an unnamed Win32 Job Object.
        let h = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        if kill_on_close {
            // SAFETY: Zeroed `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` struct.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: Setting extended limit flags on owned Job Object.
            let ok = unsafe {
                SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                // SAFETY: Closing freshly created Job Object on error.
                unsafe {
                    CloseHandle(h);
                }
                return Err(err);
            }
        }
        Ok(Self { handle: h as isize })
    }

    pub fn assign_child(&self, child: &Child) -> io::Result<()> {
        let h = child.as_raw_handle() as HANDLE;
        // SAFETY: Assigning live child process handle to owned Job Object.
        if unsafe { AssignProcessToJobObject(self.handle as HANDLE, h) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn terminate(&self, exit_code: u32) {
        // SAFETY: Terminating all processes within owned Job Object.
        unsafe {
            let _ = TerminateJobObject(self.handle as HANDLE, exit_code);
        }
    }
}

impl Drop for WinJob {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: Closing owned Job Object handle once.
            unsafe {
                CloseHandle(self.handle as HANDLE);
            }
        }
    }
}

pub fn deadline_to_wait_ms(deadline: Option<Instant>) -> u32 {
    match deadline {
        None => INFINITE,
        Some(dl) => {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                0
            } else {
                rem.as_millis().max(1).min((INFINITE - 1) as u128) as u32
            }
        }
    }
}

/// Child process spawned in its own Windows process group and Job Object.
#[derive(Debug)]
pub struct IsolatedChild {
    child: Child,
    job: Option<Arc<WinJob>>,
    side_guard: Option<SideChannelGuard>,
}

impl IsolatedChild {
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn group_id(&self) -> ProcessGroupId {
        ProcessGroupId {
            pid: self.child.id(),
            job: self.job.clone(),
        }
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
        let st = self.child.try_wait()?;
        if st.is_some() {
            self.side_guard.take();
        }
        Ok(st)
    }

    pub fn wait_until(
        &mut self,
        deadline: Option<Instant>,
        wakeup: Option<WakeupHandle>,
    ) -> io::Result<ChildWaitOutcome> {
        let out = wait_child_until(&mut self.child, deadline, wakeup)?;
        if matches!(out, ChildWaitOutcome::Exited(_)) {
            self.side_guard.take();
        }
        Ok(out)
    }

    pub fn terminate_and_wait(&mut self, _grace: Duration) -> io::Result<ExitStatus> {
        let st = terminate_child(&mut self.child, self.job.as_deref())?;
        self.side_guard.take();
        Ok(st)
    }
}

/// Spawn `cmd` in its own Windows process group + Job Object (`KILL_ON_JOB_CLOSE`).
pub fn spawn_isolated_child(
    cmd: &mut Command,
    _sandbox: Option<&PreparedSandbox>,
) -> io::Result<IsolatedChild> {
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    let child = cmd.spawn()?;
    let job = WinJob::create(true).ok().map(Arc::new);
    if let Some(ref j) = job {
        let _ = j.assign_child(&child);
    }
    Ok(IsolatedChild {
        child,
        job,
        side_guard: None,
    })
}

#[derive(Debug)]
struct SideChannelGuard {
    stop_flag: Arc<AtomicBool>,
    pipe_names: Vec<String>,
    temp_files: Vec<std::path::PathBuf>,
    temp_threads: Vec<JoinHandle<()>>,
    pipe_done: Vec<mpsc::Receiver<()>>,
}

impl Drop for SideChannelGuard {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        for name in &self.pipe_names {
            wake_named_pipe_server(name);
        }
        // Temp-file relays exit within <=25ms once `stop_flag` is set; join to guarantee full drain.
        for th in self.temp_threads.drain(..) {
            let _ = th.join();
        }
        // Named Pipe relays exit immediately when no client holds an open handle; bound wait so a
        // detached grandchild keeping `$env:ANIX_CTL` open cannot hang the parent forever.
        let pipe_deadline = Instant::now() + Duration::from_millis(300);
        for rx in self.pipe_done.drain(..) {
            let rem = pipe_deadline.saturating_duration_since(Instant::now());
            if !rem.is_zero() {
                let _ = rx.recv_timeout(rem);
            }
        }
        for path in self.temp_files.drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Owned side-channel relays for `$ANIX_OUT` (temp file), `$ANIX_ERR` (temp file),
/// and `$ANIX_CTL` (Named Pipe, or temp file fallback on Win9x).
#[derive(Debug)]
pub struct ShellSideChannels {
    out_path: Option<std::path::PathBuf>,
    err_path: std::path::PathBuf,
    ctl_path: std::path::PathBuf,
    guard: SideChannelGuard,
}

fn create_anon_pipe() -> io::Result<(File, File)> {
    let mut read_h: HANDLE = ptr::null_mut();
    let mut write_h: HANDLE = ptr::null_mut();
    // SAFETY: Creating an anonymous pipe with non-inherited handles.
    if unsafe { CreatePipe(&mut read_h, &mut write_h, ptr::null(), 65536) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Exclusively transferring newly created pipe handles to `File`.
    let r = unsafe { File::from_raw_handle(read_h as RawHandle) };
    // SAFETY: Exclusively transferring newly created pipe handles to `File`.
    let w = unsafe { File::from_raw_handle(write_h as RawHandle) };
    Ok((r, w))
}

fn spawn_temp_file_relay(
    label: &str,
    stop_flag: &Arc<AtomicBool>,
) -> io::Result<(std::path::PathBuf, Box<dyn Read + Send>, JoinHandle<()>)> {
    let (path, file) = anix_os::create_tmp_0600(&format!("anix_{label}"), "tmp")?;
    drop(file);
    let (r_file, mut w_file) = match create_anon_pipe() {
        Ok(pipe) => pipe,
        Err(err) => {
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
    };
    let stop = Arc::clone(stop_flag);
    let path_clone = path.clone();
    let th = thread::spawn(move || {
        use std::io::{Seek, SeekFrom};

        let mut offset = 0u64;
        let mut buf = [0u8; 8192];
        let mut drain_once = |offset: &mut u64| {
            if let Ok(mut f) = OpenOptions::new().read(true).open(&path_clone) {
                // Reset offset if a command truncated the file (e.g. repeated `Set-Content` / `>`).
                if let Ok(meta) = f.metadata()
                    && meta.len() < *offset
                {
                    *offset = 0;
                }
                if f.seek(SeekFrom::Start(*offset)).is_ok() {
                    while let Ok(n) = f.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        *offset = offset.saturating_add(n as u64);
                        let _ = w_file.write_all(&buf[..n]);
                    }
                }
            }
        };
        loop {
            drain_once(&mut offset);
            if stop.load(Ordering::Acquire) {
                // Final drain after child exit.
                drain_once(&mut offset);
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        drop(w_file);
    });
    Ok((path, Box::new(r_file), th))
}

fn create_inbound_pipe_instance(wide_name: &[u16]) -> HANDLE {
    // SAFETY: Creating an inbound byte-mode Win32 Named Pipe instance.
    unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_INBOUND,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            0,
            65536,
            0,
            ptr::null(),
        )
    }
}

fn spawn_pipe_relay(
    label: &str,
    stop_flag: &Arc<AtomicBool>,
) -> io::Result<(String, Box<dyn Read + Send>, mpsc::Receiver<()>)> {
    let pipe_name = format!(
        r"\\.\pipe\anix-{label}-{}-{}",
        std::process::id(),
        Uuid::new_v4().simple()
    );
    let wide = to_wide_null(OsStr::new(&pipe_name));
    let first_pipe = create_inbound_pipe_instance(&wide);
    if first_pipe == INVALID_HANDLE_VALUE || first_pipe.is_null() {
        return Err(io::Error::last_os_error());
    }
    let first_raw = first_pipe as isize;
    let (r_file, mut w_file) = match create_anon_pipe() {
        Ok(p) => p,
        Err(err) => {
            // SAFETY: Closing freshly created pipe instance on error.
            unsafe {
                CloseHandle(first_pipe);
            }
            return Err(err);
        }
    };
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let stop = Arc::clone(stop_flag);
    let name_clone = pipe_name.clone();
    thread::spawn(move || {
        serve_inbound_named_pipe_with_first(
            Some(first_raw as HANDLE),
            &name_clone,
            &stop,
            |bytes| {
                let _ = w_file.write_all(bytes);
            },
        );
        drop(w_file);
        let _ = done_tx.send(());
    });
    Ok((pipe_name, Box::new(r_file), done_rx))
}

pub fn create_shell_side_channels(
    mount_anix_out: bool,
) -> io::Result<(ShellSideChannels, SideChannelReaders)> {
    let mut guard = SideChannelGuard {
        stop_flag: Arc::new(AtomicBool::new(false)),
        pipe_names: Vec::new(),
        temp_files: Vec::new(),
        temp_threads: Vec::new(),
        pipe_done: Vec::new(),
    };

    let (out_path, out_reader) = if mount_anix_out {
        let (path, reader, th) = spawn_temp_file_relay("out", &guard.stop_flag)?;
        guard.temp_files.push(path.clone());
        guard.temp_threads.push(th);
        (Some(path), Some(reader))
    } else {
        (None, None)
    };

    let (err_path, err_reader, err_th) = spawn_temp_file_relay("err", &guard.stop_flag)?;
    guard.temp_files.push(err_path.clone());
    guard.temp_threads.push(err_th);

    let (ctl_path, ctl_reader) = match spawn_pipe_relay("ctl", &guard.stop_flag) {
        Ok((name, reader, done_rx)) => {
            let path = std::path::PathBuf::from(&name);
            guard.pipe_names.push(name);
            guard.pipe_done.push(done_rx);
            (path, reader)
        }
        Err(err)
            if matches!(
                err.raw_os_error().map(|code| code as u32),
                Some(ERROR_CALL_NOT_IMPLEMENTED | ERROR_NOT_SUPPORTED)
            ) =>
        {
            // Windows 9x has no named pipe server. Relay the same control frames from a temp file.
            let (path, reader, th) = spawn_temp_file_relay("ctl", &guard.stop_flag)?;
            guard.temp_files.push(path.clone());
            guard.temp_threads.push(th);
            (path, reader)
        }
        Err(err) => return Err(err),
    };

    let channels = ShellSideChannels {
        out_path,
        err_path,
        ctl_path,
        guard,
    };
    let readers = SideChannelReaders {
        out: out_reader,
        err: err_reader,
        ctl: ctl_reader,
    };
    Ok((channels, readers))
}

impl ShellSideChannels {
    pub fn spawn_isolated(
        self,
        mut command: Command,
        sandbox: Option<&PreparedSandbox>,
    ) -> io::Result<IsolatedChild> {
        command
            .env("ANIX_ERR", &self.err_path)
            .env("ANIX_CTL", &self.ctl_path);
        if let Some(ref out) = self.out_path {
            command.env("ANIX_OUT", out);
        } else {
            command.env_remove("ANIX_OUT");
        }

        let mut isolated = spawn_isolated_child(&mut command, sandbox)?;
        isolated.side_guard = Some(self.guard);
        Ok(isolated)
    }
}

static CTRL_EVENT_HANDLE: AtomicIsize = AtomicIsize::new(0);
static CTRL_SIGINT_FLAG: AtomicBool = AtomicBool::new(false);
static CTRL_ACTIVE_PID: AtomicU32 = AtomicU32::new(0);
static CTRL_EXIT_CODE: AtomicU32 = AtomicU32::new(130);
static CTRL_INSTALLED: AtomicBool = AtomicBool::new(false);

struct CtrlHandlerSlots {
    sigint: Option<Arc<AtomicBool>>,
    sigterm: Option<Arc<AtomicBool>>,
    active_job: Option<Arc<WinJob>>,
}

static CTRL_SLOTS: Mutex<CtrlHandlerSlots> = Mutex::new(CtrlHandlerSlots {
    sigint: None,
    sigterm: None,
    active_job: None,
});

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => {
            if CTRL_SIGINT_FLAG.swap(true, Ordering::SeqCst) {
                let code = CTRL_EXIT_CODE.load(Ordering::SeqCst);
                if let Ok(guard) = CTRL_SLOTS.try_lock()
                    && let Some(ref job) = guard.active_job
                {
                    job.terminate(code);
                }
                let pid = CTRL_ACTIVE_PID.load(Ordering::SeqCst);
                if pid > 0 {
                    terminate_pid(pid);
                }
                std::process::exit(code as i32);
            }
            if let Ok(guard) = CTRL_SLOTS.try_lock()
                && let Some(ref flag) = guard.sigint
            {
                flag.store(true, Ordering::SeqCst);
            }
            let h = CTRL_EVENT_HANDLE.load(Ordering::SeqCst);
            if h != 0 {
                // SAFETY: Valid Win32 Event handle stored while `SignalBackend` is alive.
                unsafe {
                    let _ = SetEvent(h as HANDLE);
                }
            }
            TRUE
        }
        CTRL_CLOSE_EVENT => {
            if let Ok(guard) = CTRL_SLOTS.try_lock()
                && let Some(ref flag) = guard.sigterm
            {
                flag.store(true, Ordering::SeqCst);
            }
            let h = CTRL_EVENT_HANDLE.load(Ordering::SeqCst);
            if h != 0 {
                // SAFETY: Valid Win32 Event handle stored while `SignalBackend` is alive.
                unsafe {
                    let _ = SetEvent(h as HANDLE);
                }
            }
            TRUE
        }
        _ => FALSE,
    }
}

/// Windows signal backend using `SetConsoleCtrlHandler` + a manual-reset `WinEvent`.
#[derive(Debug)]
pub struct SignalBackend {
    event: WinEvent,
    active_child: Mutex<Option<ProcessGroupId>>,
}

impl Drop for SignalBackend {
    fn drop(&mut self) {
        CTRL_EVENT_HANDLE.store(0, Ordering::SeqCst);
        CTRL_ACTIVE_PID.store(0, Ordering::SeqCst);
        if let Ok(mut guard) = CTRL_SLOTS.lock() {
            guard.sigint = None;
            guard.sigterm = None;
            guard.active_job = None;
        }
    }
}

impl SignalBackend {
    pub fn install(
        sigint: Arc<AtomicBool>,
        sigterm: Arc<AtomicBool>,
        _sigusr1: Arc<AtomicBool>,
        _sigusr2: Arc<AtomicBool>,
        sigint_exit_code: i32,
    ) -> io::Result<Self> {
        let event = WinEvent::new_manual_reset()?;
        CTRL_SIGINT_FLAG.store(false, Ordering::SeqCst);
        CTRL_EXIT_CODE.store(sigint_exit_code as u32, Ordering::SeqCst);
        CTRL_EVENT_HANDLE.store(event.raw().0, Ordering::SeqCst);
        if let Ok(mut guard) = CTRL_SLOTS.lock() {
            guard.sigint = Some(sigint);
            guard.sigterm = Some(sigterm);
            guard.active_job = None;
        }
        if !CTRL_INSTALLED.swap(true, Ordering::SeqCst) {
            // SAFETY: Registering static `extern "system"` console control handler.
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), TRUE);
            }
        }
        Ok(Self {
            event,
            active_child: Mutex::new(None),
        })
    }

    pub fn wakeup_handle(&self) -> WakeupHandle {
        self.event.raw()
    }

    pub fn drain_wakeup(&self) {
        self.event.reset();
    }

    pub fn set_active_child(&self, group: ProcessGroupId) {
        CTRL_ACTIVE_PID.store(group.pid, Ordering::SeqCst);
        if let Ok(mut guard) = CTRL_SLOTS.lock() {
            guard.active_job = group.job.clone();
        }
        if let Ok(mut guard) = self.active_child.lock() {
            *guard = Some(group);
        }
    }

    pub fn clear_active_child(&self) {
        CTRL_ACTIVE_PID.store(0, Ordering::SeqCst);
        if let Ok(mut guard) = CTRL_SLOTS.lock() {
            guard.active_job = None;
        }
        if let Ok(mut guard) = self.active_child.lock() {
            *guard = None;
        }
    }

    pub fn terminate_active_child(&self, _grace: Duration) {
        CTRL_ACTIVE_PID.store(0, Ordering::SeqCst);
        if let Ok(mut guard) = CTRL_SLOTS.lock() {
            guard.active_job = None;
        }
        let group = self.active_child.lock().ok().and_then(|mut g| g.take());
        if let Some(g) = group {
            if let Some(ref j) = g.job {
                j.terminate(1);
            }
            terminate_pid(g.pid);
        }
    }

    pub fn terminate_active_child_and_wait(
        &self,
        child: &mut IsolatedChild,
        grace: Duration,
    ) -> io::Result<ExitStatus> {
        self.clear_active_child();
        child.terminate_and_wait(grace)
    }
}

/// Event-driven buffered line reader over a child's `stdout` pipe on Windows.
#[derive(Debug)]
pub struct InterruptibleLineReader {
    rx: mpsc::Receiver<io::Result<Vec<u8>>>,
    data_event: Arc<WinEvent>,
    buf: Vec<u8>,
    eof: bool,
}

impl InterruptibleLineReader {
    pub fn new(mut stdout: ChildStdout) -> Self {
        let (tx, rx) = mpsc::channel();
        let data_event = Arc::new(WinEvent::new_manual_reset().expect("create WinEvent"));
        let ev_bg = Arc::clone(&data_event);
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => {
                        let _ = tx.send(Ok(Vec::new()));
                        ev_bg.signal();
                        break;
                    }
                    Ok(n) => {
                        if tx.send(Ok(chunk[..n].to_vec())).is_err() {
                            break;
                        }
                        ev_bg.signal();
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        ev_bg.signal();
                        break;
                    }
                }
            }
        });
        Self {
            rx,
            data_event,
            buf: Vec::with_capacity(4096),
            eof: false,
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

            if self.eof {
                if !self.buf.is_empty() {
                    let rem = std::mem::take(&mut self.buf);
                    return Ok(ReadLineOutcome::Line(
                        String::from_utf8_lossy(&rem).into_owned(),
                    ));
                }
                return Ok(ReadLineOutcome::Eof);
            }

            while let Ok(item) = self.rx.try_recv() {
                match item {
                    Ok(bytes) if bytes.is_empty() => {
                        self.eof = true;
                        break;
                    }
                    Ok(bytes) => self.buf.extend_from_slice(&bytes),
                    Err(err) => return Err(err),
                }
            }
            if self.eof || self.buf.contains(&b'\n') {
                continue;
            }
            self.data_event.reset();
            // Re-check channel after reset to avoid missed wakeup race.
            if let Ok(item) = self.rx.try_recv() {
                match item {
                    Ok(bytes) if bytes.is_empty() => self.eof = true,
                    Ok(bytes) => self.buf.extend_from_slice(&bytes),
                    Err(err) => return Err(err),
                }
                continue;
            }

            if is_interrupted() {
                return Ok(ReadLineOutcome::SignalWakeup);
            }
            let timeout_ms = deadline_to_wait_ms(Some(deadline));
            if timeout_ms == 0 {
                return Ok(ReadLineOutcome::TimedOut);
            }

            let rc = if wakeup.0 != 0 {
                let handles = [self.data_event.raw().0 as HANDLE, wakeup.0 as HANDLE];
                // SAFETY: Valid Win32 Event handles.
                unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, timeout_ms) }
            } else {
                // SAFETY: Valid Win32 Event handle.
                unsafe { WaitForSingleObject(self.data_event.raw().0 as HANDLE, timeout_ms) }
            };

            if rc == WAIT_TIMEOUT {
                return Ok(ReadLineOutcome::TimedOut);
            }
            if wakeup.0 != 0 && rc == WAIT_OBJECT_0 + 1 {
                on_wakeup();
                return Ok(ReadLineOutcome::SignalWakeup);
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
    let (tx, rx) = mpsc::channel::<io::Result<Vec<u8>>>();
    let ev = Arc::new(WinEvent::new_manual_reset()?);
    let ev_bg = Arc::clone(&ev);
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 8192];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => {
                    let _ = tx.send(Ok(Vec::new()));
                    ev_bg.signal();
                    break;
                }
                Ok(n) => {
                    if tx.send(Ok(buf[..n].to_vec())).is_err() {
                        break;
                    }
                    ev_bg.signal();
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                    ev_bg.signal();
                    break;
                }
            }
        }
    });

    let mut out = Vec::new();
    loop {
        if is_interrupted() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "interrupted by signal while reading stdin",
            ));
        }
        while let Ok(item) = rx.try_recv() {
            match item {
                Ok(bytes) if bytes.is_empty() => return Ok(out),
                Ok(bytes) => out.extend_from_slice(&bytes),
                Err(err) => return Err(err),
            }
        }
        ev.reset();
        if let Ok(item) = rx.try_recv() {
            match item {
                Ok(bytes) if bytes.is_empty() => return Ok(out),
                Ok(bytes) => out.extend_from_slice(&bytes),
                Err(err) => return Err(err),
            }
        }
        let rc = if wakeup.0 != 0 {
            let handles = [ev.raw().0 as HANDLE, wakeup.0 as HANDLE];
            // SAFETY: Valid Win32 Event handles.
            unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, INFINITE) }
        } else {
            // SAFETY: Valid Win32 Event handle.
            unsafe { WaitForSingleObject(ev.raw().0 as HANDLE, INFINITE) }
        };
        if wakeup.0 != 0 && rc == WAIT_OBJECT_0 + 1 {
            on_wakeup();
        }
    }
}

pub fn drain_inherited_extra_fds(_skip_fd: Option<i32>) -> Vec<(i32, String)> {
    Vec::new()
}

pub fn claim_trace_fd(fd: i32) -> Result<File, String> {
    Err(format!(
        "numeric --trace-fd={fd} is not supported on Windows; set ANIX_TRACE_PIPE=\\\\.\\pipe\\... instead"
    ))
}

/// Optional configured trace Named Pipe (`ANIX_TRACE_PIPE=\\.\pipe\...`) on Windows.
pub fn open_env_trace_sink() -> Option<File> {
    let raw = std::env::var("ANIX_TRACE_PIPE").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    OpenOptions::new().write(true).open(trimmed).ok()
}

/// Journal stream placeholder on Windows (Unix domain journal socket is POSIX-only).
#[derive(Debug)]
pub struct JournalStream(File);

impl Write for JournalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub fn connect_journal_stream(_path: &Path, _write_timeout: Duration) -> Option<JournalStream> {
    None
}

pub fn probe_side_channel_relay() -> SideChannelProbe {
    let ok = (|| {
        let Ok((channels, readers)) = create_shell_side_channels(false) else {
            return false;
        };
        let write_ok = anix_os::open_ctl_writer(&channels.ctl_path.to_string_lossy())
            .and_then(|mut f| f.write_all(b"anix-doctor-ok"))
            .is_ok();
        drop(channels);
        let mut reader = readers.ctl;
        let mut buf = Vec::new();
        let read_ok = reader.read_to_end(&mut buf).is_ok();
        write_ok && read_ok && buf == b"anix-doctor-ok"
    })();

    SideChannelProbe {
        ok,
        ok_message: "Shell side-channel relay ($ANIX_ERR / $ANIX_CTL) OK",
        fail_message: "Shell side-channel relay check failed",
        fix_hint: "Check access to local named pipes and the temporary directory.",
    }
}

/// Event-driven child process wait using `WaitForMultipleObjects` on the child's
/// Win32 process handle and optional signal wakeup event.
pub fn wait_child_until(
    child: &mut Child,
    deadline: Option<Instant>,
    sig_wakeup: Option<WakeupHandle>,
) -> io::Result<ChildWaitOutcome> {
    if let Some(st) = child.try_wait()? {
        return Ok(ChildWaitOutcome::Exited(st));
    }

    let timeout_ms = deadline_to_wait_ms(deadline);
    if timeout_ms == 0 {
        return Ok(ChildWaitOutcome::TimedOut);
    }

    let child_handle = child.as_raw_handle() as HANDLE;
    let outcome = if let Some(sig_h) = sig_wakeup.filter(|w| w.0 != 0) {
        let handles = [child_handle, sig_h.0 as HANDLE];
        // SAFETY: Both handles are valid waitable Win32 kernel handles.
        let rc = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, timeout_ms) };
        if rc == WAIT_OBJECT_0 {
            match child.try_wait()? {
                Some(st) => ChildWaitOutcome::Exited(st),
                None => ChildWaitOutcome::Exited(child.wait()?),
            }
        } else if rc == WAIT_OBJECT_0 + 1 {
            ChildWaitOutcome::SignalWakeup
        } else if rc == WAIT_TIMEOUT {
            match child.try_wait()? {
                Some(st) => ChildWaitOutcome::Exited(st),
                None => ChildWaitOutcome::TimedOut,
            }
        } else {
            return Err(io::Error::last_os_error());
        }
    } else {
        // SAFETY: Valid waitable child process handle.
        let rc = unsafe { WaitForSingleObject(child_handle, timeout_ms) };
        if rc == WAIT_OBJECT_0 {
            match child.try_wait()? {
                Some(st) => ChildWaitOutcome::Exited(st),
                None => ChildWaitOutcome::Exited(child.wait()?),
            }
        } else if rc == WAIT_TIMEOUT {
            match child.try_wait()? {
                Some(st) => ChildWaitOutcome::Exited(st),
                None => ChildWaitOutcome::TimedOut,
            }
        } else {
            return Err(io::Error::last_os_error());
        }
    };

    Ok(outcome)
}

/// Native Windows directory watcher backed by `FindFirstChangeNotificationW` +
/// `WaitForMultipleObjects` (zero polling).
#[derive(Debug)]
pub struct DirWatcher {
    change_handle: isize,
    sig_wakeup: Option<WakeupHandle>,
}

impl DirWatcher {
    pub fn watch(dir: &Path, sig_wakeup: Option<WakeupHandle>) -> io::Result<Self> {
        let wide = to_wide_null(dir.as_os_str());
        // SAFETY: Valid NUL-terminated UTF-16 directory path.
        let h = unsafe {
            FindFirstChangeNotificationW(
                wide.as_ptr(),
                FALSE,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            change_handle: h as isize,
            sig_wakeup,
        })
    }

    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<bool> {
        let timeout_ms = match timeout {
            None => INFINITE,
            Some(d) if d.is_zero() => 0,
            Some(d) => d.as_millis().max(1).min((INFINITE - 1) as u128) as u32,
        };
        let rc = if let Some(sig_h) = self.sig_wakeup.filter(|w| w.0 != 0) {
            let handles = [self.change_handle as HANDLE, sig_h.0 as HANDLE];
            // SAFETY: Valid Win32 change notification and event handles.
            unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, timeout_ms) }
        } else {
            // SAFETY: Valid Win32 change notification handle.
            unsafe { WaitForSingleObject(self.change_handle as HANDLE, timeout_ms) }
        };

        if rc == WAIT_OBJECT_0 {
            // SAFETY: Re-arm notification handle for subsequent changes.
            unsafe {
                let _ = FindNextChangeNotification(self.change_handle as HANDLE);
            }
            Ok(true)
        } else if rc == WAIT_OBJECT_0 + 1 || rc == WAIT_TIMEOUT {
            Ok(false)
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        if self.change_handle != 0 {
            // SAFETY: Closing owned change notification handle once.
            unsafe {
                let _ = FindCloseChangeNotification(self.change_handle as HANDLE);
            }
        }
    }
}

/// Sleep up to `duration` using `WaitForSingleObject` on `sig_wakeup`.
/// Returns `true` if woken early by a signal.
pub fn sleep_or_signal(duration: Duration, sig_wakeup: WakeupHandle) -> bool {
    let ms = duration.as_millis().min((INFINITE - 1) as u128) as u32;
    if ms == 0 {
        return false;
    }
    if sig_wakeup.0 == 0 {
        thread::sleep(duration);
        return false;
    }
    // SAFETY: Valid Win32 Event handle.
    let rc = unsafe { WaitForSingleObject(sig_wakeup.0 as HANDLE, ms) };
    rc == WAIT_OBJECT_0
}

/// Terminate a single Windows PID (best-effort fallback when no Job Object is attached).
pub fn terminate_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    // SAFETY: Opening and terminating owned child PID.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, FALSE, pid);
        if !h.is_null() {
            let _ = TerminateProcess(h, 1);
            let _ = WaitForSingleObject(h, 2000);
            CloseHandle(h);
        }
    }
}

/// Terminate a child process (and optional Job Object) and reap its `ExitStatus`.
pub fn terminate_child(child: &mut Child, job: Option<&WinJob>) -> io::Result<ExitStatus> {
    if let Some(j) = job {
        j.terminate(1);
    }
    let _ = child.kill();
    child.wait()
}

/// Inbound byte-stream Named Pipe server used on Windows for `$ANIX_CTL`.
fn serve_inbound_named_pipe_with_first(
    mut first_pipe: Option<HANDLE>,
    pipe_name: &str,
    stop_flag: &AtomicBool,
    mut on_bytes: impl FnMut(&[u8]),
) {
    let wide = to_wide_null(OsStr::new(pipe_name));
    loop {
        let pipe = match first_pipe.take() {
            Some(p) => p,
            None => {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                create_inbound_pipe_instance(&wide)
            }
        };
        if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
            break;
        }

        // SAFETY: Blocking until a client opens the pipe (or already connected / closed with buffered data).
        let connected = unsafe { ConnectNamedPipe(pipe, ptr::null_mut()) };
        let ok = if connected != 0 {
            true
        } else {
            // SAFETY: Checking `ERROR_PIPE_CONNECTED` / `ERROR_NO_DATA` after `ConnectNamedPipe`.
            matches!(
                unsafe { GetLastError() },
                ERROR_PIPE_CONNECTED | ERROR_NO_DATA
            )
        };

        if ok {
            let mut buf = [0u8; 8192];
            loop {
                let mut read_n: u32 = 0;
                // SAFETY: Reading from connected inbound Named Pipe handle.
                let rc = unsafe {
                    ReadFile(
                        pipe,
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                        &mut read_n,
                        ptr::null_mut(),
                    )
                };
                if rc == 0 {
                    // SAFETY: Checking broken pipe / EOF condition.
                    let err = unsafe { GetLastError() };
                    let _ = err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA;
                    break;
                }
                if read_n == 0 {
                    break;
                }
                on_bytes(&buf[..read_n as usize]);
            }
            // SAFETY: Disconnect client before closing pipe instance.
            unsafe {
                let _ = DisconnectNamedPipe(pipe);
            }
        }
        // SAFETY: Close pipe instance handle.
        unsafe {
            CloseHandle(pipe);
        }
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
    }
}

/// Wake a blocked `serve_inbound_named_pipe` thread by making one empty client connect.
pub fn wake_named_pipe_server(pipe_name: &str) {
    let _ = OpenOptions::new().write(true).open(pipe_name);
}
