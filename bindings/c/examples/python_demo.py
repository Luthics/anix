#!/usr/bin/env python3
"""End-to-end Python ctypes demo & smoke test calling libanix (.dylib / .so / .dll)."""

import ctypes
import json
from pathlib import Path
import platform
import sys


def load_libanix() -> ctypes.CDLL:
    base = Path(__file__).resolve().parent.parent / "target" / "release"
    sys_name = platform.system()
    if sys_name == "Darwin":
        candidates = [base / "libanix.dylib", base.parent / "debug" / "libanix.dylib"]
    elif sys_name == "Windows":
        candidates = [base / "anix.dll", base.parent / "debug" / "anix.dll"]
    else:
        candidates = [base / "libanix.so", base.parent / "debug" / "libanix.so"]
    for path in candidates:
        if path.exists():
            lib = ctypes.CDLL(str(path))
            break
    else:
        raise FileNotFoundError(
            f"Could not find compiled libanix in {candidates}. "
            "Build first: cargo build --release --manifest-path bindings/c/Cargo.toml"
        )

    lib.anix_version.restype = ctypes.c_char_p
    lib.anix_abi_version.restype = ctypes.c_uint32
    lib.anix_last_error.restype = ctypes.c_char_p
    lib.anix_kernel_new.argtypes = [ctypes.c_char_p, ctypes.c_uint64, ctypes.POINTER(ctypes.c_void_p)]
    lib.anix_kernel_new.restype = ctypes.c_void_p
    lib.anix_kernel_from_wal.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint64]
    lib.anix_kernel_from_wal.restype = ctypes.c_void_p
    lib.anix_kernel_free.argtypes = [ctypes.c_void_p]
    lib.anix_kernel_step.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint64]
    lib.anix_kernel_step.restype = ctypes.c_void_p
    lib.anix_kernel_request_json.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint64]
    lib.anix_kernel_request_json.restype = ctypes.c_void_p
    lib.anix_kernel_encode_http_request.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p]
    lib.anix_kernel_encode_http_request.restype = ctypes.c_void_p
    lib.anix_kernel_next_deadline_ms.argtypes = [ctypes.c_void_p]
    lib.anix_kernel_next_deadline_ms.restype = ctypes.c_int64
    lib.anix_kernel_phase_json.argtypes = [ctypes.c_void_p]
    lib.anix_kernel_phase_json.restype = ctypes.c_void_p
    lib.anix_llm_classify_http_error.argtypes = [ctypes.c_uint16, ctypes.c_char_p, ctypes.c_int]
    lib.anix_llm_classify_http_error.restype = ctypes.c_void_p
    lib.anix_llm_decoder_new.argtypes = [ctypes.c_char_p]
    lib.anix_llm_decoder_new.restype = ctypes.c_void_p
    lib.anix_llm_decoder_on_headers.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
    lib.anix_llm_decoder_on_headers.restype = ctypes.c_void_p
    lib.anix_llm_decoder_feed.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_size_t]
    lib.anix_llm_decoder_feed.restype = ctypes.c_void_p
    lib.anix_llm_decoder_finish.argtypes = [ctypes.c_void_p]
    lib.anix_llm_decoder_finish.restype = ctypes.c_void_p
    lib.anix_llm_decoder_is_terminated.argtypes = [ctypes.c_void_p]
    lib.anix_llm_decoder_is_terminated.restype = ctypes.c_int
    lib.anix_llm_decoder_free.argtypes = [ctypes.c_void_p]
    lib.anix_string_free.argtypes = [ctypes.c_void_p]
    return lib


def take_string(lib: ctypes.CDLL, ptr: int) -> str:
    if not ptr:
        err = lib.anix_last_error()
        raise RuntimeError(err.decode("utf-8") if err else "libanix returned NULL")
    try:
        return ctypes.cast(ptr, ctypes.c_char_p).value.decode("utf-8")
    finally:
        lib.anix_string_free(ptr)


def main() -> None:
    lib = load_libanix()
    assert lib.anix_abi_version() == 1, f"unexpected ABI version: {lib.anix_abi_version()}"
    print("Loaded libanix:", lib.anix_version().decode("utf-8"), f"(ABI v{lib.anix_abi_version()})")

    init_cfg = {
        "session_id": "py-ffi-demo",
        "system_prompt": "You are an embedded Python-hosted agent.",
        "tools": [
            {
                "name": "add",
                "description": "Add two integers",
                "parameters": {"type": "object"},
            }
        ],
        "ts": "2026-01-01T00:00:00Z",
        "config": {"max_turns": 4, "idle_timeout_ms": 30000},
    }
    init_json = json.dumps(init_cfg).encode("utf-8")
    out_wal_ptr = ctypes.c_void_p()
    kernel = lib.anix_kernel_new(init_json, 1000, ctypes.byref(out_wal_ptr))
    assert kernel, lib.anix_last_error()
    wal_lines = take_string(lib, out_wal_ptr.value)
    assert '"session_init"' in wal_lines

    def step(event: dict, now_ms: int) -> list[dict]:
        raw = take_string(lib, lib.anix_kernel_step(kernel, json.dumps(event).encode("utf-8"), now_ms))
        return json.loads(raw)

    # 1. Submit prompt via Mailbox envelope requesting a correlated reply.
    pending = step(
        {
            "type": "receive_envelope",
            "envelope": {
                "headers": {
                    "message_id": "py-msg-1",
                    "from": "python://caller",
                    "reply_to": "python://reply-box",
                },
                "body": "Compute 20 + 22",
            },
            "ts": "2026-01-01T00:00:01Z",
        },
        1000,
    )

    replies = []
    final_reply = None

    while pending:
        batch, pending = pending, []
        for fx in batch:
            kind = fx["type"]
            data = fx.get("data")
            if kind == "persist_wal":
                wal_lines += json.dumps(data) + "\n"
            elif kind == "start_inference":
                turn = data["turn"]
                req = json.loads(
                    take_string(
                        lib,
                        lib.anix_kernel_request_json(
                            kernel, f"py-req-{turn}".encode(), b"mock-model", 30
                        ),
                    )
                )
                assert req["type"] == "request" and req["session_id"] == "py-ffi-demo"
                # Exercise zero-copy Sans-I/O HTTP request encoding + chunked SSE decoding via libanix.
                http_req = json.loads(
                    take_string(
                        lib,
                        lib.anix_kernel_encode_http_request(
                            kernel,
                            b"openai-compat",
                            json.dumps(
                                {
                                    "base_url": "https://api.example.com/v1",
                                    "api_key": "sk-demo",
                                    "model": "mock-model",
                                }
                            ).encode("utf-8"),
                        ),
                    )
                )
                assert http_req["url"] == "https://api.example.com/v1/chat/completions"
                assert ["Authorization", "Bearer sk-demo"] in http_req["headers"]

                if turn == 1:
                    sse = (
                        'data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call-add-1","type":"function","function":{"name":"add","arguments":"{\\"a\\":20,\\"b\\":22}"}}]}}]}\n\n'
                        'data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}\n\n'
                        "data: [DONE]\n\n"
                    ).encode("utf-8")
                    ts_str, t_ms = "2026-01-01T00:00:02Z", 1100
                else:
                    sse = (
                        'data: {"choices":[{"index":0,"delta":{"content":"The sum is "}}]}\n\n'
                        'data: {"choices":[{"index":0,"delta":{"content":"42."},"finish_reason":"stop"}]}\n\n'
                        "data: [DONE]\n\n"
                    ).encode("utf-8")
                    ts_str, t_ms = "2026-01-01T00:00:04Z", 1300

                decoder = lib.anix_llm_decoder_new(b"openai-compat")
                assert decoder, lib.anix_last_error()
                try:
                    kind = take_string(
                        lib,
                        lib.anix_llm_decoder_on_headers(
                            decoder, b'{"Content-Type": "text/event-stream"}'
                        ),
                    )
                    assert kind == "event_stream"
                    for i in range(0, len(sse), 11):
                        chunk = sse[i : i + 11]
                        decoded = json.loads(
                            take_string(lib, lib.anix_llm_decoder_feed(decoder, chunk, len(chunk)))
                        )
                        for ev in decoded:
                            pending += step(
                                {"type": "provider_frame", "event": ev, "ts": ts_str}, t_ms
                            )
                    tail = json.loads(take_string(lib, lib.anix_llm_decoder_finish(decoder)))
                    for ev in tail:
                        pending += step({"type": "provider_frame", "event": ev, "ts": ts_str}, t_ms)
                    assert lib.anix_llm_decoder_is_terminated(decoder) == 1
                finally:
                    lib.anix_llm_decoder_free(decoder)
            elif kind == "invoke_tool":
                call = data["call"]
                args = call["arguments"]
                result = str(args["a"] + args["b"])
                pending += step(
                    {
                        "type": "tool_finished",
                        "call_id": call["id"],
                        "exit_code": 0,
                        "output": result,
                        "ts": "2026-01-01T00:00:03Z",
                    },
                    1200,
                )
            elif kind == "send_reply":
                replies.append(data)
            elif kind == "cycle_completed":
                final_reply = data["reply"]

    assert final_reply == "The sum is 42.", f"unexpected reply: {final_reply}"
    assert len(replies) == 1 and replies[0]["reply_to"] == "python://reply-box"
    assert replies[0]["in_reply_to"] == "py-msg-1"
    assert lib.anix_kernel_next_deadline_ms(kernel) == 31300
    phase = json.loads(take_string(lib, lib.anix_kernel_phase_json(kernel)))
    assert phase["phase"] == "idle"
    lib.anix_kernel_free(kernel)

    # 2. Verify WAL resume via anix_kernel_from_wal.
    restored = lib.anix_kernel_from_wal(init_json, wal_lines.encode("utf-8"), 5000)
    assert restored, lib.anix_last_error()
    resumed_req = json.loads(
        take_string(lib, lib.anix_kernel_request_json(restored, b"r-resume", None, 0))
    )
    assert any("The sum is 42." in (m.get("text") or "") for m in resumed_req["messages"])
    lib.anix_kernel_free(restored)

    err_ev = json.loads(
        take_string(
            lib, lib.anix_llm_classify_http_error(429, b'{"error":{"message":"slow"}}', 0)
        )
    )
    assert err_ev["code"] == "rate_limit" and err_ev["retryable"] is True

    print("Python ctypes FFI smoke test passed (tool call + LLM codec + mailbox reply + WAL restore)!")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(1)
