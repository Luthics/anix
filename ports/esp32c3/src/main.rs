//! Bare-metal ESP32-C3 (RISC-V) HAL for `anix-kernel`.
//!
//! All agent loop orchestration, serial wire framing, in-band compaction, and persistent mailbox
//! loops live once in `anix_transport::runner`. This crate only bridges `esp_hal` UART0 and the
//! bounded device expression tool table to [`SerialPortHost`].

#![no_std]
#![no_main]

extern crate alloc;

use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::panic::PanicInfo;

use anix_proto::ir::{OutputMode, ToolCall, ToolDef};
use anix_proto::wal::{WalConfigSnapshot, WalEvent};
use anix_transport::ToolInvocationResult;
use anix_transport::codec::serial_wire::{self, SerialFrame};
use anix_transport::runner::{
    self, KernelRunner, MAX_WIRE_LINE_BYTES, SerialPortHost, SessionSpec,
};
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
    let mut host = Esp32Host::new(uart);
    if let Err(error) = run_device(&mut host) {
        let _ = runner::send_frame(&mut host, &SerialFrame::Error(error));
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
    #[serde(default)]
    model: Option<String>,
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

struct Esp32Host<'d> {
    uart: Uart<'d, Blocking>,
    line: Vec<u8>,
    tools: BTreeMap<String, Expression>,
}

impl<'d> Esp32Host<'d> {
    fn new(uart: Uart<'d, Blocking>) -> Self {
        Self {
            uart,
            line: Vec::new(),
            tools: BTreeMap::new(),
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
}

impl<'d> SerialPortHost for Esp32Host<'d> {
    fn now_ms(&self) -> u64 {
        uptime_ms()
    }

    fn timestamp(&self) -> String {
        timestamp()
    }

    fn send_line(&mut self, line: &str) -> Result<()> {
        self.write_all(line.as_bytes())?;
        self.write_all(b"\n")?;
        self.uart
            .flush()
            .map_err(|error| format!("UART flush: {error:?}"))
    }

    fn recv_line(&mut self, max_bytes: usize) -> Result<Option<String>> {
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
                    let text =
                        core::str::from_utf8(&self.line).map_err(|_| "invalid UTF-8 on UART0")?;
                    return Ok(Some(String::from(text)));
                }
                b'\r' => {}
                b if self.line.len() < max_bytes => self.line.push(b),
                _ => return Err(format!("UART line exceeds {max_bytes} bytes")),
            }
        }
    }

    /// Stream WAL directly out UART0 (zero duplicate WAL buffer in 144 KiB SRAM).
    fn persist_wal(&mut self, event: &WalEvent) -> Result<()> {
        runner::send_frame(self, &SerialFrame::Wal(event.clone()))
    }

    fn invoke_tool(&mut self, _assistant_turn: u64, call: &ToolCall) -> ToolInvocationResult {
        match self.tools.get(&call.name) {
            Some(expr) => match expr.evaluate(&call.arguments) {
                Ok(value) => {
                    let text = tool_text(value);
                    if text.len() > 2048 {
                        ToolInvocationResult {
                            exit_code: 1,
                            is_error: true,
                            output: "device tool output exceeds 2048 bytes".into(),
                            ..Default::default()
                        }
                    } else {
                        ToolInvocationResult {
                            exit_code: 0,
                            is_error: false,
                            output: text,
                            ..Default::default()
                        }
                    }
                }
                Err(reason) => ToolInvocationResult {
                    exit_code: 1,
                    is_error: true,
                    output: reason,
                    ..Default::default()
                },
            },
            None => ToolInvocationResult {
                exit_code: 2,
                is_error: true,
                output: format!("Unknown device tool: {}", call.name),
                ..Default::default()
            },
        }
    }
}

fn run_device(host: &mut Esp32Host<'_>) -> Result<()> {
    // 1. Canonical UART handshake.
    runner::handshake(host, "esp32c3")?;

    // 2. Receive device session manifest.
    let session_cfg: SessionConfig = loop {
        let Some(raw) = host.recv_line(MAX_WIRE_LINE_BYTES)? else {
            return Err("UART closed before session manifest".into());
        };
        if raw.is_empty() || raw == serial_wire::PREFIX_START {
            continue;
        }
        match serial_wire::decode(&raw) {
            Ok(SerialFrame::SessionJson(json)) => {
                break serde_json::from_str(&json)
                    .map_err(|error| format!("invalid session: {error}"))?;
            }
            _ => return Err("expected a session configuration".into()),
        }
    };

    let mut tool_defs = Vec::with_capacity(session_cfg.tools.len());
    for tool in session_cfg.tools {
        let name = tool.definition.name.clone();
        if host.tools.insert(name, tool.expression).is_some() {
            return Err("duplicate device tool".into());
        }
        tool_defs.push(tool.definition);
    }

    let spec = SessionSpec {
        session_id: session_cfg.id,
        req_prefix: String::from("esp32c3"),
        model: session_cfg.model,
        system_prompt: session_cfg.agent,
        tools: tool_defs,
        max_turns: MAX_TURNS,
        max_output_tokens: Some(512),
        wal_config: WalConfigSnapshot {
            output: Some(OutputMode::Reply),
            ..Default::default()
        },
        compact_threshold_tokens: None,
        context_limit_tokens: None,
    };

    let mut kernel_runner = KernelRunner::open(host, spec, &[])?;

    // 3. Drive initial prompt cycle.
    kernel_runner.submit_prompt(host, session_cfg.prompt)?;
    runner::send_frame(host, &SerialFrame::Complete)?;

    // 4. Persistent UART Mailbox loop: accept follow-up `ANIX MSG <envelope_json>` frames.
    kernel_runner.run_envelope_loop(host)
}
