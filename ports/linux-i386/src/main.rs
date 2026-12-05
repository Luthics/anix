//! Freestanding legacy Linux i386 (0.01–2.4+, `a.out`/ELF) HAL for `anix-kernel`.
//!
//! All agent loop orchestration, serial wire framing, WAL replay/resume, live delta streaming,
//! in-band compaction, and mailbox replies live once in `anix_transport::runner`. This crate
//! only bridges raw Linux `int 0x80` syscalls (`abi.rs`) to [`SerialPortHost`].

#![no_std]
#![no_main]

extern crate alloc;

mod abi;

use alloc::{ffi::CString, format, string::String, vec::Vec};
use core::ffi::CStr;
use core::panic::PanicInfo;

use anix_kernel::DeltaKind;
use anix_proto::IR_VERSION;
use anix_proto::ir::{OutputMode, StderrMode, ToolCall, ToolDef};
use anix_proto::wal::{WalConfigSnapshot, WalEvent};
use anix_transport::ToolInvocationResult;
use anix_transport::codec::jsonl;
use anix_transport::codec::serial_wire::{self, SerialFrame};
use anix_transport::runner::{self, SerialPortHost, SessionSpec};

use abi::{File, Invocation, Lines};

const DEFAULT_MAX_TURNS: u32 = 4;
const WAL_PATH: &CStr = c"/anix.wal";
const O_RDONLY: usize = 0;
const O_WRONLY: usize = 1;
const O_RDWR: usize = 2;
const O_CREAT: usize = 0o100;
const O_TRUNC: usize = 0o1000;
const O_APPEND: usize = 0o2000;

type Result<T> = core::result::Result<T, String>;

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    let _ = abi::write(2, b"Anix Rust: panic or exhausted arena\n");
    abi::wait_forever();
}

#[unsafe(no_mangle)]
extern "C" fn rust_main(stack: *const usize) -> i32 {
    // SAFETY: entry assembly passes the initial stack pointer untouched.
    let invocation = match unsafe { abi::invocation(stack) } {
        Ok(inv) => inv,
        Err(error) => {
            let _ = abi::write(2, format!("Anix Rust: {error}\n").as_bytes());
            return 2;
        }
    };
    let result = match invocation {
        Invocation::Help => abi::write(
            1,
            b"Usage: anix [--resume] AGENT [PROMPT]\n       anix --version\n",
        )
        .map_err(io_error),
        Invocation::Version => abi::write(
            1,
            format!("anix {} (IR {IR_VERSION})\n", env!("CARGO_PKG_VERSION")).as_bytes(),
        )
        .map_err(io_error),
        Invocation::Agent {
            path,
            prompt,
            resume,
        } => read_text(path).and_then(|agent| run(agent.trim(), Some(prompt), resume)),
        Invocation::Repl { path, resume } => {
            read_text(path).and_then(|agent| run(agent.trim(), None, resume))
        }
        Invocation::Boot => (|| {
            let agent = read_text(c"/etc/anix.agent")?;
            let prompt = read_text(c"/etc/anix.ask")?;
            run(agent.trim(), Some(prompt.trim()), false)?;
            abi::wait_forever()
        })(),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            let _ = abi::write(2, format!("Anix Rust: {error}\n").as_bytes());
            1
        }
    }
}

fn io_error(code: i32) -> String {
    format!("guest I/O failed ({code})")
}

fn read_text(path: &CStr) -> Result<String> {
    let file = File::open(path, O_RDONLY).map_err(io_error)?;
    let mut bytes = Vec::new();
    let mut buffer = [0; 256];
    loop {
        let n = file.read(&mut buffer).map_err(io_error)?;
        if n == 0 {
            return String::from_utf8(bytes).map_err(|_| "invalid input UTF-8".into());
        }
        if bytes.len() + n > 4096 {
            return Err("input exceeds 4096 bytes".into());
        }
        bytes.extend_from_slice(&buffer[..n]);
    }
}

fn read_existing_wal() -> Result<Vec<String>> {
    let file = match File::open(WAL_PATH, O_RDONLY) {
        Ok(file) => file,
        Err(-2) => return Ok(Vec::new()),
        Err(code) => return Err(io_error(code)),
    };
    let mut lines = Lines::new(&file);
    let mut raw = Vec::new();
    let mut out = Vec::new();
    while lines.read(&mut raw, 65536).map_err(io_error)? {
        let text = core::str::from_utf8(&raw).map_err(|_| "invalid UTF-8 in /anix.wal")?;
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            out.push(String::from(trimmed));
        }
    }
    Ok(out)
}

fn send_raw_line(file: &File, line: &str) -> Result<()> {
    file.write(line.as_bytes()).map_err(io_error)?;
    file.write(b"\n").map_err(io_error)
}

fn send_raw_frame(serial: &File, frame: &SerialFrame) -> Result<()> {
    let encoded = serial_wire::encode(frame).map_err(|e| format!("serial encode: {e}"))?;
    send_raw_line(serial, &encoded)
}

fn turn_budget() -> Result<u32> {
    let file = match File::open(c"/etc/anix-turns", O_RDONLY) {
        Ok(file) => file,
        Err(-2) => return Ok(DEFAULT_MAX_TURNS),
        Err(code) => return Err(io_error(code)),
    };
    let mut bytes = [0; 16];
    let length = file.read(&mut bytes).map_err(io_error)?;
    core::str::from_utf8(&bytes[..length])
        .ok()
        .filter(|_| length < bytes.len())
        .and_then(|text| text.trim().parse().ok())
        .filter(|turns| *turns > 0)
        .ok_or_else(|| "invalid /etc/anix-turns".into())
}

fn invoke_guest_tool(shell: &CStr, serial: &File, call: &ToolCall) -> ToolInvocationResult {
    let output = if let Some(command) = call
        .arguments
        .get("cmd")
        .and_then(serde_json::Value::as_str)
    {
        abi::shell(shell, command, serial)
    } else {
        let Some(values) = call
            .arguments
            .get("argv")
            .and_then(serde_json::Value::as_array)
        else {
            return ToolInvocationResult {
                exit_code: 2,
                is_error: true,
                output: "Expected a string command in cmd or a string array in argv".into(),
                ..Default::default()
            };
        };
        let args: Option<Vec<CString>> = values
            .iter()
            .map(|value| CString::new(value.as_str()?).ok())
            .collect();
        let Some(args) = args else {
            return ToolInvocationResult {
                exit_code: 2,
                is_error: true,
                output: "Expected argv strings without NUL bytes".into(),
                ..Default::default()
            };
        };
        let Some(path) = args.first().filter(|p| p.as_bytes().starts_with(b"/")) else {
            return ToolInvocationResult {
                exit_code: 2,
                is_error: true,
                output: "Expected an absolute executable path in argv[0]".into(),
                ..Default::default()
            };
        };
        let arguments: Vec<&CStr> = args.iter().map(CString::as_c_str).collect();
        abi::execute(path, &arguments, serial)
    };
    match output {
        Ok((exit_code, bytes, truncated)) => {
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            if truncated {
                text.push_str("\n[guest output truncated]");
            }
            ToolInvocationResult {
                exit_code,
                is_error: exit_code != 0,
                output: text,
                ..Default::default()
            }
        }
        Err(code) => ToolInvocationResult {
            exit_code: 1,
            is_error: true,
            output: io_error(code),
            ..Default::default()
        },
    }
}

struct LinuxHost<'a> {
    serial: &'a File,
    serial_in: Lines,
    wal_file: Option<File>,
    shell: &'a CStr,
    buf: Vec<u8>,
}

impl<'a> SerialPortHost for LinuxHost<'a> {
    fn now_ms(&self) -> u64 {
        (abi::timestamp().max(0) as u64).saturating_mul(1000)
    }

    fn timestamp(&self) -> String {
        display_time(abi::timestamp())
    }

    fn send_line(&mut self, line: &str) -> Result<()> {
        send_raw_line(self.serial, line)
    }

    fn recv_line(&mut self, max_bytes: usize) -> Result<Option<String>> {
        if !self
            .serial_in
            .read(&mut self.buf, max_bytes)
            .map_err(io_error)?
        {
            return Ok(None);
        }
        let text = core::str::from_utf8(&self.buf).map_err(|_| "invalid UTF-8 on COM1")?;
        Ok(Some(String::from(text.trim_end_matches('\r'))))
    }

    fn persist_wal(&mut self, event: &WalEvent) -> Result<()> {
        let Some(ref wal) = self.wal_file else {
            return Ok(());
        };
        let line = jsonl::encode_wal_event(event).map_err(|e| format!("WAL: {e}"))?;
        send_raw_line(wal, &line)
    }

    fn invoke_tool(&mut self, _assistant_turn: u64, call: &ToolCall) -> ToolInvocationResult {
        invoke_guest_tool(self.shell, self.serial, call)
    }

    fn on_delta(&mut self, kind: DeltaKind, text: &str) {
        if kind == DeltaKind::Text && !text.is_empty() {
            let _ = abi::write(1, text.as_bytes());
        }
    }

    fn on_reply(&mut self, reply: &str, streamed_text: bool) -> Result<()> {
        if !streamed_text {
            abi::write(1, reply.as_bytes()).map_err(io_error)?;
        }
        abi::write(1, b"\n").map_err(io_error)
    }
}

fn run(agent: &str, prompt: Option<&str>, resume: bool) -> Result<()> {
    let tools: Vec<ToolDef> = serde_json::from_str(&read_text(c"/etc/anix.tools")?)
        .map_err(|error| format!("invalid tool manifest: {error}"))?;
    let shell_path = read_text(c"/etc/anix-shell")?;
    let shell = CString::new(shell_path.trim()).map_err(|_| "invalid guest shell path")?;
    let serial = File::open(c"/dev/anixser", O_RDWR).map_err(io_error)?;
    serial.raw_serial().map_err(io_error)?;
    abi::write(1, b"Anix Rust: waiting for Provider on COM1\n").map_err(io_error)?;

    let mut host = LinuxHost {
        serial: &serial,
        serial_in: Lines::new(&serial),
        wal_file: None,
        shell: &shell,
        buf: Vec::new(),
    };
    let guest = read_text(c"/etc/anix-id").unwrap_or_else(|_| "0.01".into());
    runner::handshake(&mut host, &format!("rust-tiny {}", guest.trim()))?;

    if File::open(c"/etc/anix-rw", O_RDONLY).is_ok() {
        abi::remount_root_writable().map_err(io_error)?;
    }

    let existing_wal = if resume {
        read_existing_wal()?
    } else {
        Vec::new()
    };
    let wal_flags = if !existing_wal.is_empty() {
        O_WRONLY | O_CREAT | O_APPEND
    } else {
        O_WRONLY | O_CREAT | O_TRUNC
    };
    host.wal_file = Some(File::open(WAL_PATH, wal_flags).map_err(io_error)?);

    let turns = turn_budget()?;
    let tool_name = tools
        .first()
        .filter(|_| tools.len() == 1)
        .map(|tool| tool.name.clone());
    let spec = SessionSpec {
        session_id: format!("rust-tiny-{}-{}", abi::pid(), host.timestamp()),
        system_prompt: String::from(agent),
        tools,
        max_turns: turns,
        max_output_tokens: Some(768),
        wal_config: WalConfigSnapshot {
            stderr: Some(StderrMode::Auto),
            output: Some(OutputMode::Reply),
            shell: Some(shell.to_string_lossy().into_owned()),
            tool_name,
        },
        compact_threshold_tokens: None,
        context_limit_tokens: None,
    };

    let mut kernel = runner::open_session(&mut host, spec, &existing_wal)?;
    let run_result = match prompt {
        Some(text) => runner::submit_prompt(&mut host, &mut kernel, "tiny", text),
        None => run_repl(&mut host, &mut kernel),
    };

    drop(host);
    abi::sync();
    match run_result {
        Ok(()) => {
            export_wal(&serial)?;
            send_raw_frame(&serial, &SerialFrame::Complete)
        }
        Err(error) => {
            let _ = export_wal(&serial);
            let _ = send_raw_frame(&serial, &SerialFrame::Error(error.clone()));
            Err(error)
        }
    }
}

fn run_repl(host: &mut LinuxHost<'_>, kernel: &mut anix_kernel::AgentKernel) -> Result<()> {
    let mut stdin = Lines::from_fd(0);
    let mut line = Vec::new();
    loop {
        abi::write(1, b"anix> ").map_err(io_error)?;
        if !stdin.read(&mut line, 4096).map_err(io_error)? {
            return Ok(());
        }
        let text = core::str::from_utf8(&line)
            .map_err(|_| "stdin prompt must be UTF-8")?
            .trim();
        if text.is_empty() {
            continue;
        }
        if matches!(text, "/exit" | "/quit") {
            return Ok(());
        }
        runner::submit_prompt(host, kernel, "tiny", text)?;
    }
}

fn export_wal(serial: &File) -> Result<()> {
    let file = File::open(WAL_PATH, O_RDONLY).map_err(io_error)?;
    let mut input = Lines::new(&file);
    let mut line = Vec::new();
    while input.read(&mut line, 65536).map_err(io_error)? {
        serial
            .write(serial_wire::PREFIX_WAL.as_bytes())
            .map_err(io_error)?;
        serial.write(&line).map_err(io_error)?;
        serial.write(b"\n").map_err(io_error)?;
    }
    Ok(())
}

fn display_time(seconds: i32) -> String {
    let mut days = seconds.div_euclid(86400);
    let seconds = seconds.rem_euclid(86400);
    let leap = |year: i32| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let mut year = 1970;
    while days < 0 {
        year -= 1;
        days += 365 + i32::from(leap(year));
    }
    while days >= 365 + i32::from(leap(year)) {
        days -= 365 + i32::from(leap(year));
        year += 1;
    }
    let mut month = 1;
    for length in [
        31,
        28 + i32::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ] {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}Z",
        days + 1,
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60
    )
}
