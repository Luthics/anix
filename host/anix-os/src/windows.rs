//! Windows implementation of `anix-os` Layer 0 primitives.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode as StdExitCode, ExitStatus, Stdio};

use uuid::Uuid;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, GetLastError, HANDLE,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::Globalization::{CP_OEMCP, MultiByteToWideChar};
use windows_sys::Win32::Storage::FileSystem::{
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, ENABLE_VIRTUAL_TERMINAL_PROCESSING, FOREGROUND_BLUE,
    FOREGROUND_GREEN, FOREGROUND_INTENSITY, FOREGROUND_RED, GetConsoleMode,
    GetConsoleScreenBufferInfo, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleTextAttribute,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};

use crate::StdStream;

/// Decode bytes from a Windows console program using the system OEM code page.
pub fn decode_oem_console_text(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    let mut units = vec![0u16; bytes.len()];
    // SAFETY: Both buffers are valid for the supplied lengths. Conversion of an
    // OEM code page uses at most one UTF-16 code unit per input byte.
    // MB_ERR_INVALID_CHARS (0x8) rejects malformed byte sequences so binary noise returns None.
    const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;
    let written = unsafe {
        MultiByteToWideChar(
            CP_OEMCP,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            len,
            units.as_mut_ptr(),
            len,
        )
    };
    if written <= 0 {
        return None;
    }
    String::from_utf16(&units[..written as usize]).ok()
}

pub fn discover_home_dir() -> Option<PathBuf> {
    if let Some(v) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    if let Some(v) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    if let (Some(drive), Some(path)) = (env::var_os("HOMEDRIVE"), env::var_os("HOMEPATH")) {
        let mut s = drive;
        s.push(&path);
        if !s.is_empty() {
            return Some(PathBuf::from(s));
        }
    }
    // Windows 95/98/ME have neither HOME nor USERPROFILE set by default; fall back to
    // WINDIR or current working directory so explicit `--config` / `ANIX_CONFIG` works out of the box.
    if let Some(v) = env::var_os("WINDIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    env::current_dir().ok()
}

pub fn current_uid() -> u32 {
    0
}

pub fn current_ppid() -> u32 {
    let pid = std::process::id();
    // SAFETY: `CreateToolhelp32Snapshot` returns a handle closed before returning.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return 0;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ppid = 0u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if entry.th32ProcessID == pid {
                    ppid = entry.th32ParentProcessID;
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        ppid
    }
}

pub fn default_runtime_dir() -> PathBuf {
    if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join("anix").join("run");
    }
    env::temp_dir().join("anix-0")
}

pub fn temp_dir() -> PathBuf {
    env::temp_dir()
}

pub fn exit_status_code(status: ExitStatus, fallback: i32) -> i32 {
    status.code().unwrap_or(fallback)
}

pub fn verify_dir_private_mode(_path: &Path) -> Result<(), String> {
    Ok(())
}

pub fn default_editor() -> &'static str {
    "notepad"
}

pub fn default_script_ext() -> &'static str {
    "ps1"
}

pub fn isatty(stream: StdStream) -> bool {
    console_mode(stream).is_some()
}

/// Whether the console will interpret ANSI escapes written to this stream.
pub fn supports_ansi(stream: StdStream) -> bool {
    console_mode(stream).is_some_and(|mode| mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0)
}

/// Write a diagnostic with native console attributes when available.
pub fn with_native_stderr_style<T>(write: impl FnOnce() -> T) -> T {
    let _style = ConsoleTextStyle::for_stderr();
    write()
}

#[derive(Debug)]
struct ConsoleTextStyle {
    handle: HANDLE,
    original: u16,
}

impl ConsoleTextStyle {
    fn for_stderr() -> Option<Self> {
        // SAFETY: The handle is borrowed from the process, and the buffer is
        // read only after GetConsoleScreenBufferInfo initializes it.
        unsafe {
            let handle = GetStdHandle(STD_ERROR_HANDLE);
            let mut info = MaybeUninit::<CONSOLE_SCREEN_BUFFER_INFO>::uninit();
            if handle.is_null()
                || handle == INVALID_HANDLE_VALUE
                || GetConsoleScreenBufferInfo(handle, info.as_mut_ptr()) == 0
            {
                return None;
            }
            let original = info.assume_init().wAttributes;
            let foreground =
                FOREGROUND_RED | FOREGROUND_GREEN | FOREGROUND_BLUE | FOREGROUND_INTENSITY;
            let background = (original >> 4) & foreground;
            // Intensity without any RGB bits selects the console's dark gray.
            if background == FOREGROUND_INTENSITY {
                return None;
            }
            let attributes = (original & !foreground) | FOREGROUND_INTENSITY;
            if SetConsoleTextAttribute(handle, attributes) == 0 {
                return None;
            }
            Some(Self { handle, original })
        }
    }
}

impl Drop for ConsoleTextStyle {
    fn drop(&mut self) {
        // SAFETY: The process still owns this standard console handle.
        unsafe { SetConsoleTextAttribute(self.handle, self.original) };
    }
}

fn console_mode(stream: StdStream) -> Option<u32> {
    let std_id = match stream {
        StdStream::Stdin => STD_INPUT_HANDLE,
        StdStream::Stdout => STD_OUTPUT_HANDLE,
        StdStream::Stderr => STD_ERROR_HANDLE,
    };
    // SAFETY: `GetStdHandle` + `GetConsoleMode` only probe console mode.
    unsafe {
        let h = GetStdHandle(std_id);
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut mode = 0u32;
        (GetConsoleMode(h, &mut mode) != 0).then_some(mode)
    }
}

pub fn ignore_sigpipe() {}

pub fn ensure_dir_mode(path: &Path, _mode: u32) -> io::Result<()> {
    if !path.exists() {
        fs::create_dir_all(path)?;
    }
    Ok(())
}

pub fn open_private_file(opts: &mut OpenOptions, path: &Path) -> io::Result<File> {
    opts.open(path)
}

pub fn rename_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    fs::rename(src, dst)
}

pub fn write_atomic_0600(dest: &Path, content: &[u8]) -> io::Result<()> {
    let fallback_parent = temp_dir();
    let parent = dest.parent().unwrap_or(fallback_parent.as_path());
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
    let path = temp_dir().join(format!("{prefix}_{}.{ext}", Uuid::new_v4()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let file = open_private_file(&mut opts, &path)?;
    Ok((path, file))
}

pub fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => matches!(
            ext.to_ascii_lowercase().as_str(),
            "exe" | "cmd" | "bat" | "com" | "ps1"
        ),
        None => true,
    }
}

pub fn resolve_exe_candidate(candidate: &Path) -> Option<PathBuf> {
    if candidate.extension().is_some() && is_executable_file(candidate) {
        return Some(candidate.to_path_buf());
    }
    for ext in ["exe", "cmd", "bat", "com"] {
        let mut os = candidate.as_os_str().to_os_string();
        os.push(".");
        os.push(ext);
        let with_ext = PathBuf::from(os);
        if with_ext.is_file() {
            return Some(with_ext);
        }
    }
    candidate.is_file().then(|| candidate.to_path_buf())
}

pub fn is_hook_masked(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == 0)
}

pub fn verify_strict_owner_and_mode(_path: &Path) -> Result<(), String> {
    Ok(())
}

pub fn lock_file_exclusive_nonblocking(file: &File) -> io::Result<bool> {
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: Lock a 1-byte sentinel past EOF (`0xFFFF_FFFF_FFFF_FFFE`) so concurrent readers
    // (e.g. `anix fork` / `anix log` / `anix fsck`) are not blocked by Windows mandatory locks.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.Anonymous.Anonymous.Offset = 0xFFFF_FFFE;
    overlapped.Anonymous.Anonymous.OffsetHigh = 0xFFFF_FFFF;
    // SAFETY: Valid open file handle.
    let rc = unsafe {
        LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if rc != 0 {
        return Ok(true);
    }
    // SAFETY: Reading last Win32 error code immediately after `LockFileEx`.
    let code = unsafe { GetLastError() };
    #[cfg(all(target_arch = "x86", feature = "legacy-win9x"))]
    let code = if code == windows_sys::Win32::Foundation::ERROR_CALL_NOT_IMPLEMENTED {
        // SAFETY: Win9x implements `LockFile` within the 32-bit range when
        // `LockFileEx` is unavailable. Lock one byte beyond the FAT32 file size limit.
        let rc =
            unsafe { windows_sys::Win32::Storage::FileSystem::LockFile(handle, u32::MAX, 0, 1, 0) };
        if rc != 0 {
            return Ok(true);
        }
        // SAFETY: Read the error immediately after the failed `LockFile`.
        unsafe { GetLastError() }
    } else {
        code
    };
    if code == ERROR_LOCK_VIOLATION || code == ERROR_SHARING_VIOLATION {
        Ok(false)
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

pub fn set_file_cloexec(file: &File) -> io::Result<()> {
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: Clearing `HANDLE_FLAG_INHERIT` on an open file handle.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn open_interactive_tty() -> io::Result<(File, File)> {
    let reader = OpenOptions::new().read(true).write(true).open("CONIN$")?;
    let writer = OpenOptions::new().read(true).write(true).open("CONOUT$")?;
    Ok((reader, writer))
}

pub fn run_editor_on_tty(editor: &str, path: &Path) -> io::Result<ExitStatus> {
    let tty_in = OpenOptions::new().read(true).open("CONIN$")?;
    let tty_out = OpenOptions::new().write(true).open("CONOUT$")?;
    let tty_err = OpenOptions::new().write(true).open("CONOUT$")?;
    let mut parts = editor.split_whitespace();
    let prog = parts.next().unwrap_or("notepad");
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
    match Command::new(program).args(args).status() {
        Ok(st) => StdExitCode::from(st.code().unwrap_or(1) as u8),
        Err(err) => {
            eprintln!("{tool_label}: failed to run `{}`: {err}", program.display());
            StdExitCode::from(1)
        }
    }
}

/// Configure a child command to run detached from the parent console group and without a window.
pub fn configure_detached_child(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

/// Open `$ANIX_CTL` (`\\.\pipe\...` or file path) for writing a JSONL control frame.
pub fn open_ctl_writer(path: &str) -> io::Result<File> {
    let pipe_prefix = br"\\.\pipe\";
    if path
        .as_bytes()
        .get(..pipe_prefix.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(pipe_prefix))
    {
        OpenOptions::new().write(true).open(path)
    } else {
        OpenOptions::new().append(true).open(path)
    }
}
