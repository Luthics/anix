//! Freestanding Linux 0.01 (i386) host adapter for `anix-kernel` + `anix-transport`.
//!
//! Drives the pure Sans-I/O [`AgentKernel`] directly over raw `int 0x80` syscalls and
//! COM1 serial frames (`anix_transport::codec::serial_wire`) with zero per-turn `IrStream` cloning.

#![no_std]
#![no_main]

extern crate alloc;

mod linux001;

use alloc::{collections::BTreeMap, ffi::CString, format, string::String, vec, vec::Vec};
use core::ffi::CStr;
use core::panic::PanicInfo;

use anix_kernel::{
    AgentKernel, KernelConfig, KernelEffect, KernelEvent, KernelFailure, SessionState,
};
use anix_proto::IR_VERSION;
use anix_proto::ir::{
    HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode, ToolCall, ToolDef,
};
use anix_proto::wal::WalConfigSnapshot;
use anix_transport::codec::jsonl;
use anix_transport::codec::serial_wire::{self, SerialFrame};

use linux001::{File, Invocation, Lines};

const DEFAULT_MAX_TURNS: u32 = 4;
const WAL_PATH: &CStr = c"/anix.wal";

type Result<T> = core::result::Result<T, String>;

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    let _ = linux001::write(2, b"Anix Rust: panic or exhausted arena\n");
    linux001::wait_forever();
}

#[unsafe(no_mangle)]
extern "C" fn rust_main(stack: *const usize) -> i32 {
    // SAFETY: entry assembly passes the initial stack pointer untouched.
    let invocation = match unsafe { linux001::invocation(stack) } {
        Ok(inv) => inv,
        Err(error) => {
            let _ = linux001::write(2, format!("Anix Rust: {error}\n").as_bytes());
            return 2;
        }
    };
    let result = match invocation {
        Invocation::Help => {
            linux001::write(1, b"Usage: anix AGENT PROMPT\n       anix --version\n")
                .map_err(io_error)
        }
        Invocation::Version => linux001::write(
            1,
            format!("anix {} (IR {IR_VERSION})\n", env!("CARGO_PKG_VERSION")).as_bytes(),
        )
        .map_err(io_error),
        Invocation::Agent { path, prompt } => {
            read_text(path).and_then(|agent| run(agent.trim(), prompt))
        }
        Invocation::Boot => (|| {
            let agent = read_text(c"/etc/anix.agent")?;
            let prompt = read_text(c"/etc/anix.ask")?;
            run(agent.trim(), prompt.trim())?;
            linux001::wait_forever()
        })(),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            let _ = linux001::write(2, format!("Anix Rust: {error}\n").as_bytes());
            1
        }
    }
}

fn io_error(code: i32) -> String {
    format!("guest I/O failed ({code})")
}

fn now_ms() -> u64 {
    (linux001::timestamp().max(0) as u64).saturating_mul(1000)
}

fn read_text(path: &CStr) -> Result<String> {
    let file = File::open(path, 0).map_err(io_error)?;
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

fn send_line(file: &File, line: &str) -> Result<()> {
    file.write(line.as_bytes()).map_err(io_error)?;
    file.write(b"\n").map_err(io_error)
}

fn send_frame(serial: &File, frame: &SerialFrame) -> Result<()> {
    let line = serial_wire::encode(frame).map_err(|e| format!("serial encode: {e}"))?;
    send_line(serial, &line)
}

fn turn_budget() -> Result<u32> {
    let file = match File::open(c"/etc/anix-turns", 0) {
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

fn invoke_guest_tool(shell: &CStr, serial: &File, call: &ToolCall) -> (i32, String) {
    let output = if let Some(command) = call
        .arguments
        .get("cmd")
        .and_then(serde_json::Value::as_str)
    {
        linux001::shell(shell, command, serial)
    } else {
        let Some(values) = call
            .arguments
            .get("argv")
            .and_then(serde_json::Value::as_array)
        else {
            return (
                2,
                "Expected a string command in cmd or a string array in argv".into(),
            );
        };
        let args: Option<Vec<CString>> = values
            .iter()
            .map(|value| CString::new(value.as_str()?).ok())
            .collect();
        let Some(args) = args else {
            return (2, "Expected argv strings without NUL bytes".into());
        };
        let Some(path) = args.first().filter(|p| p.as_bytes().starts_with(b"/")) else {
            return (2, "Expected an absolute executable path in argv[0]".into());
        };
        let arguments: Vec<&CStr> = args.iter().map(CString::as_c_str).collect();
        linux001::execute(path, &arguments, serial)
    };
    match output {
        Ok((exit, bytes, truncated)) => {
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            if truncated {
                text.push_str("\n[guest output truncated]");
            }
            (exit, text)
        }
        Err(code) => (1, io_error(code)),
    }
}

fn format_failure(failure: &KernelFailure) -> String {
    match failure {
        KernelFailure::MaxTurns => "maximum turns exhausted".into(),
        KernelFailure::InvalidRequest(reason) => format!("IR: {reason}"),
        KernelFailure::Provider { code, message, .. } => format!("Provider {code}: {message}"),
        KernelFailure::EmptyProviderResponse => {
            "Provider returned neither text nor tool calls".into()
        }
        KernelFailure::MaxTokens { estimated, limit } => {
            format!("context tokens ({estimated}) exceed limit ({limit})")
        }
        KernelFailure::GateBlocked(r) | KernelFailure::HostError(r) => r.clone(),
        KernelFailure::Cancelled => "cancelled".into(),
    }
}

fn run(agent: &str, prompt: &str) -> Result<()> {
    let tools: Vec<ToolDef> = serde_json::from_str(&read_text(c"/etc/anix.tools")?)
        .map_err(|error| format!("invalid tool manifest: {error}"))?;
    let shell_path = read_text(c"/etc/anix-shell")?;
    let shell = CString::new(shell_path.trim()).map_err(|_| "invalid guest shell path")?;
    let serial = File::open(c"/dev/anixser", 2).map_err(io_error)?;
    serial.raw_serial().map_err(io_error)?;
    linux001::write(1, b"Anix Rust: waiting for Provider on COM1\n").map_err(io_error)?;

    let mut input = Lines::new(&serial);
    let mut line = Vec::new();
    loop {
        if !input.read(&mut line, 64).map_err(io_error)? {
            return Err("serial closed before handshake".into());
        }
        if line == serial_wire::PREFIX_START.as_bytes() {
            break;
        }
    }
    let guest = read_text(c"/etc/anix-id").unwrap_or_else(|_| "0.01".into());
    send_frame(
        &serial,
        &SerialFrame::Hello(format!("rust-tiny {}", guest.trim())),
    )?;

    if File::open(c"/etc/anix-rw", 0).is_ok() {
        linux001::remount_root_writable().map_err(io_error)?;
    }

    let turns = turn_budget()?;
    let start_ts = display_time(linux001::timestamp());
    let session_id = format!("rust-tiny-{}-{start_ts}", linux001::pid());
    let tool_name = tools
        .first()
        .filter(|_| tools.len() == 1)
        .map(|tool| tool.name.clone());
    let header = IrHeader {
        ir_version: IR_VERSION,
        record_type: HeaderTag::Header,
        tools,
        max_output_tokens: Some(768),
        params: BTreeMap::new(),
        meta: IrMeta {
            stderr_mode: StderrMode::Auto,
            output_mode: Some(OutputMode::Reply),
            cwd: "/".into(),
            turn_budget: Some(turns),
            extra: BTreeMap::new(),
        },
        extra: BTreeMap::new(),
    };
    let wal_file = File::open(WAL_PATH, 1 | 0o100 | 0o1000).map_err(io_error)?;
    let (session, init_wal) = SessionState::start_fresh(
        session_id,
        header,
        vec![IrMessage::system(0, agent)],
        WalConfigSnapshot {
            stderr: Some(StderrMode::Auto),
            output: Some(OutputMode::Reply),
            shell: Some(shell.to_string_lossy().into_owned()),
            tool_name,
        },
        true,
        &start_ts,
    );
    for ev in &init_wal {
        send_line(
            &wal_file,
            &jsonl::encode_wal_event(ev).map_err(|e| format!("WAL: {e}"))?,
        )?;
    }

    let config = KernelConfig {
        max_turns: turns,
        ..Default::default()
    };
    let mut kernel = AgentKernel::new(config, session, now_ms());
    let mut pending = kernel.step(
        KernelEvent::SubmitPrompt {
            text: prompt.into(),
            media: Vec::new(),
            ts: display_time(linux001::timestamp()),
        },
        now_ms(),
    );

    let mut cycle_error: Option<String> = None;
    while !pending.is_empty() {
        let batch = core::mem::take(&mut pending);
        for effect in batch {
            match effect {
                KernelEffect::PersistWal(ev) => {
                    send_line(
                        &wal_file,
                        &jsonl::encode_wal_event(&ev).map_err(|e| format!("WAL: {e}"))?,
                    )?;
                }
                KernelEffect::StartInference { turn } => {
                    let req_id = format!("tiny-{turn}");
                    // Zero-copy borrowed request serialization (no IrStream::clone on 4MiB RAM!).
                    let view = kernel.request_view(Some(&req_id), None, Some(80));
                    let req_json = jsonl::encode_request(&view)
                        .map_err(|e| format!("Provider request: {e}"))?;
                    send_line(&serial, &req_json)?;

                    let mut terminated = false;
                    while input.read(&mut line, 8192).map_err(io_error)? {
                        let Ok(text) = core::str::from_utf8(&line) else {
                            return Err("invalid UTF-8 on COM1".into());
                        };
                        match serial_wire::decode(text) {
                            Ok(SerialFrame::Start) => continue,
                            Ok(SerialFrame::Envelope(env)) => {
                                let next = kernel.step(
                                    KernelEvent::ReceiveEnvelope {
                                        envelope: env,
                                        ts: display_time(linux001::timestamp()),
                                    },
                                    now_ms(),
                                );
                                pending.extend(next);
                            }
                            Ok(SerialFrame::ProviderEvent(event)) => {
                                let is_terminal = matches!(
                                    event,
                                    anix_proto::provider::ProviderEvent::Done { .. }
                                        | anix_proto::provider::ProviderEvent::Error { .. }
                                );
                                let next = kernel.step(
                                    KernelEvent::ProviderFrame {
                                        event,
                                        ts: display_time(linux001::timestamp()),
                                    },
                                    now_ms(),
                                );
                                pending.extend(next);
                                if is_terminal {
                                    terminated = true;
                                    break;
                                }
                            }
                            Ok(_) => {}
                            Err(e) => return Err(format!("invalid Provider event: {e}")),
                        }
                    }
                    if !terminated {
                        return Err("Provider connection closed".into());
                    }
                }
                KernelEffect::InvokeTool { call, .. } => {
                    let (exit_code, output) = invoke_guest_tool(&shell, &serial, &call);
                    let next = kernel.step(
                        KernelEvent::ToolFinished {
                            call_id: call.id,
                            exit_code,
                            is_error: exit_code != 0,
                            output,
                            media: Vec::new(),
                            ctl_frames: Vec::new(),
                            ts: display_time(linux001::timestamp()),
                        },
                        now_ms(),
                    );
                    pending.extend(next);
                }
                KernelEffect::CycleCompleted { reply, .. } => {
                    linux001::write(1, reply.as_bytes()).map_err(io_error)?;
                    linux001::write(1, b"\n").map_err(io_error)?;
                }
                KernelEffect::CycleFailed { reason, .. } => {
                    cycle_error = Some(format_failure(&reason));
                }
                _ => {}
            }
        }
    }

    drop(wal_file);
    linux001::sync();
    match cycle_error {
        None => {
            export_wal(&serial)?;
            send_frame(&serial, &SerialFrame::Complete)
        }
        Some(error) => {
            let _ = export_wal(&serial);
            let _ = send_frame(&serial, &SerialFrame::Error(error.clone()));
            Err(error)
        }
    }
}

fn export_wal(serial: &File) -> Result<()> {
    let file = File::open(WAL_PATH, 0).map_err(io_error)?;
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
