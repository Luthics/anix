/*
 * Anix C ABI (libanix.so / libanix.dylib / anix.dll)
 *
 * Pure Sans-I/O Agent Loop & Mailbox Kernel: zero threads, zero blocking I/O,
 * zero signal handlers, zero async runtime. Safe to embed in C, C++, Python,
 * Go, C#, Swift, Node.js, Lua, game engines, and legacy Win32/POSIX apps.
 *
 * Ownership rules:
 *   - Every non-NULL `char*` returned by `anix_kernel_*` (or written to
 *     `out_init_wal_jsonl`) MUST be freed with `anix_string_free()`.
 *   - `const char*` returned by `anix_version()` has static lifetime (do NOT free).
 *   - `const char*` returned by `anix_last_error()` is thread-local and valid
 *     until the next `anix_*` call on the same thread (do NOT free).
 */

#ifndef ANIX_H
#define ANIX_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct AnixKernel AnixKernel;

/* Static version string (e.g. "0.0.13 (anix-kernel IR 1)"). Do not free. */
const char* anix_version(void);

/* Thread-local error message from the last failed call, or NULL if none. Do not free. */
const char* anix_last_error(void);

/*
 * Create a fresh Anix kernel instance.
 *
 * `init_json`: JSON object:
 *   {
 *     "session_id": "sid-1",
 *     "system_prompt": "You are a helpful agent.",
 *     "tools": [ { "name": "...", "description": "...", "parameters": {...} } ],
 *     "cwd": "/",                       // optional, default "/"
 *     "max_output_tokens": 1024,        // optional
 *     "ts": "2026-01-01T00:00:00Z",     // optional
 *     "tree_mode": true,                // optional, default true
 *     "config": {                       // optional KernelConfig
 *       "max_turns": 32,
 *       "max_tokens": null,
 *       "compact_threshold": null,
 *       "idle_timeout_ms": null,
 *       "validate_tool_names": true
 *     }
 *   }
 *
 * `now_ms`: monotonic host clock in milliseconds.
 * `out_init_wal_jsonl`: optional out-pointer receiving initial WAL JSONL lines
 *   (caller frees with `anix_string_free`). Pass NULL to ignore.
 *
 * Returns NULL on error (inspect `anix_last_error()`).
 */
AnixKernel* anix_kernel_new(
    const char* init_json,
    uint64_t now_ms,
    char** out_init_wal_jsonl
);

/*
 * Restore an Anix kernel from previously persisted WAL JSONL lines.
 * Automatically prunes any unclosed trailing tool calls for crash safety.
 *
 * `init_json`: same schema as `anix_kernel_new` (`system_prompt` is ignored
 *   when WAL already contains history; `session_id` serves as fallback).
 * `wal_jsonl`: UTF-8 JSONL string of WAL events.
 * `now_ms`: monotonic host clock in milliseconds.
 *
 * Returns NULL on error (inspect `anix_last_error()`).
 */
AnixKernel* anix_kernel_from_wal(
    const char* init_json,
    const char* wal_jsonl,
    uint64_t now_ms
);

/* Destroy a kernel instance. Passing NULL is a safe no-op. */
void anix_kernel_free(AnixKernel* kernel);

/*
 * Advance the Sans-I/O state machine with one JSON-encoded `KernelEvent`.
 *
 * Returns a heap-allocated JSON array of `KernelEffect` objects, or NULL on
 * error (inspect `anix_last_error()`). Caller MUST free with `anix_string_free()`.
 */
char* anix_kernel_step(
    AnixKernel* kernel,
    const char* event_json,
    uint64_t now_ms
);

/*
 * Serialize the current turn's Canonical Provider Request envelope directly
 * from the kernel's borrowed active slice (zero internal IrStream cloning).
 *
 * `request_id`: optional C string (may be NULL).
 * `model`: optional C string (may be NULL).
 * `timeout_sec`: optional timeout in seconds (0 omits timeout_sec).
 *
 * Returns a heap-allocated JSON string or NULL on error. Free with `anix_string_free()`.
 */
char* anix_kernel_request_json(
    const AnixKernel* kernel,
    const char* request_id,
    const char* model,
    uint64_t timeout_sec
);

/*
 * Return the earliest monotonic millisecond deadline for hold leases or idle
 * timeout, or -1 if no deadline is active (or `kernel` is NULL).
 */
int64_t anix_kernel_next_deadline_ms(const AnixKernel* kernel);

/*
 * Return the current `KernelPhase` as a heap-allocated JSON string, or NULL on
 * error. Free with `anix_string_free()`.
 */
char* anix_kernel_phase_json(const AnixKernel* kernel);

/* Free any `char*` returned by `anix_kernel_*`. Passing NULL is a safe no-op. */
void anix_string_free(char* ptr);

#ifdef __cplusplus
}
#endif

#endif /* ANIX_H */
