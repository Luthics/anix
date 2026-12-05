//! C ABI shared/static library (`libanix.so` / `libanix.dylib` / `anix.dll`) exposing the
//! pure Sans-I/O [`anix_kernel::AgentKernel`] and [`anix_llm_codec`] wire codec.
//!
//! Safety guarantees:
//! - Every `extern "C"` entry point catches panics via [`std::panic::catch_unwind`].
//! - All returned heap strings are allocated via [`CString::into_raw`] and freed via
//!   [`anix_string_free`].
//! - Null pointers are checked defensively and reported through [`anix_last_error`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use anix_kernel::{AgentKernel, KernelConfig, KernelEvent, SessionState};
use anix_llm_codec::{
    Auth, Dialect, EncodeOptions, ResolvedMedia, ResponseKind, StreamDecoder, classify_http_error,
    decode_models_response, encode_models_request, encode_request,
};
use anix_proto::IR_VERSION;
use anix_proto::ir::{HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode, ToolDef};
use anix_proto::provider::{ProviderRequestEnvelope, ProviderRequestRef};
use anix_proto::wal::{WalConfigSnapshot, WalEvent};
use anix_transport::codec::jsonl;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const VERSION_CSTR: &CStr = match CStr::from_bytes_with_nul(
    concat!(env!("CARGO_PKG_VERSION"), " (anix-kernel IR 1)\0").as_bytes(),
) {
    Ok(s) => s,
    Err(_) => unreachable!(),
};
const ABI_VERSION: u32 = 1;

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn clear_error() {
    LAST_ERROR.with(|slot| *slot.borrow_mut() = None);
}

fn set_error(msg: impl AsRef<str>) {
    let clean = msg.as_ref().replace('\0', " ");
    let cstr = CString::new(clean).unwrap_or_else(|_| c"unknown error".to_owned());
    LAST_ERROR.with(|slot| *slot.borrow_mut() = Some(cstr));
}

fn ffi_ptr<T>(fn_name: &str, body: impl FnOnce() -> Result<*mut T, String>) -> *mut T {
    clear_error();
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(err)) => {
            set_error(err);
            ptr::null_mut()
        }
        Err(_) => {
            set_error(format!("panic inside {fn_name}"));
            ptr::null_mut()
        }
    }
}

fn ffi_string(fn_name: &str, body: impl FnOnce() -> Result<String, String>) -> *mut c_char {
    ffi_ptr(fn_name, || {
        CString::new(body()?)
            .map(CString::into_raw)
            .map_err(|_| "serialized output contained an interior NUL byte".to_owned())
    })
}

fn ffi_json<T: Serialize>(
    fn_name: &str,
    label: &str,
    body: impl FnOnce() -> Result<T, String>,
) -> *mut c_char {
    ffi_string(fn_name, || {
        serde_json::to_string(&body()?).map_err(|e| format!("failed to serialize {label}: {e}"))
    })
}

unsafe fn read_required_str<'a>(ptr: *const c_char, name: &str) -> Result<&'a str, String> {
    if ptr.is_null() {
        return Err(format!("`{name}` must not be NULL"));
    }
    // SAFETY: Caller promises `ptr` points to a valid NUL-terminated C string.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| format!("`{name}` must be valid UTF-8"))
}

unsafe fn read_optional_str<'a>(ptr: *const c_char, name: &str) -> Result<Option<&'a str>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: Caller promises non-NULL `ptr` points to a valid NUL-terminated C string.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map(Some)
        .map_err(|_| format!("`{name}` must be valid UTF-8"))
}

fn parse_dialect(raw: &str) -> Result<Dialect, String> {
    Dialect::from_name(raw).ok_or_else(|| {
        format!("unknown dialect `{raw}` (expected: openai-responses, openai-compat, anthropic)")
    })
}

#[derive(Default, Deserialize)]
struct CapiEncodeOptions {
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

impl CapiEncodeOptions {
    fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::default()),
            Some(s) => serde_json::from_str(s).map_err(|e| format!("invalid options_json: {e}")),
        }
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

fn parse_headers_json(raw: Option<&str>) -> Result<Vec<(String, String)>, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    let val: Value = serde_json::from_str(s).map_err(|e| format!("invalid headers_json: {e}"))?;
    match val {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let pair = item
                    .as_array()
                    .ok_or_else(|| "header entry must be a [name, value] array".to_owned())?;
                if pair.len() != 2 {
                    return Err("header entry must have exactly 2 strings".to_owned());
                }
                let k = pair[0]
                    .as_str()
                    .ok_or_else(|| "header name must be a string".to_owned())?;
                let v = pair[1]
                    .as_str()
                    .ok_or_else(|| "header value must be a string".to_owned())?;
                out.push((k.to_owned(), v.to_owned()));
            }
            Ok(out)
        }
        Value::Object(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map {
                let sv = v
                    .as_str()
                    .ok_or_else(|| format!("header `{k}` value must be a string"))?;
                out.push((k, sv.to_owned()));
            }
            Ok(out)
        }
        _ => Err("headers_json must be a JSON object or [[k,v]] array".to_owned()),
    }
}

#[derive(Deserialize)]
struct InitOptions {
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
    "capi-session".into()
}

fn default_cwd() -> String {
    "/".into()
}

const fn default_true() -> bool {
    true
}

impl InitOptions {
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

/// Opaque C handle wrapping [`AgentKernel`].
pub struct AnixKernel {
    inner: AgentKernel,
}

/// Opaque C handle wrapping [`StreamDecoder`].
pub struct AnixLlmDecoder {
    inner: StreamDecoder,
}

/// Static version string. Do not free.
#[unsafe(no_mangle)]
pub extern "C" fn anix_version() -> *const c_char {
    VERSION_CSTR.as_ptr()
}

/// Numeric C ABI version for runtime compatibility checks (`0.x` releases may bump on breaking changes).
#[unsafe(no_mangle)]
pub extern "C" fn anix_abi_version() -> u32 {
    ABI_VERSION
}

/// Thread-local last error string, or NULL when the last call succeeded. Do not free.
#[unsafe(no_mangle)]
pub extern "C" fn anix_last_error() -> *const c_char {
    LAST_ERROR.with(|slot| match slot.borrow().as_ref() {
        Some(c) => c.as_ptr(),
        None => ptr::null(),
    })
}

/// Create a fresh [`AnixKernel`] handle from a JSON configuration string.
///
/// # Safety
/// - `init_json` must be a valid NUL-terminated UTF-8 string.
/// - `out_init_wal_jsonl`, if non-NULL, must point to writable memory for a `*mut c_char`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_kernel_new(
    init_json: *const c_char,
    now_ms: u64,
    out_init_wal_jsonl: *mut *mut c_char,
) -> *mut AnixKernel {
    ffi_ptr("anix_kernel_new", || {
        // SAFETY: Preconditions documented on `anix_kernel_new`.
        let raw = unsafe { read_required_str(init_json, "init_json") }?;
        let opts: InitOptions =
            serde_json::from_str(raw).map_err(|e| format!("invalid init_json: {e}"))?;
        let header = opts.to_header();
        let initial_msgs = if opts.system_prompt.is_empty() {
            Vec::new()
        } else {
            vec![IrMessage::system(0, opts.system_prompt)]
        };
        let (session, init_wal) = SessionState::start_fresh(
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

        if !out_init_wal_jsonl.is_null() {
            let mut buf = String::new();
            for ev in &init_wal {
                buf.push_str(&jsonl::encode_wal_event(ev).map_err(|e| format!("WAL encode: {e}"))?);
                buf.push('\n');
            }
            let cptr = CString::new(buf)
                .map(CString::into_raw)
                .map_err(|_| "serialized WAL contained an interior NUL byte".to_owned())?;
            // SAFETY: Caller passed a valid writable out-pointer.
            unsafe {
                *out_init_wal_jsonl = cptr;
            }
        }

        Ok(Box::into_raw(Box::new(AnixKernel {
            inner: AgentKernel::new(opts.config, session, now_ms),
        })))
    })
}

/// Restore an [`AnixKernel`] handle by replaying previously persisted WAL JSONL lines.
///
/// # Safety
/// - `init_json` and `wal_jsonl` must be valid NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_kernel_from_wal(
    init_json: *const c_char,
    wal_jsonl: *const c_char,
    now_ms: u64,
) -> *mut AnixKernel {
    ffi_ptr("anix_kernel_from_wal", || {
        // SAFETY: Preconditions documented on `anix_kernel_from_wal`.
        let raw_init = unsafe { read_required_str(init_json, "init_json") }?;
        let raw_wal = unsafe { read_required_str(wal_jsonl, "wal_jsonl") }?;
        let opts: InitOptions =
            serde_json::from_str(raw_init).map_err(|e| format!("invalid init_json: {e}"))?;
        let header = opts.to_header();

        let mut events: Vec<WalEvent> = Vec::new();
        for (idx, line) in raw_wal.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let ev = jsonl::decode_wal_event(line)
                .map_err(|e| format!("invalid WAL line {}: {e}", idx + 1))?;
            events.push(ev);
        }

        let session = SessionState::replay_events(header, events, opts.session_id);
        Ok(Box::into_raw(Box::new(AnixKernel {
            inner: AgentKernel::new(opts.config, session, now_ms),
        })))
    })
}

/// Destroy an [`AnixKernel`] handle. Passing NULL is a safe no-op.
///
/// # Safety
/// `kernel` must be NULL or a live pointer returned by `anix_kernel_new` / `anix_kernel_from_wal`
/// and must not be used after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_kernel_free(kernel: *mut AnixKernel) {
    if kernel.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Pointer was allocated via `Box::into_raw` by this library.
        unsafe {
            drop(Box::from_raw(kernel));
        }
    }));
}

/// Feed one JSON-encoded [`KernelEvent`] into the state machine and return a JSON array of
/// [`anix_kernel::KernelEffect`]s.
///
/// # Safety
/// - `kernel` must be a valid pointer returned by `anix_kernel_new` / `anix_kernel_from_wal`.
/// - `event_json` must be a valid NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_kernel_step(
    kernel: *mut AnixKernel,
    event_json: *const c_char,
    now_ms: u64,
) -> *mut c_char {
    ffi_json("anix_kernel_step", "effects", || {
        if kernel.is_null() {
            return Err("`kernel` must not be NULL".to_owned());
        }
        // SAFETY: Preconditions documented on `anix_kernel_step`.
        let raw_event = unsafe { read_required_str(event_json, "event_json") }?;
        let event: KernelEvent =
            serde_json::from_str(raw_event).map_err(|e| format!("invalid event_json: {e}"))?;
        // SAFETY: Caller guarantees exclusive access to live `kernel`.
        Ok(unsafe { &mut *kernel }.inner.step(event, now_ms))
    })
}

/// Serialize the current turn's Canonical Provider Request directly from the kernel's borrowed
/// active slice (zero internal `IrStream` cloning).
///
/// # Safety
/// - `kernel` must be a valid pointer returned by `anix_kernel_new` / `anix_kernel_from_wal`.
/// - `request_id` and `model` must be NULL or valid NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_kernel_request_json(
    kernel: *const AnixKernel,
    request_id: *const c_char,
    model: *const c_char,
    timeout_sec: u64,
) -> *mut c_char {
    ffi_string("anix_kernel_request_json", || {
        if kernel.is_null() {
            return Err("`kernel` must not be NULL".to_owned());
        }
        // SAFETY: Preconditions documented on `anix_kernel_request_json`.
        let req_id = unsafe { read_optional_str(request_id, "request_id") }?;
        let model_opt = unsafe { read_optional_str(model, "model") }?;
        let timeout_opt = (timeout_sec > 0).then_some(timeout_sec);
        // SAFETY: Caller guarantees live shared reference to `kernel`.
        let view = unsafe { &*kernel }
            .inner
            .request_view(req_id, model_opt, timeout_opt);
        jsonl::encode_request(&view).map_err(|e| format!("failed to encode request: {e}"))
    })
}

/// Encode the current turn's active messages directly into an upstream LLM HTTP request
/// (`{ method, url, headers, body, has_media, warnings }`) without cloning `IrStream`.
///
/// # Safety
/// - `kernel` must be a valid pointer returned by `anix_kernel_new` / `anix_kernel_from_wal`.
/// - `dialect` must be a valid NUL-terminated UTF-8 string.
/// - `options_json` must be NULL or a valid NUL-terminated UTF-8 JSON object string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_kernel_encode_http_request(
    kernel: *const AnixKernel,
    dialect: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    ffi_json("anix_kernel_encode_http_request", "HTTP request", || {
        if kernel.is_null() {
            return Err("`kernel` must not be NULL".to_owned());
        }
        // SAFETY: Preconditions documented on `anix_kernel_encode_http_request`.
        let dialect = parse_dialect(unsafe { read_required_str(dialect, "dialect") }?)?;
        let opts =
            CapiEncodeOptions::parse(unsafe { read_optional_str(options_json, "options_json") }?)?;
        let encode_opts = opts.as_encode_options();
        let media = opts.resolved_media();
        // SAFETY: Caller guarantees live shared reference to `kernel`.
        let view = unsafe { &*kernel }
            .inner
            .request_view(None, opts.model.as_deref(), None);
        encode_request(dialect, &view, &encode_opts, &media)
            .map_err(|e| format!("failed to encode HTTP request: {e}"))
    })
}

/// Return the earliest monotonic millisecond deadline for hold leases or idle timeout, or `-1`
/// if none is active.
///
/// # Safety
/// `kernel` must be NULL or a valid pointer returned by `anix_kernel_new` / `anix_kernel_from_wal`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_kernel_next_deadline_ms(kernel: *const AnixKernel) -> i64 {
    if kernel.is_null() {
        return -1;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees live pointer.
        match unsafe { &*kernel }.inner.next_deadline_ms() {
            Some(ms) => i64::try_from(ms).unwrap_or(i64::MAX),
            None => -1,
        }
    }))
    .unwrap_or(-1)
}

/// Return the current [`anix_kernel::KernelPhase`] encoded as JSON.
///
/// # Safety
/// `kernel` must be a valid pointer returned by `anix_kernel_new` / `anix_kernel_from_wal`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_kernel_phase_json(kernel: *const AnixKernel) -> *mut c_char {
    ffi_json("anix_kernel_phase_json", "phase", || {
        if kernel.is_null() {
            return Err("`kernel` must not be NULL".to_owned());
        }
        // SAFETY: Caller guarantees live pointer.
        Ok(unsafe { &*kernel }.inner.phase())
    })
}

/// Standalone Sans-I/O LLM HTTP request encoder for a canonical `ProviderRequestEnvelope` JSON.
///
/// # Safety
/// - `dialect` and `request_json` must be valid NUL-terminated UTF-8 strings.
/// - `options_json` must be NULL or a valid NUL-terminated UTF-8 JSON object string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_encode_request(
    dialect: *const c_char,
    request_json: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    ffi_json("anix_llm_encode_request", "HTTP request", || {
        // SAFETY: Preconditions documented on `anix_llm_encode_request`.
        let dialect = parse_dialect(unsafe { read_required_str(dialect, "dialect") }?)?;
        let req_raw = unsafe { read_required_str(request_json, "request_json") }?;
        let opts =
            CapiEncodeOptions::parse(unsafe { read_optional_str(options_json, "options_json") }?)?;
        let envelope: ProviderRequestEnvelope =
            serde_json::from_str(req_raw).map_err(|e| format!("invalid request_json: {e}"))?;
        let encode_opts = opts.as_encode_options();
        let media = opts.resolved_media();

        let (req_model, req_sid, req_id, timeout_sec) = (
            envelope.model.clone(),
            envelope.session_id.clone(),
            envelope.request_id.clone(),
            envelope.timeout_sec,
        );
        let stream = envelope.into_ir_stream();
        let view = ProviderRequestRef::new(
            &stream.header,
            &stream.messages,
            req_id.as_deref(),
            req_sid.as_deref(),
            req_model.as_deref(),
            timeout_sec,
        );
        encode_request(dialect, &view, &encode_opts, &media)
            .map_err(|e| format!("failed to encode HTTP request: {e}"))
    })
}

/// Encode an upstream `/models` discovery HTTP `GET` request as JSON.
///
/// # Safety
/// - `dialect` must be a valid NUL-terminated UTF-8 string.
/// - `options_json` must be NULL or a valid NUL-terminated UTF-8 JSON object string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_encode_models_request(
    dialect: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    ffi_json("anix_llm_encode_models_request", "models request", || {
        // SAFETY: Preconditions documented on `anix_llm_encode_models_request`.
        let dialect = parse_dialect(unsafe { read_required_str(dialect, "dialect") }?)?;
        let opts =
            CapiEncodeOptions::parse(unsafe { read_optional_str(options_json, "options_json") }?)?;
        let auth = opts
            .api_key
            .as_deref()
            .map(|k| Auth::for_dialect(dialect, k))
            .unwrap_or(Auth::None);
        Ok(encode_models_request(
            dialect,
            opts.base_url.as_deref(),
            auth,
            opts.browser_direct,
        ))
    })
}

/// Decode an upstream `/models` JSON response into standardized `ListedModel[]` JSON.
///
/// # Safety
/// `raw_json` must be a valid NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_decode_models_response(raw_json: *const c_char) -> *mut c_char {
    ffi_json("anix_llm_decode_models_response", "models", || {
        // SAFETY: Preconditions documented on `anix_llm_decode_models_response`.
        let raw = unsafe { read_required_str(raw_json, "raw_json") }?;
        decode_models_response(raw).map_err(|e| format!("invalid models response: {e}"))
    })
}

/// Classify a non-2xx HTTP status and body into a canonical `ProviderEvent::Error` JSON string.
///
/// # Safety
/// `body` must be NULL or a valid NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_classify_http_error(
    status: u16,
    body: *const c_char,
    request_has_media: c_int,
) -> *mut c_char {
    ffi_json("anix_llm_classify_http_error", "error event", || {
        // SAFETY: Preconditions documented on `anix_llm_classify_http_error`.
        let body_str = unsafe { read_optional_str(body, "body") }?.unwrap_or("");
        Ok(classify_http_error(
            status,
            body_str,
            request_has_media != 0,
        ))
    })
}

/// Create a stateful incremental SSE / JSON response decoder handle for `dialect`.
///
/// # Safety
/// `dialect` must be a valid NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_decoder_new(dialect: *const c_char) -> *mut AnixLlmDecoder {
    ffi_ptr("anix_llm_decoder_new", || {
        // SAFETY: Preconditions documented on `anix_llm_decoder_new`.
        let dialect = parse_dialect(unsafe { read_required_str(dialect, "dialect") }?)?;
        Ok(Box::into_raw(Box::new(AnixLlmDecoder {
            inner: StreamDecoder::new(dialect),
        })))
    })
}

/// Inspect HTTP response headers (`{...}` or `[[k,v],...]`) to capture `x-codex-turn-state`
/// and auto-detect `application/json` fallback. Returns `"event_stream"` or `"json"`.
///
/// # Safety
/// - `decoder` must be a valid pointer returned by `anix_llm_decoder_new`.
/// - `headers_json` must be NULL or a valid NUL-terminated UTF-8 JSON string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_decoder_on_headers(
    decoder: *mut AnixLlmDecoder,
    headers_json: *const c_char,
) -> *mut c_char {
    ffi_string("anix_llm_decoder_on_headers", || {
        if decoder.is_null() {
            return Err("`decoder` must not be NULL".to_owned());
        }
        // SAFETY: Preconditions documented on `anix_llm_decoder_on_headers`.
        let owned =
            parse_headers_json(unsafe { read_optional_str(headers_json, "headers_json") }?)?;
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        // SAFETY: Caller guarantees exclusive access to live `decoder`.
        let kind = match unsafe { &mut *decoder }.inner.on_response_headers(&refs) {
            ResponseKind::EventStream => "event_stream",
            ResponseKind::Json => "json",
        };
        Ok(kind.to_owned())
    })
}

/// Feed raw response bytes (`bytes[0..len]`) into the decoder and return a JSON array of
/// decoded `ProviderEvent`s.
///
/// # Safety
/// - `decoder` must be a valid pointer returned by `anix_llm_decoder_new`.
/// - When `len > 0`, `bytes` must point to at least `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_decoder_feed(
    decoder: *mut AnixLlmDecoder,
    bytes: *const u8,
    len: usize,
) -> *mut c_char {
    ffi_json("anix_llm_decoder_feed", "provider events", || {
        if decoder.is_null() {
            return Err("`decoder` must not be NULL".to_owned());
        }
        let slice = if len == 0 {
            &[][..]
        } else if bytes.is_null() {
            return Err("`bytes` must not be NULL when `len > 0`".to_owned());
        } else {
            // SAFETY: Caller guarantees `bytes` is valid for `len` bytes.
            unsafe { std::slice::from_raw_parts(bytes, len) }
        };
        let mut events = Vec::new();
        // SAFETY: Caller guarantees exclusive access to live `decoder`.
        unsafe { &mut *decoder }.inner.feed(slice, &mut events);
        Ok(events)
    })
}

/// Signal EOF on the response stream and flush final `ProviderEvent`s (guaranteeing `done`
/// or `error`).
///
/// # Safety
/// `decoder` must be a valid pointer returned by `anix_llm_decoder_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_decoder_finish(decoder: *mut AnixLlmDecoder) -> *mut c_char {
    ffi_json("anix_llm_decoder_finish", "provider events", || {
        if decoder.is_null() {
            return Err("`decoder` must not be NULL".to_owned());
        }
        let mut events = Vec::new();
        // SAFETY: Caller guarantees exclusive access to live `decoder`.
        unsafe { &mut *decoder }.inner.finish(&mut events);
        Ok(events)
    })
}

/// Return `1` if the decoder has emitted a terminal `done` or `error` event, else `0`.
///
/// # Safety
/// `decoder` must be NULL or a valid pointer returned by `anix_llm_decoder_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_decoder_is_terminated(decoder: *const AnixLlmDecoder) -> c_int {
    if decoder.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees live pointer.
        c_int::from(unsafe { &*decoder }.inner.is_terminated())
    }))
    .unwrap_or(0)
}

/// Return `1` if the decoder terminated with a `ProviderEvent::Error`, else `0`.
///
/// # Safety
/// `decoder` must be NULL or a valid pointer returned by `anix_llm_decoder_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_decoder_had_error(decoder: *const AnixLlmDecoder) -> c_int {
    if decoder.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees live pointer.
        c_int::from(unsafe { &*decoder }.inner.had_error())
    }))
    .unwrap_or(0)
}

/// Destroy an [`AnixLlmDecoder`] handle. Passing NULL is a safe no-op.
///
/// # Safety
/// `decoder` must be NULL or a live pointer returned by `anix_llm_decoder_new` and must not
/// be used after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_llm_decoder_free(decoder: *mut AnixLlmDecoder) {
    if decoder.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Pointer was allocated via `Box::into_raw` by this library.
        unsafe {
            drop(Box::from_raw(decoder));
        }
    }));
}

/// Free a heap string returned by any `anix_*` function. Passing NULL is a safe no-op.
///
/// # Safety
/// `ptr` must be NULL or a live pointer returned by this library and must not be freed twice.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_string_free(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Pointer was allocated via `CString::into_raw` by this library.
        unsafe {
            drop(CString::from_raw(ptr));
        }
    }));
}
