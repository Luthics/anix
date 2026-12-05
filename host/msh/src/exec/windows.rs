//! Native Windows execution backend for `msh` using PowerShell or the system
//! command interpreter (`cmd.exe` / `COMMAND.COM`), a Rust watchdog process for
//! background reaping, Win32 Job Objects for process-tree termination, and
//! `WaitForMultipleObjects` + `SetConsoleCtrlHandler` for zero-polling waits.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use anix_proto::exit_code::ExitCode;
use uuid::Uuid;
use windows_sys::Win32::Foundation::{
    BOOL, CloseHandle, FALSE, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, MAX_PATH,
    SetHandleInformation, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, GetStdHandle, STD_ERROR_HANDLE,
    STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateEventW, INFINITE, ResetEvent, SetEvent,
    WaitForMultipleObjects,
};

use super::{
    ANTI_HANG_ENV, ExecError, ExecOptions, ExecOutcome, PREVIEW_READ_TAIL_BYTES,
    deliver_reap_notify_once, emit_hold_ctl, ensure_jobs_dir, read_file_tail,
};

static SIG_WAKE_EVENT: AtomicIsize = AtomicIsize::new(0);
static GOT_SIGINT: AtomicBool = AtomicBool::new(false);
static GOT_SIGTERM: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn win_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => {
            GOT_SIGINT.store(true, Ordering::SeqCst);
            let h = SIG_WAKE_EVENT.load(Ordering::Relaxed);
            if h != 0 {
                unsafe {
                    let _ = SetEvent(h as HANDLE);
                }
            }
            TRUE
        }
        CTRL_CLOSE_EVENT => {
            GOT_SIGTERM.store(true, Ordering::SeqCst);
            let h = SIG_WAKE_EVENT.load(Ordering::Relaxed);
            if h != 0 {
                unsafe {
                    let _ = SetEvent(h as HANDLE);
                }
            }
            TRUE
        }
        _ => FALSE,
    }
}

struct WinSignalWakeup {
    handle: isize,
}

impl WinSignalWakeup {
    fn install() -> io::Result<Self> {
        let h = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        GOT_SIGINT.store(false, Ordering::SeqCst);
        GOT_SIGTERM.store(false, Ordering::SeqCst);
        SIG_WAKE_EVENT.store(h as isize, Ordering::SeqCst);
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(win_ctrl_handler), TRUE);
        }
        Ok(Self { handle: h as isize })
    }

    fn raw(&self) -> isize {
        self.handle
    }

    fn drain(&self) {
        unsafe {
            let _ = ResetEvent(self.handle as HANDLE);
        }
    }
}

impl Drop for WinSignalWakeup {
    fn drop(&mut self) {
        SIG_WAKE_EVENT.store(0, Ordering::SeqCst);
        if self.handle != 0 {
            unsafe {
                CloseHandle(self.handle as HANDLE);
            }
        }
    }
}

struct WinJob(isize);

impl WinJob {
    fn create() -> io::Result<Self> {
        let h = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(h as isize))
    }

    fn assign(&self, child: &Child) -> io::Result<()> {
        if unsafe { AssignProcessToJobObject(self.0 as HANDLE, child.as_raw_handle() as HANDLE) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn terminate(&self, exit_code: u32) {
        unsafe {
            let _ = TerminateJobObject(self.0 as HANDLE, exit_code);
        }
    }
}

impl Drop for WinJob {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                CloseHandle(self.0 as HANDLE);
            }
        }
    }
}

/// Resolve the Windows shell executable (`MSH_WIN_SHELL` -> `pwsh.exe` -> `powershell.exe` -> `%COMSPEC%`).
fn resolve_shell_bin() -> PathBuf {
    if let Ok(explicit) = env::var("MSH_WIN_SHELL")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit.trim());
    }
    if let Some(path_var) = env::var_os("PATH") {
        for candidate_name in ["pwsh.exe", "pwsh", "powershell.exe"] {
            for dir in env::split_paths(&path_var) {
                let p = dir.join(candidate_name);
                if p.is_file() {
                    return p;
                }
            }
        }
    }
    if let Some(root) = env::var_os("SystemRoot") {
        let powershell =
            PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        if powershell.is_file() {
            return powershell;
        }
    }
    env::var_os("COMSPEC")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from)
}

fn shell_command(program: &Path, command: &str) -> Command {
    let mut child = Command::new(program);
    match program
        .file_stem()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("cmd") => {
            // /S removes the outer quotes and preserves the command's own quoting.
            child
                .args(["/D", "/S", "/C"])
                .raw_arg(format!("\"{command}\""));
        }
        _ => {
            child.args(["-NoProfile", "-NonInteractive", "-EncodedCommand"]);
            child.arg(encode_ps_command(command));
        }
    }
    child
}

fn watchdog_command(command: &str, log_path: &Path) -> io::Result<Command> {
    let program = resolve_shell_bin();
    let is_dos_shell = program
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("command"));
    if is_dos_shell {
        // COMMAND.COM may ignore a Win32 caller's redirected standard handles.
        // It accepts redirection on the direct command, but not on a driver batch file.
        let mut in_quotes = false;
        let redirects_stdout = command.chars().any(|ch| {
            if ch == '"' {
                in_quotes = !in_quotes;
            }
            ch == '>' && !in_quotes
        });
        let mut child = Command::new(program);
        child.arg("/C").stdin(Stdio::null());
        if redirects_stdout {
            child.raw_arg(command);
        } else {
            let target = dos_output_path(log_path);
            child.raw_arg(format!("{command} > {target}"));
        }
        return Ok(child);
    }

    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let mut child = shell_command(&program, command);
    child
        .stdin(Stdio::null())
        .stderr(Stdio::from(log.try_clone()?))
        .stdout(Stdio::from(log))
        .creation_flags(CREATE_NO_WINDOW);
    Ok(child)
}

fn dos_output_path(log_path: &Path) -> String {
    let mut short = [0u16; MAX_PATH as usize];
    let path = to_wide_null(log_path.as_os_str());
    // SAFETY: The input is null-terminated and the output buffer has MAX_PATH units.
    let len = unsafe { GetShortPathNameW(path.as_ptr(), short.as_mut_ptr(), MAX_PATH) } as usize;
    if len > 0 && len < short.len() {
        let short = OsString::from_wide(&short[..len]);
        let short = short.to_string_lossy();
        if !short.contains(char::is_whitespace) {
            return short.into_owned();
        }
    }
    format!("\"{}\"", log_path.display())
}

/// Encode a PowerShell script as UTF-16LE Base64 for `-EncodedCommand` (immune to quoting bugs).
fn encode_ps_command(user_command: &str) -> String {
    let wrapped = format!(
        "$anixUtf8=New-Object System.Text.UTF8Encoding($false)\n\
         try {{ [Console]::InputEncoding=[Console]::OutputEncoding=$anixUtf8 }} catch {{}}\n\
         $OutputEncoding=$anixUtf8\n\
         $ErrorActionPreference='Continue'\n\
         $global:LASTEXITCODE=0\n\
         {user_command}\n\
         if ($null -ne $global:LASTEXITCODE -and $global:LASTEXITCODE -ne 0) {{ exit $global:LASTEXITCODE }}\n\
         if (-not $?) {{ exit 1 }}\n\
         exit 0\n"
    );
    let mut utf16_bytes = Vec::with_capacity(wrapped.len() * 2);
    for unit in wrapped.encode_utf16() {
        utf16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    base64_encode(&utf16_bytes)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn cancel_event_name(job_id: &str) -> Vec<u16> {
    to_wide_null(OsStr::new(&format!(r"Local\anix-msh-cancel-{job_id}")))
}

/// Prevent `msh`'s own stdin/stdout/stderr pipe handles from being inherited by detached
/// watchdog / background shell children (Windows equivalent of `FD_CLOEXEC`).
fn clear_std_handle_inheritance() {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: Clearing `HANDLE_FLAG_INHERIT` on our own standard handles is safe.
        unsafe {
            let h = GetStdHandle(id);
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Internal Rust watchdog entry point (`msh --win-watch-job <job_id> <exit_file> <bg_flag> <log_path> <inbox_dir> <sent_flag> <cmd>`).
///
/// Replaces Unix's `/bin/sh` `JOB_WRAPPER`: runs PowerShell with stdout/stderr redirected to `log_path`,
/// listens for a hard-kill cancel event, atomically writes exit code to `exit_file`,
/// and notifies `$ANIX_INBOX` if backgrounded.
pub fn run_win_watch_job(
    job_id: &str,
    exit_file: &Path,
    bg_flag: &Path,
    log_path: &Path,
    inbox_dir: &str,
    sent_flag: &Path,
    command: &str,
) -> i32 {
    clear_std_handle_inheritance();

    let mut cmd = match watchdog_command(command, log_path) {
        Ok(prepared) => prepared,
        Err(err) => {
            if let Ok(mut log) = OpenOptions::new().append(true).open(log_path) {
                let _ = writeln!(log, "msh: cannot prepare shell execution: {err}");
            }
            return 1;
        }
    };

    let cancel_name = cancel_event_name(job_id);
    // SAFETY: Creating/opening named manual-reset Win32 Event shared with parent `msh`.
    let cancel_ev = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, cancel_name.as_ptr()) };

    for &(k, v) in ANTI_HANG_ENV {
        cmd.env(k, v);
    }

    let mut ps_child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            if let Ok(mut f) = OpenOptions::new().append(true).open(log_path) {
                let _ = writeln!(
                    f,
                    "msh: failed to spawn `{}`: {err}",
                    cmd.get_program().to_string_lossy()
                );
            }
            if !cancel_ev.is_null() {
                unsafe {
                    CloseHandle(cancel_ev);
                }
            }
            return 1;
        }
    };

    let ps_job = WinJob::create().ok();
    if let Some(ref j) = ps_job {
        let _ = j.assign(&ps_child);
    }

    let exit_code = if !cancel_ev.is_null() {
        let handles = [ps_child.as_raw_handle() as HANDLE, cancel_ev];
        // SAFETY: Waiting on live PowerShell process handle and named cancel event.
        let rc = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, INFINITE) };
        if rc == WAIT_OBJECT_0 + 1 {
            if let Some(ref j) = ps_job {
                j.terminate(124);
            }
            let _ = ps_child.kill();
            let _ = ps_child.wait();
            unsafe {
                CloseHandle(cancel_ev);
            }
            return 124;
        }
        unsafe {
            CloseHandle(cancel_ev);
        }
        ps_child.wait().ok().and_then(|s| s.code()).unwrap_or(1)
    } else {
        ps_child.wait().ok().and_then(|s| s.code()).unwrap_or(1)
    };

    let tmp_exit = exit_file.with_extension("exit.tmp");
    if fs::write(&tmp_exit, format!("{exit_code}\n")).is_ok() {
        let _ = fs::rename(&tmp_exit, exit_file);
    }

    if !inbox_dir.trim().is_empty() && bg_flag.is_file() {
        deliver_reap_notify_once(
            job_id,
            exit_code,
            log_path,
            Path::new(inbox_dir.trim()),
            sent_flag,
            command,
        );
    }

    exit_code
}

pub fn run_command_with_options(
    command: &str,
    opts: &ExecOptions,
) -> Result<ExecOutcome, ExecError> {
    let sig = WinSignalWakeup::install().map_err(ExecError::Setup)?;
    ensure_jobs_dir(&opts.jobs_dir).map_err(ExecError::Setup)?;

    let job_id = format!("j_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let log_path = opts.jobs_dir.join(format!("{job_id}.log"));
    let exit_file = opts.jobs_dir.join(format!("{job_id}.exit"));
    let exit_tmp = opts.jobs_dir.join(format!("{job_id}.exit.tmp"));
    let bg_flag = opts.jobs_dir.join(format!("{job_id}.bg"));
    let sent_flag = opts.jobs_dir.join(format!("{job_id}.sent"));

    // Pre-create log file so tail reads always find it immediately.
    File::create(&log_path).map_err(ExecError::Setup)?;

    let immediate_bg = opts.timeout_sec == 0 && !opts.kill_on_timeout;
    if immediate_bg {
        let _ = fs::write(&bg_flag, b"1");
    }

    let msh_exe = env::current_exe().unwrap_or_else(|_| PathBuf::from("msh.exe"));
    let inbox_arg = opts
        .inbox_dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    let mut cmd = Command::new(&msh_exe);
    cmd.arg("--win-watch-job")
        .arg(&job_id)
        .arg(&exit_file)
        .arg(&bg_flag)
        .arg(&log_path)
        .arg(&inbox_arg)
        .arg(&sent_flag)
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);

    if immediate_bg {
        cmd.env_remove("ANIX_OUT")
            .env_remove("ANIX_ERR")
            .env_remove("ANIX_CTL");
    }

    // Clear inheritable flag on `msh`'s own std handles before spawning the watchdog so
    // neither backgrounded nor killed grandchildren ever keep parent stdout/stderr pipes open.
    clear_std_handle_inheritance();

    let cancel_name = cancel_event_name(&job_id);
    // SAFETY: Creating a named manual-reset Win32 Event to coordinate hard-kill with watchdog.
    let cancel_ev = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, cancel_name.as_ptr()) };

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            if !cancel_ev.is_null() {
                unsafe {
                    CloseHandle(cancel_ev);
                }
            }
            let _ = fs::remove_file(&log_path);
            let _ = fs::remove_file(&bg_flag);
            return Err(ExecError::Spawn(err));
        }
    };

    // Attach to a non-kill-on-close Job Object:
    // - Explicit hard-kill signals `cancel_ev` (so watchdog kills pwsh + its job cleanly) then escalates.
    // - Yield-to-background drops `job` without terminating so the watchdog + pwsh keep running.
    let job = WinJob::create().ok();
    if let Some(ref j) = job {
        let _ = j.assign(&child);
    }

    let child_pid = child.id();

    if immediate_bg {
        if !cancel_ev.is_null() {
            unsafe {
                CloseHandle(cancel_ev);
            }
        }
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

    let hard_kill = |child: &mut Child, code: u32| -> Result<ExitStatus, ExecError> {
        if !cancel_ev.is_null() {
            unsafe {
                let _ = SetEvent(cancel_ev);
            }
            let wait_h = child.as_raw_handle() as HANDLE;
            let _ =
                unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(wait_h, 500) };
        }
        if let Some(ref j) = job {
            j.terminate(code);
        }
        let _ = child.kill();
        child.wait().map_err(ExecError::Wait)
    };

    let deadline = Instant::now() + Duration::from_secs(opts.timeout_sec);
    let mut timed_out = false;
    let mut got_sig: Option<i32> = None;

    let final_status: Option<ExitStatus> = loop {
        if let Some(st) = child.try_wait().map_err(ExecError::Wait)? {
            break Some(st);
        }
        if GOT_SIGINT.load(Ordering::SeqCst) {
            got_sig = Some(ExitCode::SigInt.as_i32());
            break Some(hard_kill(&mut child, ExitCode::SigInt.as_i32() as u32)?);
        }
        if GOT_SIGTERM.load(Ordering::SeqCst) {
            got_sig = Some(ExitCode::SigTerm.as_i32());
            break Some(hard_kill(&mut child, ExitCode::SigTerm.as_i32() as u32)?);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            if let Some(st) = child.try_wait().map_err(ExecError::Wait)? {
                break Some(st);
            }
            timed_out = true;
            if opts.kill_on_timeout {
                break Some(hard_kill(
                    &mut child,
                    ExitCode::TimeoutOrBudget.as_i32() as u32,
                )?);
            } else {
                break None;
            }
        }

        let wait_ms = rem.as_millis().max(1).min((INFINITE - 1) as u128) as u32;
        let handles = [child.as_raw_handle() as HANDLE, sig.raw() as HANDLE];
        let rc = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, wait_ms) };
        if rc == WAIT_OBJECT_0 {
            if let Some(st) = child.try_wait().map_err(ExecError::Wait)? {
                break Some(st);
            }
        } else if rc == WAIT_OBJECT_0 + 1 {
            sig.drain();
        } else if rc == WAIT_TIMEOUT {
            continue;
        } else {
            if !cancel_ev.is_null() {
                unsafe {
                    CloseHandle(cancel_ev);
                }
            }
            return Err(ExecError::Wait(io::Error::last_os_error()));
        }
    };

    if !cancel_ev.is_null() {
        unsafe {
            CloseHandle(cancel_ev);
        }
    }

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
    let exit_code = status
        .code()
        .unwrap_or_else(|| ExitCode::RuntimeError.as_i32());

    Ok(ExecOutcome::Completed {
        raw_output,
        exit_code,
    })
}
