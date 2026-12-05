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
            "Build first: cargo build --release --manifest-path platforms/capi/Cargo.toml"
        )

    lib.anix_version.restype = ctypes.c_char_p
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
    lib.anix_kernel_next_deadline_ms.argtypes = [ctypes.c_void_p]
    lib.anix_kernel_next_deadline_ms.restype = ctypes.c_int64
    lib.anix_kernel_phase_json.argtypes = [ctypes.c_void_p]
    lib.anix_kernel_phase_json.restype = ctypes.c_void_p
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
    print("Loaded libanix:", lib.anix_version().decode("utf-8"))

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
                if turn == 1:
                    pending += step(
                        {
                            "type": "provider_frame",
                            "event": {
                                "type": "tool_call",
                                "id": "call-add-1",
                                "name": "add",
                                "arguments": {"a": 20, "b": 22},
                            },
                            "ts": "2026-01-01T00:00:02Z",
                        },
                        1100,
                    )
                    pending += step(
                        {
                            "type": "provider_frame",
                            "event": {"type": "done", "finish_reason": "tool_calls"},
                            "ts": "2026-01-01T00:00:02Z",
                        },
                        1100,
                    )
                else:
                    pending += step(
                        {
                            "type": "provider_frame",
                            "event": {"type": "text_delta", "text": "The sum is 42."},
                            "ts": "2026-01-01T00:00:04Z",
                        },
                        1300,
                    )
                    pending += step(
                        {
                            "type": "provider_frame",
                            "event": {"type": "done", "finish_reason": "stop"},
                            "ts": "2026-01-01T00:00:04Z",
                        },
                        1300,
                    )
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

    print("Python ctypes FFI smoke test passed (tool call + mailbox reply + WAL restore)!")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(1)
