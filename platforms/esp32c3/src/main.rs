//! Bare-metal ESP32-C3 (RISC-V) host adapter for `anix-kernel` + `anix-transport`.
//!
//! Improvements over a naive callback adapter:
//! - **Zero `IrStream::clone()`** per turn (uses zero-copy `AgentKernel::request_view`).
//! - **Zero duplicate RAM WAL buffer**: streams every `KernelEffect::PersistWal` straight out
//!   UART0 as `ANIX WAL <json>`, saving precious SRAM in the 144 KiB heap.
//! - **Persistent Mailbox loop**: after the initial session prompt completes, stays alive listening
//!   for follow-up `ANIX MSG <envelope_json>` frames over UART0.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::panic::PanicInfo;

use anix_kernel::{
    AgentKernel, KernelConfig, KernelEffect, KernelEvent, KernelFailure, SessionState,
};
use anix_proto::IR_VERSION;
use anix_proto::ir::{
    HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode, ToolCall, ToolDef,
};
use anix_proto::provider::ProviderEvent;
use anix_proto::wal::WalConfigSnapshot;
use anix_transport::codec::jsonl;
use anix_transport::codec::serial_wire::{self, SerialFrame};
use esp_hal::Blocking;
use esp_hal::time::Instant;
use esp_hal::uart::{Config, Uart};
use serde::Deserialize;
use serde_json::Value;

esp_bootloader_esp_idf::esp_app_desc!();

const MAX_TURNS: u32 = 4;
type Result<T> = core::result::Result<T, String>;

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    idle()
}

fn idle() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[esp_hal::main]
fn main() -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default());
    esp_alloc::heap_allocator!(size: 144 * 1024);
    let Ok(uart) = Uart::new(peripherals.UART0, Config::default()) else {
        idle();
    };
    let uart = uart.with_rx(peripherals.GPIO20).with_tx(peripherals.GPIO21);
    let mut link = UartLink::new(uart);
    if let Err(error) = run_device(&mut link) {
        let _ = link.send_frame(&SerialFrame::Error(error));
    }
    idle();
}

fn uptime_ms() -> u64 {
    Instant::now().duration_since_epoch().as_millis()
}

fn timestamp() -> String {
    let millis = uptime_ms();
    let seconds = (millis / 1000) % 86400;
    format!(
        "1970-01-01T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        millis % 1000
    )
}

#[derive(Deserialize)]
struct SessionConfig {
    id: String,
    agent: String,
    prompt: String,
    tools: Vec<DeviceTool>,
}

#[derive(Deserialize)]
struct DeviceTool {
    definition: ToolDef,
    expression: Expression,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Expression {
    Argument(String),
    Literal(Value),
    UptimeMs,
    Concat(Vec<Expression>),
    Product(alloc::boxed::Box<[Expression; 2]>),
}

impl Expression {
    fn evaluate(&self, arguments: &Value) -> Result<Value> {
        match self {
            Self::Argument(key) => arguments
                .get(key)
                .cloned()
                .ok_or_else(|| format!("missing argument: {key}")),
            Self::Literal(value) => Ok(value.clone()),
            Self::UptimeMs => Ok(Value::from(uptime_ms())),
            Self::Concat(parts) => {
                let mut result = String::new();
                for part in parts {
                    let value = part.evaluate(arguments)?;
                    let text = tool_text(value);
                    if result.len() + text.len() > 2048 {
                        return Err("device tool output exceeds 2048 bytes".into());
                    }
                    result.push_str(&text);
                }
                Ok(Value::String(result))
            }
            Self::Product(parts) => {
                let left = parts[0].evaluate(arguments)?.as_i64();
                let right = parts[1].evaluate(arguments)?.as_i64();
                left.zip(right)
                    .and_then(|(l, r)| l.checked_mul(r))
                    .map(Value::from)
                    .ok_or_else(|| {
                        "product requires two integers and a representable result".into()
                    })
            }
        }
    }
}

fn tool_text(value: Value) -> String {
    match value {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

struct UartLink<'d> {
    uart: Uart<'d, Blocking>,
    line: Vec<u8>,
}

impl<'d> UartLink<'d> {
    fn new(uart: Uart<'d, Blocking>) -> Self {
        Self {
            uart,
            line: Vec::new(),
        }
    }

    fn write_all(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let count = self
                .uart
                .write(bytes)
                .map_err(|error| format!("UART write: {error:?}"))?;
            if count == 0 {
                return Err("UART write made no progress".into());
            }
            bytes = &bytes[count..];
        }
        Ok(())
    }

    fn send_line(&mut self, line: &str) -> Result<()> {
        self.write_all(line.as_bytes())?;
        self.write_all(b"\n")?;
        self.uart
            .flush()
            .map_err(|error| format!("UART flush: {error:?}"))
    }

    fn send_frame(&mut self, frame: &SerialFrame) -> Result<()> {
        let encoded = serial_wire::encode(frame).map_err(|e| format!("serial encode: {e}"))?;
        self.send_line(&encoded)
    }

    fn receive_line(&mut self) -> Result<&str> {
        self.line.clear();
        loop {
            let mut byte = [0];
            let count = self
                .uart
                .read(&mut byte)
                .map_err(|error| format!("UART read: {error:?}"))?;
            if count == 0 {
                continue;
            }
            match byte[0] {
                b'\n' => {
                    return core::str::from_utf8(&self.line)
                        .map_err(|_| "invalid UTF-8 on UART0".into());
                }
                b'\r' => {}
                b if self.line.len() < 8192 => self.line.push(b),
                _ => return Err("UART line exceeds 8192 bytes".into()),
            }
        }
    }
}

fn eval_device_tool(tools: &BTreeMap<String, Expression>, call: &ToolCall) -> (i32, String) {
    match tools.get(&call.name) {
        Some(expr) => match expr.evaluate(&call.arguments) {
            Ok(value) => {
                let text = tool_text(value);
                if text.len() > 2048 {
                    (1, "device tool output exceeds 2048 bytes".into())
                } else {
                    (0, text)
                }
            }
            Err(reason) => (1, reason),
        },
        None => (2, format!("Unknown device tool: {}", call.name)),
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

fn run_device(link: &mut UartLink<'_>) -> Result<()> {
    // 1. UART handshake.
    loop {
        if link.receive_line()? == serial_wire::PREFIX_START {
            break;
        }
    }
    link.send_frame(&SerialFrame::Hello("esp32c3".into()))?;

    // 2. Receive device session manifest.
    let session_cfg: SessionConfig = loop {
        let raw = link.receive_line()?;
        if raw.is_empty() || raw == serial_wire::PREFIX_START {
            continue;
        }
        match serial_wire::decode(raw) {
            Ok(SerialFrame::SessionJson(json)) => {
                break serde_json::from_str(&json)
                    .map_err(|error| format!("invalid session: {error}"))?;
            }
            _ => return Err("expected a session configuration".into()),
        }
    };

    let mut tool_defs = Vec::with_capacity(session_cfg.tools.len());
    let mut tool_exprs = BTreeMap::new();
    for tool in session_cfg.tools {
        let name = tool.definition.name.clone();
        if tool_exprs.insert(name, tool.expression).is_some() {
            return Err("duplicate device tool".into());
        }
        tool_defs.push(tool.definition);
    }

    let header = IrHeader {
        ir_version: IR_VERSION,
        record_type: HeaderTag::Header,
        tools: tool_defs,
        max_output_tokens: Some(512),
        params: BTreeMap::new(),
        meta: IrMeta {
            stderr_mode: StderrMode::Auto,
            output_mode: Some(OutputMode::Reply),
            cwd: "/".into(),
            turn_budget: Some(MAX_TURNS),
            extra: BTreeMap::new(),
        },
        extra: BTreeMap::new(),
    };

    let (session, init_wal) = SessionState::start_fresh(
        session_cfg.id,
        header,
        vec![IrMessage::system(0, session_cfg.agent)],
        WalConfigSnapshot {
            output: Some(OutputMode::Reply),
            ..Default::default()
        },
        true,
        &timestamp(),
    );
    // Stream WAL directly out UART (zero duplicate WAL buffer in SRAM!).
    for ev in init_wal {
        link.send_frame(&SerialFrame::Wal(ev))?;
    }

    let config = KernelConfig {
        max_turns: MAX_TURNS,
        ..Default::default()
    };
    let mut kernel = AgentKernel::new(config, session, uptime_ms());

    // 3. Drive initial prompt cycle.
    let initial = kernel.step(
        KernelEvent::SubmitPrompt {
            text: session_cfg.prompt,
            media: Vec::new(),
            ts: timestamp(),
        },
        uptime_ms(),
    );
    drive_effects(link, &mut kernel, &tool_exprs, initial)?;
    link.send_frame(&SerialFrame::Complete)?;

    // 4. Persistent UART Mailbox loop: accept follow-up `ANIX MSG <envelope_json>` frames.
    loop {
        let raw = link.receive_line()?;
        if raw.is_empty() || raw == serial_wire::PREFIX_START {
            continue;
        }
        if let Ok(SerialFrame::Envelope(envelope)) = serial_wire::decode(raw) {
            let next = kernel.step(
                KernelEvent::ReceiveEnvelope {
                    envelope,
                    ts: timestamp(),
                },
                uptime_ms(),
            );
            drive_effects(link, &mut kernel, &tool_exprs, next)?;
            link.send_frame(&SerialFrame::Complete)?;
        }
    }
}

fn drive_effects(
    link: &mut UartLink<'_>,
    kernel: &mut AgentKernel,
    tools: &BTreeMap<String, Expression>,
    mut pending: Vec<KernelEffect>,
) -> Result<()> {
    while !pending.is_empty() {
        let batch = core::mem::take(&mut pending);
        for effect in batch {
            match effect {
                KernelEffect::PersistWal(ev) => {
                    link.send_frame(&SerialFrame::Wal(ev))?;
                }
                KernelEffect::StartInference { turn } => {
                    let req_id = format!("esp32c3-{turn}");
                    // Zero-copy request serialization straight from kernel active slice.
                    let view = kernel.request_view(Some(&req_id), None, Some(80));
                    let req_json = jsonl::encode_request(&view)
                        .map_err(|e| format!("Provider request: {e}"))?;
                    link.send_line(&req_json)?;

                    loop {
                        let raw = link.receive_line()?;
                        if raw.is_empty() || raw == serial_wire::PREFIX_START {
                            continue;
                        }
                        match serial_wire::decode(raw) {
                            Ok(SerialFrame::Envelope(env)) => {
                                let next = kernel.step(
                                    KernelEvent::ReceiveEnvelope {
                                        envelope: env,
                                        ts: timestamp(),
                                    },
                                    uptime_ms(),
                                );
                                pending.extend(next);
                            }
                            Ok(SerialFrame::ProviderEvent(event)) => {
                                let is_terminal = matches!(
                                    event,
                                    ProviderEvent::Done { .. } | ProviderEvent::Error { .. }
                                );
                                let next = kernel.step(
                                    KernelEvent::ProviderFrame {
                                        event,
                                        ts: timestamp(),
                                    },
                                    uptime_ms(),
                                );
                                pending.extend(next);
                                if is_terminal {
                                    break;
                                }
                            }
                            Ok(_) => {}
                            Err(e) => return Err(format!("Provider event: {e}")),
                        }
                    }
                }
                KernelEffect::InvokeTool { call, .. } => {
                    let (exit_code, output) = eval_device_tool(tools, &call);
                    let next = kernel.step(
                        KernelEvent::ToolFinished {
                            call_id: call.id,
                            exit_code,
                            is_error: exit_code != 0,
                            output,
                            media: Vec::new(),
                            ctl_frames: Vec::new(),
                            ts: timestamp(),
                        },
                        uptime_ms(),
                    );
                    pending.extend(next);
                }
                KernelEffect::CycleFailed { reason, .. } => {
                    return Err(format_failure(&reason));
                }
                _ => {}
            }
        }
    }
    Ok(())
}
