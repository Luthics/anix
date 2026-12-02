"""Test real wire translation, persisted state and fragmented tool calls on loopback."""
import json
import os
from pathlib import Path
import shlex
import threading
import time

from reference_http import ReferenceHTTPApp, completion, sse, text_event


DIALECTS = {
    "openai-responses": "/v1/responses",
    "openai-compat": "/v1/chat/completions",
    "anthropic": "/v1/messages",
}
CALL_ID = "wire-tool-42"


def responses_frames(parts):
    item = {"id": "wire-item", "type": "function_call", "call_id": CALL_ID, "name": "shell", "arguments": ""}
    yield {"type": "response.output_item.added", "output_index": 0, "item": item}
    for part in parts:
        yield {"type": "response.function_call_arguments.delta", "item_id": item["id"], "output_index": 0, "delta": part}
    # Only the deltas contain arguments. A later full copy could hide a faulty assembler.
    yield {"type": "response.function_call_arguments.done", "item_id": item["id"], "output_index": 0}


def chat_frames(parts):
    for index, part in enumerate(parts):
        call = {"index": 0, "function": {"arguments": part}}
        if index == 0:
            call.update(id=CALL_ID, type="function")
            call["function"]["name"] = "shell"
        yield {"choices": [{"index": 0, "delta": {"tool_calls": [call]}}]}
    yield {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}


def anthropic_frames(parts):
    yield {"type": "content_block_start", "index": 0,
           "content_block": {"type": "tool_use", "id": CALL_ID, "name": "shell", "input": {}}}
    for part in parts:
        yield {"type": "content_block_delta", "index": 0,
               "delta": {"type": "input_json_delta", "partial_json": part}}
    yield {"type": "content_block_stop", "index": 0}
    yield {"type": "message_delta", "delta": {"stop_reason": "tool_use"}}
    yield {"type": "message_stop"}


def output_items(dialect, request):
    if dialect == "openai-responses":
        return [(r["call_id"], r["output"]) for r in request["input"] if r.get("type") == "function_call_output"]
    if dialect == "openai-compat":
        return [(r["tool_call_id"], r["content"]) for r in request["messages"] if r["role"] == "tool"]
    return [(b["tool_use_id"], b["content"]) for r in request["messages"] for b in r["content"]
            if b.get("type") == "tool_result"]


class ReferenceDialects(ReferenceHTTPApp):
    def shell_command(self):
        return shlex.quote(str(Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "msh"))

    # RFC §8.2-06 — 实际参考驱动的 oneshot 与 coprocess 都应用配置的模型、端点及凭据。
    # RFC §R6-01 — 本地免鉴权的 Chat 请求没有 Authorization，提供合成凭据后相同方言的请求携带正确 Bearer。
    def test_chat_alias_and_optional_loopback_authorization_in_both_modes(self):
        for mode in ("oneshot", "coprocess"):
            for key in ("", "synthetic-chat"):
                with self.subTest(mode=mode, key=bool(key)):
                    self.configure_adapter("openai-compat", mode=mode, key=key)
                    self.queue_text("openai-compat", "chat response")
                    result = self.success("-q", args=("问题",))
                    body = self.http.requests[-1]
                    auth = self.http.request_headers[-1].get("Authorization")
                    # RFC-ASSERT §8.2-06
                    self.assertEqual((result.stdout, body["model"], body["messages"][-1]),
                                     (b"chat response", "offline", {"role": "user", "content": "问题"}))
                    # RFC-ASSERT §R6-01
                    self.assertEqual((auth, self.http.paths[-1]),
                                     (f"Bearer {key}" if key else None, "/v1/chat/completions"))

    # RFC §8.1-04 — 三种 SSE 分片都只形成一条关闭的真实工具对，ID、完整 Unicode 参数及回传值从 WAL 到 HTTP 逐一比对。
    # RFC §R6-02 — 通过同一个 anix-provider 二进制的三种真实软链发现各自路径及方言结果字段。
    def test_reference_aliases_reassemble_fragmented_tool_calls_and_close_the_pair(self):
        cases = zip(DIALECTS, (responses_frames, chat_frames, anthropic_frames))
        marker = self.root / "ran"
        command = "# " + "字" * 11000 + "\nprintf 'one execution\\n' >> ran; printf 'tool result'"
        arguments = json.dumps({"cmd": command}, ensure_ascii=False)
        parts = [arguments[i:i + 333] for i in range(0, len(arguments), 333)]
        for dialect, events in cases:
            with self.subTest(dialect=dialect):
                marker.unlink(missing_ok=True)
                self.wal.unlink(missing_ok=True)
                self.configure_adapter(dialect, shell=self.shell_command())
                before = len(self.http.requests)
                last = b"" if dialect == "anthropic" else completion(dialect)
                self.http.replies.append((200, sse(*events(parts)) + last))
                self.queue_text(dialect, "after tool")
                result = self.success("-q", "-c", self.wal)
                rows = self.records(self.wal)
                calls = [call for row in rows for call in row.get("tool_calls", [])]
                tool, = [row for row in rows if row.get("role") == "tool"]
                # RFC-ASSERT §8.1-04
                self.assertEqual((calls, tool["tool_call_id"], output_items(dialect, self.http.requests[-1]),
                                  marker.read_text(), result.stdout),
                                 ([{"id": CALL_ID, "name": "shell", "arguments": {"cmd": command}}],
                                  CALL_ID, [(CALL_ID, tool["text"])], "one execution\n", b"after tool"))
                # RFC-ASSERT §R6-02
                self.assertEqual(self.http.paths[before:], [DIALECTS[dialect]] * 2)

    # RFC §8.2-07 — 持续传输超过配置的 Provider 超时时间，分片仍应交齐，实际 msh 只执行一次。
    # RFC §8.4-13 — 最后分片和 tool_call 已到，完成帧尚未发送，工具继续等待。完成帧后 Trace 只出现一次实际工具执行。
    # RFC §R6-08 — 两种参考传输在参数流未结束时，私有 wire Trace 已记录心跳，可观察到适配器仍有活动。
    def test_responses_tool_argument_progress_outlives_the_provider_idle_timeout(self):
        self.env["ANIX_TRACE_LEVEL"] = "wire"
        for mode in ("oneshot", "coprocess"):
            with self.subTest(mode=mode):
                self.configure_adapter("openai-responses", timeout=2, mode=mode, shell=self.shell_command())
                phase = self.root / "terminal-frame-ready"
                marker = self.root / "first-execution"
                command = "# " + "雪" * 12000 + "\nif test -f terminal-frame-ready; then printf complete; else printf early; fi >> first-execution"
                wire = json.dumps({"cmd": command}, ensure_ascii=False)
                parts = [wire[i:i + 400] for i in range(0, len(wire), 400)]
                before = len(self.http.requests)
                marker.unlink(missing_ok=True)
                phase.unlink(missing_ok=True)
                self.wal.unlink(missing_ok=True)
                preterminal = []
                live_frames = []
                send_times = []

                def stream(peer):
                    peer.begin_stream()
                    for event in responses_frames(parts):
                        if event["type"] == "response.function_call_arguments.done":
                            # The peer has not sent any completion frame. Only inspect complete Trace records.
                            for line in self.trace.read_bytes().split(b"\n")[:-1]:
                                row = json.loads(line)
                                if row["type"] == "wire_provider_frame":
                                    live_frames.append(json.loads(row["line"])["type"])
                        peer.event(event)
                        send_times.append(time.monotonic())
                        if event["type"] == "response.function_call_arguments.delta":
                            time.sleep(0.105)
                    # Leave the already complete call pending so premature dispatch is observable.
                    time.sleep(0.35)
                    preterminal.append(marker.exists())
                    phase.touch()
                    peer.finish_stream()

                self.http.replies.append(stream)
                self.queue_text("openai-responses", "completed paced call")
                r = self.invoke("-q", "-c", self.wal, timeout=15)
                events = self.records(self.trace)
                delivered = marker.read_text() if marker.exists() else None
                # RFC-ASSERT §R6-08
                self.assertIn("heartbeat", live_frames)
                # RFC-ASSERT §8.4-13
                self.assertEqual((preterminal, [e["tool_call_id"] for e in events if e["type"] == "tool_start"], delivered),
                                 ([False], [CALL_ID], "complete"))
                # RFC-ASSERT §8.2-07
                self.assertEqual((r.returncode, r.stdout, len(send_times), send_times[-1] - send_times[0] > 2,
                                  self.http.disconnected, len(self.http.requests) - before),
                                 (0, b"completed paced call", len(parts) + 2, True, 0, 2), r.stderr)

    # RFC §8.2-08 — 同一真实适配器收到一次可重试的 HTTP 503，Core 再调度一次，随后正常交付。
    # RFC §8.4-14 — 比对 Provider 错误、两次实际 HTTP 请求及 Trace 的 attempt，防止适配器静默重复请求。
    def test_reference_adapter_failure_is_reported_and_retried_once_by_core(self):
        for mode in ("oneshot", "coprocess"):
            with self.subTest(mode=mode):
                self.configure_adapter("openai-compat", mode=mode)
                before = len(self.http.requests)
                self.http.replies.append((503, b'{"error":{"message":"temporary fixture overload"}}'))
                self.queue_text("openai-compat", "recovered")
                result = self.invoke("-q")
                replay = self.http.requests[before:]
                events = self.records(self.trace)
                # RFC-ASSERT §8.2-08
                self.assertEqual((result.returncode, result.stdout, len(replay), replay[:1] == replay[1:]),
                                 (0, b"recovered", 2, True), result.stderr)
                order = [e["type"] for e in events if e["type"] in ("llm_request_start", "provider_error", "llm_response")]
                starts = [e.get("attempt") for e in events if e["type"] == "llm_request_start"]
                errors = [e.get("retryable") for e in events if e["type"] == "provider_error"]
                # RFC-ASSERT §8.4-14
                self.assertEqual((order, starts, errors),
                                 (["llm_request_start", "provider_error", "llm_request_start", "llm_response"],
                                  [1, 2], [True]))

    # RFC §8.2-09 — 以真实 Anthropic 方言返回签名 thinking，从 WAL 回放到下一进程时签名逐字保留。
    # RFC §R6-03 — 失败留下的上一条 user 与本次输入合进一条同角色消息，缓存控制可在下一请求显式关闭。
    def test_anthropic_merges_neighboring_users_and_replays_signed_thinking(self):
        self.configure_adapter("anthropic")
        self.script(prompt="固定 Anthropic 指令")
        fault = {"type": "error", "error": {"type": "invalid_request_error", "message": "fixture rejects first turn"}}
        self.http.replies.append((400, json.dumps(fault).encode()))
        first = self.invoke("-q", "-c", self.wal, args=("unanswered",))
        self.assertEqual(first.returncode, 1, first.stderr)
        signed = {"type": "thinking", "thinking": "第一段 reasoning", "signature": "synthetic-sig-42"}
        frames = [
            {"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}},
            {"type": "content_block_delta", "index": 0,
             "delta": {"type": "thinking_delta", "thinking": signed["thinking"]}},
            {"type": "content_block_delta", "index": 0,
             "delta": {"type": "signature_delta", "signature": signed["signature"]}},
            {"type": "content_block_stop", "index": 0},
            text_event("anthropic", "signed answer"),
        ]
        self.http.replies.append((200, sse(*frames) + completion("anthropic")))
        answer = self.success("-q", "-c", self.wal, args=("new question",))
        rows = self.records(self.wal)
        frozen, = [r["text"] for r in rows if r.get("role") == "system"]
        saved = rows[-1].get("provider_opaque", {})
        attempted, combined = self.http.requests
        self.queue_text("anthropic", "replayed")
        self.success("-q", "-c", self.wal, "--param", "prompt_caching=false", args=("after resume",))
        replay = self.http.requests[-1]
        assistants = [row["content"] for row in replay["messages"] if row["role"] == "assistant"]
        # RFC-ASSERT §8.2-09
        self.assertEqual((answer.stdout, saved.get("anthropic", {}).get("thinking_blocks"), assistants),
                         (b"signed answer", [signed], [[signed, {"type": "text", "text": "signed answer"}]]))
        # RFC-ASSERT §R6-03
        self.assertEqual(([m["role"] for m in combined["messages"]],
                          [b["text"] for b in combined["messages"][0]["content"]],
                          attempted["system"], combined["system"], replay["system"]),
                         (["user"], ["unanswered", "new question"],
                          [{"type": "text", "text": frozen, "cache_control": {"type": "ephemeral"}}],
                          [{"type": "text", "text": frozen, "cache_control": {"type": "ephemeral"}}],
                          [{"type": "text", "text": frozen}]))

    # RFC §8.2-10 — 三种实际 SSE usage 经参考适配器进入真实 WAL 和 Trace，核对包含式输入和大整数。
    def test_normalizes_real_upstream_usage_into_inclusive_wal_and_trace_fields(self):
        total = (1 << 32) + 100
        unified = {"input_tokens": total, "output_tokens": 37, "cached_tokens": 70,
                   "cache_write_tokens": 0, "reasoning_tokens": 11}
        responses = sse(text_event("openai-responses", "usage response"),
                        {"type": "response.completed", "response": {"usage": {
                            "input_tokens": total, "output_tokens": 37, "input_tokens_details": {"cached_tokens": 70},
                            "output_tokens_details": {"reasoning_tokens": 11}}}})
        chat = sse(text_event("openai-compat", "usage response"), {"choices": [], "usage": {
            "prompt_tokens": total, "completion_tokens": 37, "prompt_tokens_details": {"cached_tokens": 70},
            "completion_tokens_details": {"reasoning_tokens": 11}}}) + completion("openai-compat")
        anthropic = sse({"type": "message_start", "message": {"usage": {
            "input_tokens": total - 73, "cache_read_input_tokens": 70, "cache_creation_input_tokens": 3,
            "output_tokens": 1}}}, text_event("anthropic", "usage response"),
            {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 37}},
            {"type": "message_stop"})
        for dialect, body in zip(DIALECTS, (responses, chat, anthropic)):
            with self.subTest(dialect=dialect):
                self.wal.unlink(missing_ok=True)
                self.configure_adapter(dialect)
                self.http.replies.append((200, body))
                self.success("-q", "-c", self.wal)
                row = self.records(self.wal)[-1]
                ending, = [e for e in self.records(self.trace) if e["type"] == "run_end"]
                expected = dict(unified, cache_write_tokens=3, reasoning_tokens=0) if dialect == "anthropic" else unified
                # RFC-ASSERT §8.2-10
                self.assertEqual(({key: row["usage"].get(key, 0) for key in expected},
                                  {key: ending["usage"].get(key, 0) for key in expected}),
                                 (expected, expected))

    # RFC §5.4-10 — 真实 HTTP 流开始后彻底停止更新，2 秒 Provider 闲置超时返回 124。
    # RFC §8.4-15 — 同一超时只产生一次失败事件，不提交未收到完整终止帧的工具动作。
    def test_responses_idle_stream_times_out_without_dispatching_pending_tool(self):
        for mode in ("oneshot", "coprocess"):
            with self.subTest(mode=mode):
                self.configure_adapter("openai-responses", timeout=2, mode=mode, shell=self.shell_command())
                before = len(self.http.requests)
                self.wal.unlink(missing_ok=True)
                release = threading.Event()
                progress = threading.Event()
                raw = json.dumps({"cmd": "printf should-not-run > ran"})
                pending = list(responses_frames([raw]))[:-1]

                def stall(peer):
                    peer.begin_stream()
                    for event in pending:
                        peer.event(event)
                    progress.set()
                    release.wait(timeout=7)

                self.http.replies.append(stall)
                try:
                    result = self.invoke("-q", "-c", self.wal)
                finally:
                    release.set()
                events = self.records(self.trace)
                # RFC-ASSERT §5.4-10
                self.assertEqual((progress.is_set(), result.returncode, result.stdout, len(self.http.requests) - before),
                                 (True, 124, b"", 1), result.stderr)
                failures = [(e.get("code"), e.get("retryable")) for e in events if e["type"] == "provider_error"]
                # RFC-ASSERT §8.4-15
                self.assertEqual((failures, any(e["type"] == "tool_start" for e in events), (self.root / "ran").exists()),
                                 ([("timeout", False)], False, False))
