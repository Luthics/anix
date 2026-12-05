//! Browser WebAssembly host adapter for `anix-kernel`, `anix-transport`, and `anix-llm-codec`.
//!
//! Drives the pure Sans-I/O [`AgentKernel`] and [`StreamDecoder`] directly from native JS
//! Promises / `fetch()` / `ReadableStream` without `Waker::noop()`, callback traits,
//! per-turn `IrStream` cloning, or a backend `anix-provider` process.

use std::collections::BTreeMap;
use std::fmt::Display;

use anix_kernel::{
    AgentKernel, KernelConfig, KernelEffect, KernelEvent, KernelFailure, SessionState,
};
use anix_llm_codec::{
    Auth, Dialect, EncodeOptions, ResolvedMedia, ResponseKind, StreamDecoder, classify_http_error,
    decode_models_response, encode_models_request, encode_request,
};
use anix_proto::IR_VERSION;
use anix_proto::ir::{
    HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode, ToolCall, ToolDef,
};
use anix_proto::provider::{ProviderEvent, ProviderRequestEnvelope, ProviderRequestRef};
use anix_proto::wal::{WalConfigSnapshot, WalEvent};
use anix_transport::codec::{envelope as env_codec, jsonl};
use js_sys::{Date, Function, Promise};
use serde::Deserialize;
use serde_json::{Value, json};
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

fn parse_dialect(raw: &str) -> Result<Dialect, JsValue> {
    Dialect::from_name(raw).ok_or_else(|| {
        js_err(format!(
            "unknown dialect `{raw}` (expected: openai-responses, openai-compat, anthropic)"
        ))
    })
}

#[derive(Default, Deserialize)]
struct WasmEncodeOptions {
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    browser_direct: bool,
    #[serde(default)]
    extra_headers: Vec<(String, String)>,
    #[serde(default)]
    media_base64: BTreeMap<String, String>,
}

impl WasmEncodeOptions {
    fn parse(raw: &str) -> Result<Self, JsValue> {
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(raw).map_err(|e| js_err(format!("invalid options_json: {e}")))
    }

    fn as_encode_options(&self) -> EncodeOptions<'_> {
        EncodeOptions {
            base_url: self.base_url.as_deref(),
            api_key: self.api_key.as_deref(),
            auth: None,
            model: self.model.as_deref(),
            session_id: self.session_id.as_deref(),
            browser_direct: self.browser_direct,
            extra_headers: self.extra_headers.clone(),
        }
    }

    fn resolved_media(&self) -> ResolvedMedia {
        let mut resolved = ResolvedMedia::new();
        for (path, b64) in &self.media_base64 {
            resolved.insert_base64(path.clone(), b64.clone());
        }
        resolved
    }
}

fn parse_headers_json(raw: &str) -> Result<Vec<(String, String)>, JsValue> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let val: Value =
        serde_json::from_str(raw).map_err(|e| js_err(format!("invalid headers_json: {e}")))?;
    match val {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let pair = item
                    .as_array()
                    .ok_or_else(|| js_err("header entry must be a [name, value] array"))?;
                if pair.len() != 2 {
                    return Err(js_err("header entry must have exactly 2 strings"));
                }
                let k = pair[0]
                    .as_str()
                    .ok_or_else(|| js_err("header name must be a string"))?;
                let v = pair[1]
                    .as_str()
                    .ok_or_else(|| js_err("header value must be a string"))?;
                out.push((k.to_owned(), v.to_owned()));
            }
            Ok(out)
        }
        Value::Object(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map {
                let s = v
                    .as_str()
                    .ok_or_else(|| js_err(format!("header `{k}` value must be a string")))?;
                out.push((k, s.to_owned()));
            }
            Ok(out)
        }
        _ => Err(js_err(
            "headers_json must be a JSON object or [[k,v]] array",
        )),
    }
}

/// Encode a canonical `ProviderRequestEnvelope` JSON into an upstream HTTP request
/// (`{ method, url, headers, body, has_media, warnings }`) for direct browser `fetch()`.
#[wasm_bindgen]
pub fn encode_llm_request(
    dialect: &str,
    request_json: &str,
    options_json: &str,
) -> Result<String, JsValue> {
    let dialect = parse_dialect(dialect)?;
    let envelope: ProviderRequestEnvelope = serde_json::from_str(request_json)
        .map_err(|e| js_err(format!("invalid request_json: {e}")))?;
    let opts = WasmEncodeOptions::parse(options_json)?;
    let encode_opts = opts.as_encode_options();
    let media = opts.resolved_media();

    let req_model = envelope.model.clone();
    let req_sid = envelope.session_id.clone();
    let req_id = envelope.request_id.clone();
    let timeout_sec = envelope.timeout_sec;
    let stream = envelope.into_ir_stream();
    let view = ProviderRequestRef::new(
        &stream.header,
        &stream.messages,
        req_id.as_deref(),
        req_sid.as_deref(),
        req_model.as_deref(),
        timeout_sec,
    );

    let encoded = encode_request(dialect, &view, &encode_opts, &media).map_err(js_err)?;
    serde_json::to_string(&encoded).map_err(js_err)
}

/// Encode an upstream `/models` discovery HTTP `GET` request.
#[wasm_bindgen]
pub fn encode_llm_models_request(dialect: &str, options_json: &str) -> Result<String, JsValue> {
    let dialect = parse_dialect(dialect)?;
    let opts = WasmEncodeOptions::parse(options_json)?;
    let auth = opts
        .api_key
        .as_deref()
        .map(|k| Auth::for_dialect(dialect, k))
        .unwrap_or(Auth::None);
    let encoded =
        encode_models_request(dialect, opts.base_url.as_deref(), auth, opts.browser_direct);
    serde_json::to_string(&encoded).map_err(js_err)
}

/// Decode an upstream `/models` JSON payload into standardized `ListedModel[]` JSON.
#[wasm_bindgen]
pub fn decode_llm_models_response(raw_json: &str) -> Result<String, JsValue> {
    let models = decode_models_response(raw_json).map_err(js_err)?;
    serde_json::to_string(&models).map_err(js_err)
}

/// Classify a non-2xx HTTP status and response body into a canonical `ProviderEvent::Error` JSON.
#[wasm_bindgen]
pub fn classify_llm_http_error(
    status: u16,
    body: &str,
    request_has_media: bool,
) -> Result<String, JsValue> {
    let event = classify_http_error(status, body, request_has_media);
    serde_json::to_string(&event).map_err(js_err)
}

/// Stateful incremental SSE / JSON response decoder for browser `ReadableStream` chunks.
#[wasm_bindgen]
#[derive(Debug)]
pub struct LlmStreamDecoder {
    inner: StreamDecoder,
}

#[wasm_bindgen]
impl LlmStreamDecoder {
    #[wasm_bindgen(constructor)]
    pub fn new(dialect: &str) -> Result<LlmStreamDecoder, JsValue> {
        let dialect = parse_dialect(dialect)?;
        Ok(Self {
            inner: StreamDecoder::new(dialect),
        })
    }

    /// Inspect HTTP response headers (`{...}` or `[[k, v], ...]`) to capture `x-codex-turn-state`
    /// and auto-detect `application/json` fallback. Returns `"event_stream"` or `"json"`.
    pub fn on_response_headers(&mut self, headers_json: &str) -> Result<String, JsValue> {
        let owned = parse_headers_json(headers_json)?;
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let kind = self.inner.on_response_headers(&refs);
        Ok(match kind {
            ResponseKind::EventStream => "event_stream".into(),
            ResponseKind::Json => "json".into(),
        })
    }

    /// Feed raw bytes (`Uint8Array`) from a `fetch()` `ReadableStream` reader and return a
    /// JSON array of decoded [`ProviderEvent`]s.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<String, JsValue> {
        let mut out = Vec::new();
        self.inner.feed(chunk, &mut out);
        serde_json::to_string(&out).map_err(js_err)
    }

    /// Signal clean EOF and flush final [`ProviderEvent`]s (guaranteeing `done` or `error`).
    pub fn finish(&mut self) -> Result<String, JsValue> {
        let mut out = Vec::new();
        self.inner.finish(&mut out);
        serde_json::to_string(&out).map_err(js_err)
    }

    pub fn is_terminated(&self) -> bool {
        self.inner.is_terminated()
    }

    pub fn had_error(&self) -> bool {
        self.inner.had_error()
    }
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

#[derive(Deserialize)]
struct KernelInitOptions {
    #[serde(default = "default_session_id")]
    session_id: String,
    #[serde(default)]
    system_prompt: String,
    #[serde(default)]
    tools: Vec<ToolDef>,
    #[serde(default = "default_cwd")]
    cwd: String,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    ts: String,
    #[serde(default = "default_true")]
    tree_mode: bool,
    #[serde(default)]
    config: KernelConfig,
}

fn default_session_id() -> String {
    "wasm-session".into()
}

fn default_cwd() -> String {
    "/".into()
}

const fn default_true() -> bool {
    true
}

impl KernelInitOptions {
    fn to_header(&self) -> IrHeader {
        IrHeader {
            ir_version: IR_VERSION,
            record_type: HeaderTag::Header,
            tools: self.tools.clone(),
            max_output_tokens: self.max_output_tokens,
            params: BTreeMap::new(),
            meta: IrMeta {
                stderr_mode: StderrMode::Auto,
                output_mode: Some(OutputMode::Reply),
                cwd: self.cwd.clone(),
                turn_budget: Some(self.config.max_turns),
                extra: BTreeMap::new(),
            },
            extra: BTreeMap::new(),
        }
    }
}

/// Low-level Sans-I/O kernel handle for hosts driving their own streaming `fetch()` /
/// `ReadableStream` + [`LlmStreamDecoder`] loop (real-time deltas, zero `IrStream` cloning).
#[wasm_bindgen]
#[derive(Debug)]
pub struct WasmKernel {
    inner: AgentKernel,
    init_wal: String,
}

#[wasm_bindgen]
impl WasmKernel {
    #[wasm_bindgen(constructor)]
    pub fn new(init_json: &str, now_ms: f64) -> Result<WasmKernel, JsValue> {
        let opts: KernelInitOptions = serde_json::from_str(init_json)
            .map_err(|e| js_err(format!("invalid init_json: {e}")))?;
        let header = opts.to_header();
        let initial_msgs = if opts.system_prompt.is_empty() {
            Vec::new()
        } else {
            vec![IrMessage::system(0, opts.system_prompt)]
        };
        let (session, wal_events) = SessionState::start_fresh(
            opts.session_id,
            header,
            initial_msgs,
            WalConfigSnapshot {
                output: Some(OutputMode::Reply),
                ..Default::default()
            },
            opts.tree_mode,
            &opts.ts,
        );
        let mut init_wal = String::new();
        for ev in &wal_events {
            init_wal.push_str(&jsonl::encode_wal_event(ev).map_err(js_err)?);
            init_wal.push('\n');
        }
        Ok(Self {
            inner: AgentKernel::new(opts.config, session, now_ms.max(0.0) as u64),
            init_wal,
        })
    }

    pub fn from_wal(init_json: &str, wal_jsonl: &str, now_ms: f64) -> Result<WasmKernel, JsValue> {
        let opts: KernelInitOptions = serde_json::from_str(init_json)
            .map_err(|e| js_err(format!("invalid init_json: {e}")))?;
        let header = opts.to_header();
        let mut events = Vec::new();
        for line in wal_jsonl.lines().filter(|l| !l.trim().is_empty()) {
            events.push(jsonl::decode_wal_event(line).map_err(js_err)?);
        }
        let session = SessionState::replay_events(header, events, opts.session_id);
        Ok(Self {
            inner: AgentKernel::new(opts.config, session, now_ms.max(0.0) as u64),
            init_wal: String::new(),
        })
    }

    /// Initial WAL JSONL lines produced by `new()`.
    pub fn init_wal(&self) -> String {
        self.init_wal.clone()
    }

    /// Advance the Sans-I/O state machine with one JSON-encoded `KernelEvent` and return a
    /// JSON array of `KernelEffect`s.
    pub fn step(&mut self, event_json: &str, now_ms: f64) -> Result<String, JsValue> {
        let event: KernelEvent = serde_json::from_str(event_json)
            .map_err(|e| js_err(format!("invalid event_json: {e}")))?;
        let effects = self.inner.step(event, now_ms.max(0.0) as u64);
        serde_json::to_string(&effects).map_err(js_err)
    }

    /// Encode the current turn's active messages directly into an upstream HTTP request
    /// (`{ method, url, headers, body, has_media, warnings }`) with zero `IrStream` cloning.
    pub fn encode_http_request(
        &self,
        dialect: &str,
        options_json: &str,
    ) -> Result<String, JsValue> {
        let dialect = parse_dialect(dialect)?;
        let opts = WasmEncodeOptions::parse(options_json)?;
        let encode_opts = opts.as_encode_options();
        let media = {
            let mut m = ResolvedMedia::new();
            for (path, b64) in &opts.media_base64 {
                m.insert_base64(path.clone(), b64.clone());
            }
            m
        };
        let view = self.inner.request_view(None, opts.model.as_deref(), None);
        let encoded = encode_request(dialect, &view, &encode_opts, &media).map_err(js_err)?;
        serde_json::to_string(&encoded).map_err(js_err)
    }

    pub fn next_deadline_ms(&self) -> Option<f64> {
        self.inner.next_deadline_ms().map(|ms| ms as f64)
    }

    pub fn phase_json(&self) -> Result<String, JsValue> {
        serde_json::to_string(&self.inner.phase()).map_err(js_err)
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
