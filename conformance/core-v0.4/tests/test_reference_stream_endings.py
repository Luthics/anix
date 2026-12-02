"""Exercise the installed reference adapters against deterministic loopback stream endings."""
import json

from reference_http import ReferenceHTTPApp, completion, sse, text_event
from test_reference_dialects import DIALECTS, anthropic_frames, chat_frames, responses_frames


def unterminated_tool_events(dialect, command):
    args = json.dumps({"cmd": command})
    if dialect == "openai-responses":
        return list(responses_frames([args]))
    if dialect == "openai-compat":
        return list(chat_frames([args]))[:-1]
    return list(anthropic_frames([args]))[:-2]


def short_http_body(body):
    def send(peer):
        peer.send_response(200)
        peer.send_header("Content-Type", "text/event-stream")
        peer.send_header("Content-Length", str(len(body) + 19))
        peer.send_header("Connection", "close")
        peer.end_headers()
        peer.wfile.write(body)
        peer.wfile.flush()

    return send


def stop_and_usage_events(dialect, input_tokens, output_tokens):
    if dialect == "openai-compat":
        return [{"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                {"choices": [], "usage": {"prompt_tokens": input_tokens, "completion_tokens": output_tokens}}]
    return [{"type": "message_start", "message": {"usage": {"input_tokens": input_tokens, "output_tokens": 1}}},
            {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": output_tokens}}]


class ReferenceStreamEndings(ReferenceHTTPApp):
    # RFC §8.2-27 — 三种方言、两种模式都在输出文本和工具参数后缺失终结帧。重试原请求，WAL 只提交成功应答。
    # RFC §8.4-33 — 首次部分正文只归属可重试的失败事件，下一次有效响应才是成功，本地工具全程不执行。
    def test_clean_http_eof_without_a_response_terminal_discards_the_staged_tool_group(self):
        marker = self.root / "eof-tool"
        for dialect in DIALECTS:
            for mode in ("oneshot", "coprocess"):
                with self.subTest(dialect=dialect, mode=mode):
                    self.configure_adapter(dialect, mode=mode, shell="/bin/sh")
                    self.wal.unlink(missing_ok=True)
                    marker.unlink(missing_ok=True)
                    self.http.replies.clear()
                    offset = len(self.http.requests)
                    pending = unterminated_tool_events(dialect, "printf failed-attempt > eof-tool")
                    self.http.replies.append((200, sse(text_event(dialect, "abandoned response"), *pending)))
                    self.queue_text(dialect, "valid retry")
                    result = self.invoke("-q", "-c", self.wal, "--no-compact")
                    requests = self.http.requests[offset:]
                    history = [r for r in self.records(self.wal) if r.get("role") in ("assistant", "tool")]
                    delivered = [(r["role"], r.get("text"), bool(r.get("tool_calls"))) for r in history]
                    # RFC-ASSERT §8.2-27
                    self.assertEqual((result.returncode, result.stdout, len(requests), requests[:1] == requests[1:], delivered),
                                     (0, b"valid retry", 2, True, [("assistant", "valid retry", False)]), result.stderr)
                    events = [e for e in self.records(self.trace)
                              if e["type"] in ("provider_error", "llm_response", "tool_start")]
                    # RFC-ASSERT §8.4-33
                    self.assertEqual(([(e["type"], e.get("retryable"), e.get("partial_text")) for e in events],
                                      marker.exists()),
                                     ([("provider_error", True, "abandoned response"), ("llm_response", None, None)], False),
                                     result.stderr)

    # RFC §8.2-28 — HTTP 申报的正文长度未收齐时，已经收到的结束理由也不能提交失败轮；成功轮的 WAL 只含本轮用量。
    # RFC §8.4-34 — 读取错误、重试和成功应答独立记录。用量汇总等于两次实际送达 Core 的计数。
    def test_short_http_body_retries_despite_a_valid_stop_reason_and_usage_frame(self):
        for dialect in ("openai-compat", "anthropic"):
            with self.subTest(dialect=dialect):
                self.configure_adapter(dialect, shell="/bin/sh")
                self.wal.unlink(missing_ok=True)
                self.http.replies.clear()
                offset = len(self.http.requests)
                failed = sse(text_event(dialect, "text before transport failure"), *stop_and_usage_events(dialect, 53, 7))
                complete = sse(text_event(dialect, "text from successful retry"), *stop_and_usage_events(dialect, 19, 3))
                if dialect == "anthropic":
                    complete += sse({"type": "message_stop"})
                else:
                    complete += completion(dialect)
                self.http.replies.extend([short_http_body(failed), (200, complete)])
                result = self.invoke("-q", "-c", self.wal, "--no-compact")
                requests = self.http.requests[offset:]
                assistant = [(r["text"], r["usage"]["input_tokens"], r["usage"]["output_tokens"])
                             for r in self.records(self.wal) if r.get("role") == "assistant"]
                # RFC-ASSERT §8.2-28
                self.assertEqual((result.returncode, result.stdout, len(requests), requests[:1] == requests[1:], assistant),
                                 (0, b"text from successful retry", 2, True, [("text from successful retry", 19, 3)]),
                                 result.stderr)
                events = self.records(self.trace)
                error, = [e for e in events if e["type"] == "provider_error"]
                response, = [e for e in events if e["type"] == "llm_response"]
                end, = [e for e in events if e["type"] == "run_end"]
                flow = [e["type"] for e in events if e["type"] in ("llm_request_start", "provider_error", "llm_response")]
                counts = ("input_tokens", "output_tokens", "cached_tokens", "cache_write_tokens", "reasoning_tokens")
                failed_usage = error.get("usage") or {}
                sums = [failed_usage.get(key, 0) + response["usage"].get(key, 0) for key in counts]
                # RFC-ASSERT §8.4-34
                self.assertEqual((error["retryable"], error.get("partial_text"), flow,
                                  [end["usage"].get(key, 0) for key in counts]),
                                 (True, "text before transport failure",
                                  ["llm_request_start", "provider_error", "llm_request_start", "llm_response"], sums))

    # RFC §8.1-12 — Responses 函数项本身明确 incomplete，即使其 arguments 恰好能解析，也不能生成执行或 WAL 工具对。
    # RFC §R6-07 — 分别走终结响应的 output 数组和 output_item.done 的翻译入口，并用 completed 项确认有效调用仍可运行。
    def test_responses_does_not_dispatch_an_incomplete_function_item(self):
        marker = self.root / "function-ran"
        dialect = "openai-responses"
        for status, item_event in (("completed", False), ("incomplete", False), ("incomplete", True)):
            with self.subTest(item_status=status, standalone_item_event=item_event):
                self.configure_adapter(dialect, shell="/bin/sh")
                self.wal.unlink(missing_ok=True)
                marker.unlink(missing_ok=True)
                self.http.replies.clear()
                offset = len(self.http.requests)
                item = {"id": "fc_fixture", "call_id": "call_fixture", "type": "function_call", "name": "shell",
                        "arguments": json.dumps({"cmd": "printf eligible > function-ran"}), "status": status}
                response = {"status": status, "output": [item]}
                if status == "incomplete":
                    response["incomplete_details"] = {"reason": "max_output_tokens"}
                frames = [text_event(dialect, "valid text prefix")]
                if item_event:
                    frames.append({"type": "response.output_item.done", "output_index": 0, "item": item})
                frames.append({"type": f"response.{status}", "response": response})
                self.http.replies.append((200, sse(*frames)))
                self.queue_text(dialect, "after actual tool")
                result = self.invoke("-q", "-c", self.wal, "--no-compact")
                events = self.records(self.trace)
                rows = self.records(self.wal)
                ran = [e["tool_call_id"] for e in events if e["type"] == "tool_start"]
                saved = [c["id"] for row in rows for c in row.get("tool_calls", [])]
                completed = status == "completed"
                expected_dispatch = ["call_fixture"] if completed else []
                valid_control = not completed or (result.returncode, result.stdout, len(self.http.requests) - offset) == (
                    0, b"after actual tool", 2)
                # RFC-ASSERT §8.1-12, §R6-07
                self.assertEqual((marker.exists(), ran, saved, valid_control),
                                 (completed, expected_dispatch, expected_dispatch, True),
                                 (result.returncode, result.stdout, result.stderr))

    # RFC §8.2-29 — 已开始真正 SSE 工具组后，三种方言的不可重试错误都结束响应，不接受随后附加的成功标记。
    # RFC §8.4-35 — 对照唯一真实 HTTP 请求和结构化失败，工具启动及成功 Provider 响应均不可出现。
    def test_nonretryable_upstream_error_ends_the_response_before_trailing_success(self):
        marker = self.root / "late-success-tool"
        detail = {"code": "invalid_request_error", "type": "invalid_request_error", "message": "upstream refused fixture"}
        errors = {
            "openai-responses": {"type": "response.failed", "response": {"status": "failed", "error": detail}},
            "openai-compat": {"error": detail},
            "anthropic": {"type": "error", "error": detail},
        }
        for dialect in DIALECTS:
            with self.subTest(dialect=dialect):
                self.configure_adapter(dialect, shell="/bin/sh")
                self.wal.unlink(missing_ok=True)
                marker.unlink(missing_ok=True)
                self.http.replies.clear()
                offset = len(self.http.requests)
                tools = unterminated_tool_events(dialect, "printf past-error > late-success-tool")
                self.http.replies.append((200, sse(*tools, errors[dialect]) + completion(dialect)))
                result = self.invoke("-q", "-c", self.wal, "--no-compact")
                events = [e for e in self.records(self.trace)
                          if e["type"] in ("provider_error", "llm_response", "tool_start")]
                saved = [r for r in self.records(self.wal) if r.get("role") in ("assistant", "tool")]
                # RFC-ASSERT §8.2-29, §8.4-35
                self.assertEqual((result.returncode, result.stdout, len(self.http.requests) - offset, marker.exists(), saved,
                                  [(e["type"], e.get("code"), e.get("retryable")) for e in events]),
                                 (1, b"", 1, False, [], [("provider_error", "invalid_request_error", False)]),
                                 result.stderr)
