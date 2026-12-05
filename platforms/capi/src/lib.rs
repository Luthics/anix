//! C ABI shared/static library (`libanix.so` / `libanix.dylib` / `anix.dll`) exposing the
//! pure Sans-I/O [`anix_kernel::AgentKernel`].
//!
//! Safety guarantees:
//! - Every `extern "C"` entry point catches panics via [`std::panic::catch_unwind`].
//! - All returned heap strings are allocated via [`CString::into_raw`] and freed via
//!   [`anix_string_free`].
//! - Null pointers are checked defensively and reported through [`anix_last_error`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use anix_kernel::{AgentKernel, KernelConfig, KernelEvent, SessionState};
use anix_proto::IR_VERSION;
use anix_proto::ir::{HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode, ToolDef};
use anix_proto::wal::{WalConfigSnapshot, WalEvent};
use anix_transport::codec::jsonl;
use serde::Deserialize;

const VERSION_CSTR: &CStr = c"0.0.13 (anix-kernel IR 1)";

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn clear_error() {
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

fn set_error(msg: impl AsRef<str>) {
    let clean = msg.as_ref().replace('\0', " ");
    let cstr = CString::new(clean).unwrap_or_else(|_| c"unknown error".to_owned());
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = Some(cstr);
    });
}

fn into_c_string(s: String) -> Option<*mut c_char> {
    match CString::new(s) {
        Ok(c) => Some(c.into_raw()),
        Err(_) => {
            set_error("serialized output contained an interior NUL byte");
            None
        }
    }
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

/// Static version string. Do not free.
#[unsafe(no_mangle)]
pub extern "C" fn anix_version() -> *const c_char {
    VERSION_CSTR.as_ptr()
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
    clear_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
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
            let cptr =
                into_c_string(buf).ok_or_else(|| "failed encoding WAL C string".to_owned())?;
            // SAFETY: Caller passed a valid writable out-pointer.
            unsafe {
                *out_init_wal_jsonl = cptr;
            }
        }

        Ok::<*mut AnixKernel, String>(Box::into_raw(Box::new(AnixKernel {
            inner: AgentKernel::new(opts.config, session, now_ms),
        })))
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(err)) => {
            set_error(err);
            ptr::null_mut()
        }
        Err(_) => {
            set_error("panic inside anix_kernel_new");
            ptr::null_mut()
        }
    }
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
    clear_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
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
        Ok::<*mut AnixKernel, String>(Box::into_raw(Box::new(AnixKernel {
            inner: AgentKernel::new(opts.config, session, now_ms),
        })))
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(err)) => {
            set_error(err);
            ptr::null_mut()
        }
        Err(_) => {
            set_error("panic inside anix_kernel_from_wal");
            ptr::null_mut()
        }
    }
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
    clear_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if kernel.is_null() {
            return Err("`kernel` must not be NULL".to_owned());
        }
        // SAFETY: Preconditions documented on `anix_kernel_step`.
        let raw_event = unsafe { read_required_str(event_json, "event_json") }?;
        let event: KernelEvent =
            serde_json::from_str(raw_event).map_err(|e| format!("invalid event_json: {e}"))?;
        // SAFETY: Caller guarantees exclusive access to live `kernel`.
        let k = unsafe { &mut *kernel };
        let effects = k.inner.step(event, now_ms);
        let encoded = serde_json::to_string(&effects)
            .map_err(|e| format!("failed to serialize effects: {e}"))?;
        into_c_string(encoded).ok_or_else(|| "failed creating C string".to_owned())
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(err)) => {
            set_error(err);
            ptr::null_mut()
        }
        Err(_) => {
            set_error("panic inside anix_kernel_step");
            ptr::null_mut()
        }
    }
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
    clear_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if kernel.is_null() {
            return Err("`kernel` must not be NULL".to_owned());
        }
        // SAFETY: Preconditions documented on `anix_kernel_request_json`.
        let req_id = unsafe { read_optional_str(request_id, "request_id") }?;
        let model_opt = unsafe { read_optional_str(model, "model") }?;
        let timeout_opt = (timeout_sec > 0).then_some(timeout_sec);
        // SAFETY: Caller guarantees live shared reference to `kernel`.
        let k = unsafe { &*kernel };
        let view = k.inner.request_view(req_id, model_opt, timeout_opt);
        let encoded =
            jsonl::encode_request(&view).map_err(|e| format!("failed to encode request: {e}"))?;
        into_c_string(encoded).ok_or_else(|| "failed creating C string".to_owned())
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(err)) => {
            set_error(err);
            ptr::null_mut()
        }
        Err(_) => {
            set_error("panic inside anix_kernel_request_json");
            ptr::null_mut()
        }
    }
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
    let res = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees live pointer.
        let k = unsafe { &*kernel };
        match k.inner.next_deadline_ms() {
            Some(ms) => i64::try_from(ms).unwrap_or(i64::MAX),
            None => -1,
        }
    }));
    res.unwrap_or(-1)
}

/// Return the current [`anix_kernel::KernelPhase`] encoded as JSON.
///
/// # Safety
/// `kernel` must be a valid pointer returned by `anix_kernel_new` / `anix_kernel_from_wal`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn anix_kernel_phase_json(kernel: *const AnixKernel) -> *mut c_char {
    clear_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if kernel.is_null() {
            return Err("`kernel` must not be NULL".to_owned());
        }
        // SAFETY: Caller guarantees live pointer.
        let k = unsafe { &*kernel };
        let encoded = serde_json::to_string(&k.inner.phase())
            .map_err(|e| format!("failed to encode phase: {e}"))?;
        into_c_string(encoded).ok_or_else(|| "failed creating C string".to_owned())
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(err)) => {
            set_error(err);
            ptr::null_mut()
        }
        Err(_) => {
            set_error("panic inside anix_kernel_phase_json");
            ptr::null_mut()
        }
    }
}

/// Free a heap string returned by any `anix_kernel_*` function. Passing NULL is a safe no-op.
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
