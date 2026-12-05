//! Browser WebAssembly host adapter for `anix-kernel` + `anix-transport`.
//!
//! Drives the pure Sans-I/O [`AgentKernel`] directly from native JS Promises / `async`
//! without `Waker::noop()`, callback traits, or per-turn `IrStream` cloning.

use std::collections::BTreeMap;
use std::fmt::Display;

use anix_kernel::{
    AgentKernel, KernelConfig, KernelEffect, KernelEvent, KernelFailure, SessionState,
};
use anix_proto::IR_VERSION;
use anix_proto::ir::{
    HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode, ToolCall, ToolDef,
};
use anix_proto::provider::ProviderEvent;
use anix_proto::wal::{WalConfigSnapshot, WalEvent};
use anix_transport::codec::{envelope as env_codec, jsonl};
use js_sys::{Date, Function, Promise};
use serde_json::json;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

const DEFAULT_MAX_TURNS: u32 = 4;
const SESSION_MAX_TURNS: u32 = 8;

#[wasm_bindgen]
pub fn anix_version() -> String {
    format!(
        "{} (Rust WebAssembly, anix-kernel IR {IR_VERSION})",
        env!("CARGO_PKG_VERSION")
    )
}

fn js_err(message: impl Display) -> JsValue {
    JsValue::from_str(&message.to_string())
}

fn now_ms() -> u64 {
    Date::now().max(0.0) as u64
}

fn timestamp() -> Result<String, JsValue> {
    Date::new_0()
        .to_iso_string()
        .as_string()
        .ok_or_else(|| js_err("could not read browser clock"))
}

fn browser_header(tools: Vec<ToolDef>, max_turns: u32) -> IrHeader {
    IrHeader {
        ir_version: IR_VERSION,
        record_type: HeaderTag::Header,
        tools,
        max_output_tokens: Some(768),
        params: BTreeMap::new(),
        meta: IrMeta {
            stderr_mode: StderrMode::Auto,
            output_mode: Some(OutputMode::Reply),
            cwd: "/".into(),
            turn_budget: Some(max_turns),
            extra: BTreeMap::new(),
        },
        extra: BTreeMap::new(),
    }
}

fn format_failure(failure: &KernelFailure) -> String {
    match failure {
        KernelFailure::MaxTurns => "maximum turns exhausted".into(),
        KernelFailure::MaxTokens { estimated, limit } => {
            format!("context token estimate ({estimated}) exceeds max_tokens ({limit})")
        }
        KernelFailure::InvalidRequest(reason) => reason.clone(),
        KernelFailure::Provider { code, message, .. } => format!("Provider {code}: {message}"),
        KernelFailure::EmptyProviderResponse => {
            "Provider returned neither text nor tool calls".into()
        }
        KernelFailure::GateBlocked(reason) | KernelFailure::HostError(reason) => reason.clone(),
        KernelFailure::Cancelled => "cancelled".into(),
    }
}

fn extract_js_error(value: JsValue) -> String {
    value
        .as_string()
        .or_else(|| value.dyn_ref::<js_sys::Error>().map(|e| e.message().into()))
        .unwrap_or_else(|| "Browser callback failed".into())
}

async fn call_provider(
    provider_cb: &Function,
    kernel: &AgentKernel,
    turn: u32,
) -> Result<String, JsValue> {
    let request_id = format!("wasm-{turn}-{}", kernel.session.next_node_id);
    // Zero-copy borrowed serialization directly from kernel active messages.
    let view = kernel.request_view(Some(&request_id), None, Some(80));
    let request_json = jsonl::encode_request(&view).map_err(js_err)?;
    let promise = provider_cb.call1(&JsValue::UNDEFINED, &JsValue::from_str(&request_json))?;
    JsFuture::from(Promise::resolve(&promise))
        .await?
        .as_string()
        .ok_or_else(|| js_err("Provider response must be JSONL text"))
}

async fn call_tool(invoke_cb: &Function, call: &ToolCall) -> (i32, String) {
    let Ok(arguments) = serde_json::to_string(&call.arguments) else {
        return (1, "failed to serialize tool arguments".into());
    };
    let result = invoke_cb.call2(
        &JsValue::UNDEFINED,
        &JsValue::from_str(&call.name),
        &JsValue::from_str(&arguments),
    );
    match result {
        Ok(val) => match JsFuture::from(Promise::resolve(&val)).await {
            Ok(resolved) => match resolved.as_string() {
                Some(text) => (0, text),
                None => (1, "Browser tool callback must return text".into()),
            },
            Err(err) => (1, extract_js_error(err)),
        },
        Err(err) => (1, extract_js_error(err)),
    }
}

/// Persistent in-page Anix session backed by `anix-kernel` + Tree WAL + Mailbox.
#[wasm_bindgen]
#[derive(Debug)]
pub struct BrowserSession {
    kernel: AgentKernel,
    provider: Function,
    invoke_tool: Function,
    on_delta: Option<Function>,
    wal: String,
}

#[wasm_bindgen]
impl BrowserSession {
    #[wasm_bindgen(constructor)]
    pub fn new(
        agent: String,
        session_id: String,
        provider: Function,
        tools_json: String,
        invoke_tool: Function,
    ) -> Result<BrowserSession, JsValue> {
        let tools: Vec<ToolDef> = serde_json::from_str(&tools_json).map_err(js_err)?;
        let ts = timestamp()?;
        let (session, init_wal) = SessionState::start_fresh(
            session_id,
            browser_header(tools, SESSION_MAX_TURNS),
            vec![IrMessage::system(0, agent)],
            WalConfigSnapshot {
                output: Some(OutputMode::Reply),
                ..Default::default()
            },
            true,
            &ts,
        );
        let mut wal = String::new();
        for ev in &init_wal {
            wal.push_str(&jsonl::encode_wal_event(ev).map_err(js_err)?);
            wal.push('\n');
        }
        let config = KernelConfig {
            max_turns: SESSION_MAX_TURNS,
            ..Default::default()
        };
        Ok(Self {
            kernel: AgentKernel::new(config, session, now_ms()),
            provider,
            invoke_tool,
            on_delta: None,
            wal,
        })
    }

    /// Resume a browser session from a previously persisted JSONL WAL string
    /// (automatically prunes any unclosed tool-call tail for crash safety).
    pub fn from_wal(
        wal_jsonl: String,
        fallback_session_id: String,
        provider: Function,
        tools_json: String,
        invoke_tool: Function,
    ) -> Result<BrowserSession, JsValue> {
        let tools: Vec<ToolDef> = serde_json::from_str(&tools_json).map_err(js_err)?;
        let mut events = Vec::new();
        for line in wal_jsonl.lines().filter(|l| !l.trim().is_empty()) {
            let ev: WalEvent = jsonl::decode_wal_event(line).map_err(js_err)?;
            events.push(ev);
        }
        let session = SessionState::replay_events(
            browser_header(tools, SESSION_MAX_TURNS),
            events,
            fallback_session_id,
        );
        let config = KernelConfig {
            max_turns: SESSION_MAX_TURNS,
            ..Default::default()
        };
        Ok(Self {
            kernel: AgentKernel::new(config, session, now_ms()),
            provider,
            invoke_tool,
            on_delta: None,
            wal: wal_jsonl,
        })
    }

    /// Attach an optional streaming delta callback `(kind: "text"|"reasoning", chunk: string)`.
    pub fn set_on_delta(&mut self, callback: Option<Function>) {
        self.on_delta = callback;
    }

    /// Current cumulative JSONL WAL string.
    pub fn wal(&self) -> String {
        self.wal.clone()
    }

    /// Next monotonic millisecond deadline for hold leases / idle timeout (or `None`).
    pub fn next_deadline_ms(&self) -> Option<f64> {
        self.kernel.next_deadline_ms().map(|ms| ms as f64)
    }

    /// Append a user prompt and drive one full inference cycle.
    ///
    /// On cycle error or turn-budget exhaustion, `anix-kernel` automatically rolls back any
    /// unclosed `assistant(tool_calls)` tail so follow-up calls to `send()` remain valid.
    pub async fn send(&mut self, prompt: String) -> Result<String, JsValue> {
        let initial = self.kernel.step(
            KernelEvent::SubmitPrompt {
                text: prompt,
                media: Vec::new(),
                ts: timestamp()?,
            },
            now_ms(),
        );
        self.drive_effects(initial).await
    }

    /// Deliver a transport-agnostic JSON [`MaildirEnvelope`] into this session's mailbox
    /// (enables multi-tab / WebWorker / WebSocket / iframe agent messaging).
    pub async fn receive_envelope(&mut self, envelope_json: String) -> Result<String, JsValue> {
        let envelope = env_codec::decode_json(&envelope_json).map_err(js_err)?;
        let initial = self.kernel.step(
            KernelEvent::ReceiveEnvelope {
                envelope,
                ts: timestamp()?,
            },
            now_ms(),
        );
        self.drive_effects(initial).await
    }

    /// Advance hold-lease / idle timers at the current browser clock.
    pub async fn tick(&mut self) -> Result<String, JsValue> {
        let initial = self
            .kernel
            .step(KernelEvent::Tick { ts: timestamp()? }, now_ms());
        self.drive_effects(initial).await
    }

    async fn drive_effects(&mut self, mut pending: Vec<KernelEffect>) -> Result<String, JsValue> {
        let mut replies_out: Vec<serde_json::Value> = Vec::new();
        let mut final_reply: Option<String> = None;
        let mut final_error: Option<String> = None;
        let mut turns = 0u32;

        while !pending.is_empty() {
            let batch = core::mem::take(&mut pending);
            for effect in batch {
                match effect {
                    KernelEffect::PersistWal(ev) => {
                        self.wal
                            .push_str(&jsonl::encode_wal_event(&ev).map_err(js_err)?);
                        self.wal.push('\n');
                    }
                    KernelEffect::EmitDelta { kind, text } => {
                        if let Some(ref cb) = self.on_delta {
                            let label = match kind {
                                anix_kernel::DeltaKind::Text => "text",
                                anix_kernel::DeltaKind::Reasoning => "reasoning",
                            };
                            let _ = cb.call2(
                                &JsValue::UNDEFINED,
                                &JsValue::from_str(label),
                                &JsValue::from_str(&text),
                            );
                        }
                    }
                    KernelEffect::StartInference { turn } => {
                        match call_provider(&self.provider, &self.kernel, turn).await {
                            Ok(frames_text) => {
                                let mut terminated = false;
                                for line in frames_text.lines().filter(|l| !l.trim().is_empty()) {
                                    let event: ProviderEvent =
                                        jsonl::decode_provider_event(line).map_err(js_err)?;
                                    let is_terminal = matches!(
                                        event,
                                        ProviderEvent::Done { .. } | ProviderEvent::Error { .. }
                                    );
                                    let next = self.kernel.step(
                                        KernelEvent::ProviderFrame {
                                            event,
                                            ts: timestamp()?,
                                        },
                                        now_ms(),
                                    );
                                    pending.extend(next);
                                    if is_terminal {
                                        terminated = true;
                                        break;
                                    }
                                }
                                if !terminated {
                                    let next = self.kernel.step(
                                        KernelEvent::ProviderTransportError {
                                            code: "missing_done_event".into(),
                                            message: "Provider closed without a terminal event"
                                                .into(),
                                            retryable: true,
                                            usage: None,
                                        },
                                        now_ms(),
                                    );
                                    pending.extend(next);
                                }
                            }
                            Err(err) => {
                                let next = self.kernel.step(
                                    KernelEvent::ProviderTransportError {
                                        code: "browser_provider_error".into(),
                                        message: extract_js_error(err),
                                        retryable: false,
                                        usage: None,
                                    },
                                    now_ms(),
                                );
                                pending.extend(next);
                            }
                        }
                    }
                    KernelEffect::InvokeTool { call, .. } => {
                        let (exit_code, output) = call_tool(&self.invoke_tool, &call).await;
                        let next = self.kernel.step(
                            KernelEvent::ToolFinished {
                                call_id: call.id,
                                exit_code,
                                is_error: exit_code != 0,
                                output,
                                media: Vec::new(),
                                ctl_frames: Vec::new(),
                                ts: timestamp()?,
                            },
                            now_ms(),
                        );
                        pending.extend(next);
                    }
                    KernelEffect::SendReply {
                        reply_to,
                        in_reply_to,
                        body,
                        exit_code,
                    } => {
                        replies_out.push(json!({
                            "reply_to": reply_to,
                            "in_reply_to": in_reply_to,
                            "body": body,
                            "exit_code": exit_code,
                        }));
                    }
                    KernelEffect::CycleCompleted { turns: t, reply } => {
                        turns = t;
                        final_reply = Some(reply);
                    }
                    KernelEffect::CycleFailed { reason, turns: t } => {
                        turns = t;
                        final_error = Some(format_failure(&reason));
                    }
                    KernelEffect::NeedCompact { .. }
                    | KernelEffect::NeedFoldSummary { .. }
                    | KernelEffect::AckEnvelopes { .. }
                    | KernelEffect::HoldStarted { .. }
                    | KernelEffect::HoldReleased { .. }
                    | KernelEffect::HoldExpired { .. }
                    | KernelEffect::FoldCommitted { .. }
                    | KernelEffect::PlanUpdated { .. }
                    | KernelEffect::SubagentUpdated { .. }
                    | KernelEffect::Warning(_)
                    | KernelEffect::IdleTimeout => {}
                }
            }
        }

        Ok(json!({
            "reply": final_reply,
            "turns": turns,
            "wal": self.wal,
            "error": final_error,
            "replies": replies_out,
        })
        .to_string())
    }
}

/// One-shot browser entry point preserving backwards compatibility with the demo page.
#[wasm_bindgen]
pub async fn run_agent(
    agent: String,
    prompt: String,
    session_id: String,
    provider: Function,
    tools_json: String,
    invoke_tool: Function,
) -> Result<String, JsValue> {
    let mut session = BrowserSession::new(agent, session_id, provider, tools_json, invoke_tool)?;
    session.kernel.config.max_turns = DEFAULT_MAX_TURNS;
    let raw = session.send(prompt).await?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).map_err(js_err)?;
    if let Some(err) = parsed.get("error").and_then(|v| v.as_str()) {
        return Err(js_err(err));
    }
    Ok(raw)
}
