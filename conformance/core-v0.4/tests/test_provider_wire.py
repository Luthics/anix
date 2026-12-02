"""Test Core's external adapter protocol using synthetic credentials, local processes and JSONL."""
from datetime import datetime
import json
import os
import signal
import subprocess
import time

from offline_app import OfflineApp


class ProviderWire(OfflineApp):
    def configure_mode(self, mode):
        self.configure()
        original = self.config.read_text()
        fields = ('base_url="https://wire.invalid/mock"\napi_key_env="FIXTURE_KEY"\ntimeout_sec=5\n'
                  + ('mode="oneshot"\n' if mode == "oneshot" else ''))
        self.config.write_text(original.replace('mode="oneshot"\n', fields, 1))
        self.env["FIXTURE_KEY"] = "offline-test-value"
        self.script({"shell": "/bin/sh"})

    def make_oneshot_errors_exit_nonzero(self):
        with (self.root / "first").open("a") as provider:
            provider.write('''
if os.environ["ANIX_PROVIDER_MODE"] == "oneshot" and frames[-1]["type"] == "error":
    raise SystemExit(1)
''')

    @staticmethod
    def trace_time(event):
        return datetime.fromisoformat(event["ts"].replace("Z", "+00:00"))

    # RFC §6.1-07 — 实际发出的通用工具定义只有 cmd 必填，超时和终止选项分别声明为整数与布尔值。
    # RFC §8.1-08 — 对照 JSONL 首行与协进程请求解出的 header 字段，检查版本、可选模型参数和 meta。
    # RFC §8.1-09 — 第二次请求的四种角色、非降序 turn_id、工具调用 ID 和结果配对都必须一致。
    def test_canonical_ir_header_and_closed_tool_pair_match_in_both_adapter_modes(self):
        self.mask_contract_hook()
        command = "printf '中文 tool output'"
        arguments = {"cmd": command, "timeout_sec": 5, "kill_on_timeout": False}
        expected_tool = {"id": "t-unicode", "name": "wire_exec", "arguments": arguments}
        flow = [[dict(expected_tool, type="tool_call"), {"type": "done", "finish_reason": "tool_calls"}],
                [{"type": "text_delta", "text": "finished"}, {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(flow))
        parameters = {"routing_hint": ["蓝", 23, None]}
        observed = {}
        for mode in ("oneshot", "coprocess"):
            with self.subTest(mode=mode):
                self.configure_mode(mode)
                self.script({"shell": "/bin/sh", "tool_name": "wire_exec", "output": "none", "stderr": "explicit",
                             "max_turns": 3, "max_output_tokens": 73, "params": parameters}, prompt="fixed system")
                self.success("--no-compact", args=("wire input",))
                requests = self.records(self.calls)
                first, final = [call["ir"] for call in requests]
                header = final[0]
                versioned = [call["wire"] if mode == "coprocess" else call["ir"][0] for call in requests]
                record_type = "request" if mode == "coprocess" else "header"
                # RFC-ASSERT §8.1-08
                self.assertEqual(([(record["ir_version"], record["type"]) for record in versioned],
                                  header["max_output_tokens"], header["params"],
                                  {key: header["meta"].get(key) for key in ("stderr_mode", "output_mode", "cwd", "turn_budget")},
                                  first[0]),
                                 ([(1, record_type)] * 2, 73, parameters, {"stderr_mode": "explicit", "output_mode": "none",
                                                                        "cwd": str(self.root), "turn_budget": 3}, header))
                tool, = header["tools"]
                schema = tool["parameters"]
                # RFC-ASSERT §6.1-07
                self.assertEqual((tool["name"], schema["type"], schema["required"],
                                  [schema["properties"][key]["type"] for key in ("cmd", "timeout_sec", "kill_on_timeout")]),
                                 ("wire_exec", "object", ["cmd"], ["string", "integer", "boolean"]))
                messages = final[1:]
                turns = [row["turn_id"] for row in messages]
                result = messages[-1]
                # RFC-ASSERT §8.1-09
                self.assertEqual(([row["role"] for row in messages], turns, first[1:], messages[-2]["tool_calls"],
                                  result["tool_call_id"], result["text"].splitlines()),
                                 (["system", "user", "assistant", "tool"], sorted(turns), messages[:2], [expected_tool],
                                  "t-unicode", [f'[t{result["turn_id"]}] exit=0', "中文 tool output"]))
                observed[mode] = ({k: v for k, v in header.items() if k not in ("ir_version", "type")}, messages)
        # RFC-ASSERT §8.1-09
        self.assertEqual(observed.get("oneshot"), observed.get("coprocess"))

    # RFC §8.2-01 — 缺省 coprocess 连续处理两次推理，显式 oneshot 每次重新启动；验证六个实际驱动环境字段。
    # RFC §8.2-02 — 含缓存及推理的 usage 写入 WAL 并按字段求和，用不对称计数检出重复累加或字段交换。
    # RFC §8.2-03 — 第一轮的 opaque 对象须原样进入下一次请求，落盘后再次启动仍可恢复。
    # RFC §8.4-03 — 对照父会话和两次实际调用核对 run_end 的 usage、公共信封及 run_start 的路由字段。
    def test_both_adapter_modes_preserve_routing_usage_and_opaque_across_wal_resume(self):
        opaque = {"string": "保留\n", "nested": [False, None, 12]}
        usage1 = dict(input_tokens=100, output_tokens=22, cached_tokens=43, cache_write_tokens=9, reasoning_tokens=7)
        usage2 = dict(input_tokens=31, output_tokens=17, cached_tokens=8, cache_write_tokens=5, reasoning_tokens=3)
        totals = {k: v + usage2[k] for k, v in usage1.items()}
        frames = [[{"type": "tool_call", "id": "id-1", "name": "shell", "arguments": {"cmd": "printf result"}},
                   {"type": "opaque", "data": opaque}, {"type": "usage", **usage1},
                   {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "finished"}, {"type": "usage", **usage2},
                   {"type": "done", "finish_reason": "stop"}]]
        for mode in ("oneshot", "coprocess"):
            with self.subTest(mode=mode):
                self.configure_mode(mode)
                self.wal.unlink(missing_ok=True)
                responses = self.root / "responses.json"
                responses.write_text(json.dumps(frames))
                r = self.success("-c", self.wal)
                self.assertEqual(r.stdout, b"finished")
                calls = self.records(self.calls)
                self.assertEqual(len(calls), 2)
                rows = self.records(self.wal)
                session_id = rows[0]["session_id"]
                self.assertTrue(session_id)
                env = {"ANIX_SESSION_ID": session_id, "ANIX_MODEL": "config-model", "ANIX_PROVIDER_MODE": mode,
                       "ANIX_PROVIDER_BASE_URL": "https://wire.invalid/mock", "ANIX_PROVIDER_TIMEOUT_SEC": "5",
                       "ANIX_PROVIDER_API_KEY": "offline-test-value"}
                # RFC-ASSERT §8.2-01
                self.assertEqual(([c["env"] for c in calls], calls[0]["pid"] == calls[1]["pid"]),
                                 ([env, env], mode == "coprocess"))
                if mode == "coprocess":
                    # RFC-ASSERT §8.2-01
                    self.assertEqual([(c["wire"]["ir_version"], c["wire"]["type"], c["wire"]["session_id"])
                                      for c in calls], [(1, "request", session_id)] * 2)
                wal_usage = [r["usage"] for r in rows if r.get("role") == "assistant"]
                measured = [{k: u[k] for k in totals} for u in wal_usage]
                # RFC-ASSERT §8.2-02
                self.assertEqual(measured, [usage1, usage2])
                history = [m["provider_opaque"] for m in calls[1]["ir"] if m.get("role") == "assistant"]
                # RFC-ASSERT §8.2-03
                self.assertEqual(history, [opaque])
                events = self.records(self.trace)
                start, = [e for e in events if e["type"] == "run_start"]
                end, = [e for e in events if e["type"] == "run_end"]
                # RFC-ASSERT §8.4-03
                self.assertEqual(([start[k] for k in ("session_id", "provider", "model", "shell", "output",
                                                      "fresh_session", "inbox_mode")],
                                  all({"v", "ts", "pid", "ppid", "agent", "type"} <= e.keys() for e in events)),
                                 ([session_id, "first", "config-model", "/bin/sh", "reply", True, False], True))
                # RFC-ASSERT §8.2-02, §8.4-03
                self.assertEqual({k: end["usage"][k] for k in totals}, totals)
                responses.unlink()
                self.success("-c", self.wal, args=("resume",))
                call, = self.records(self.calls)
                # RFC-ASSERT §8.2-03
                self.assertEqual(([r["provider_opaque"] for r in call["ir"] if "provider_opaque" in r],
                                  call["env"]["ANIX_SESSION_ID"]), ([opaque], session_id))

    # RFC §8.2-15 — v0.4 §8.2 保留上版退避契约。两种模式都应发四次语义相同的 IR，并依次等足 1、2、4 秒。
    # RFC §8.4-24 — 每次失败须先于下一次调度记录，最后一次也须有 provider_error 而没有成功事件。
    def test_retry_budget_and_each_backoff_match_in_both_adapter_modes(self):
        self.make_oneshot_errors_exit_nonzero()
        (self.root / "responses.json").write_text(json.dumps([
            [{"type": "error", "code": "busy", "message": f"backoff attempt {i}", "retryable": True}]
            for i in range(1, 6)
        ]))
        for mode in ("coprocess", "oneshot"):
            with self.subTest(mode=mode):
                self.configure_mode(mode)
                self.wal.unlink(missing_ok=True)
                result = self.invoke("-q", "-c", self.wal, timeout=16)
                calls = self.records(self.calls)
                attempts = [e for e in self.records(self.trace)
                            if e["type"] in {"llm_request_start", "provider_error", "llm_response"}]
                # RFC-ASSERT §8.4-24
                self.assertEqual([(e["type"], e.get("attempt"), e.get("code"), e.get("retryable")) for e in attempts],
                                 [frame for i in range(1, 5) for frame in
                                  (("llm_request_start", i, None, None), ("provider_error", i, "busy", True))])
                first = calls[0]["ir"]
                rows = self.records(self.wal)
                # RFC-ASSERT §8.2-15
                self.assertEqual((result.returncode, result.stdout, b"backoff attempt 4" in result.stderr,
                                  [call["ir"] for call in calls],
                                  len({call["pid"] for call in calls}), any(row.get("role") == "assistant" for row in rows)),
                                 (1, b"", True, [first] * 4, 1 if mode == "coprocess" else 4, False))
                times = [self.trace_time(e) for e in attempts]
                delays = [(times[i + 1] - times[i]).total_seconds() for i in (1, 3, 5)]
                # Leave a small margin for Trace timestamp precision.
                # RFC-ASSERT §8.2-15
                self.assertTrue(all(observed >= due - 0.025 for observed, due in zip(delays, (1, 2, 4))), delays)

    # RFC §8.2-19 — 常驻 Provider 保持存活。第三次失败后，向 Core 发非终止的 SIGCHLD，四秒退避仍须走完。
    def test_unrelated_wakeup_does_not_shorten_coprocess_backoff(self):
        self.configure_mode("coprocess")
        failure = {"type": "error", "code": "busy", "message": "keep the retry deadline", "retryable": True}
        final = [{"type": "text_delta", "text": "normal finish"}, {"type": "done", "finish_reason": "stop"}]
        (self.root / "responses.json").write_text(json.dumps([[failure]] * 3 + [final]))
        with self.trace.open("wb") as trace:
            argv = [self.binary, "-q", f"--trace-fd={trace.fileno()}", self.agent, "--", "same input"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                  pass_fds=(trace.fileno(),)) as child:
                try:
                    deadline = time.monotonic() + 9
                    while True:
                        observed = [json.loads(line) for line in self.trace.read_bytes().split(b"\n")[:-1]]
                        errors = [e for e in observed if e["type"] == "provider_error"]
                        if len(errors) == 3:
                            break
                        self.assertIsNone(child.poll(), "Core exited before the last scheduled backoff")
                        self.assertLess(time.monotonic(), deadline, "waiting for the third retryable error")
                        time.sleep(0.01)
                    self.assertFalse(any(e["type"] == "llm_request_start" and e["attempt"] == 4 for e in observed))
                    child.send_signal(signal.SIGCHLD)
                    stdout, stderr = child.communicate(timeout=8)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.communicate(timeout=5)

        attempts = [e for e in self.records(self.trace) if e["type"] == "llm_request_start"]
        calls = self.records(self.calls)
        # RFC-ASSERT §8.2-19
        self.assertEqual((child.returncode, stdout, [e["attempt"] for e in attempts], len(calls),
                          len({c["pid"] for c in calls})), (0, b"normal finish", [1, 2, 3, 4], 4, 1), stderr)
        delay = (self.trace_time(attempts[-1]) - self.trace_time(errors[-1])).total_seconds()
        # RFC-ASSERT §8.2-19
        self.assertGreaterEqual(delay, 3.975, f"last retry started after {delay:.3f} seconds")

    # RFC §4.1-10 — 有 Shell 的 reply 模式只交付合法 done 的最后一次回答，失败前缓冲的内容不进入 stdout。
    # RFC §8.2-16 — 第一轮失败前已收到临时工具、正文和 opaque；重试收到相同请求，工具不应执行。
    # RFC §8.2-17 — 重试成功后重新启动 Core，只回放成功回答的 opaque，并使用原有会话。
    # RFC §8.4-25 — Trace 将失败的部分文本和随后成功的响应分开，二者之间没有工具调度。
    def test_failed_attempt_cannot_contaminate_the_retry_or_wal_resume(self):
        self.make_oneshot_errors_exit_nonzero()
        committed = {"state": [True, "winning attempt", None]}
        discarded = {"state": ["losing attempt"]}
        failed = [{"type": "text_delta", "text": "losing text"},
                  {"type": "opaque", "data": discarded},
                  {"type": "tool_call", "id": "losing-tool", "name": "shell",
                   "arguments": {"cmd": "touch failed-tool-ran"}},
                  {"type": "error", "code": "busy", "message": "retry independently", "retryable": True}]
        success = [{"type": "text_delta", "text": "winning text"},
                   {"type": "opaque", "data": committed}, {"type": "done", "finish_reason": "stop"}]
        for mode in ("oneshot", "coprocess"):
            with self.subTest(mode=mode):
                self.configure_mode(mode)
                self.wal.unlink(missing_ok=True)
                responses = self.root / "responses.json"
                responses.write_text(json.dumps([failed, success]))
                result = self.success("-q", "-c", self.wal)
                # RFC-ASSERT §4.1-10
                self.assertEqual(result.stdout, b"winning text")
                calls = self.records(self.calls)
                rows = self.records(self.wal)
                history = [r for r in rows if r.get("role") in ("assistant", "tool")]
                # RFC-ASSERT §8.2-16
                self.assertEqual(([c["ir"] for c in calls], [(r["role"], r["text"]) for r in history],
                                  (self.root / "failed-tool-ran").exists()),
                                 ([calls[0]["ir"]] * 2, [("assistant", "winning text")], False))
                events = [e for e in self.records(self.trace)
                          if e["type"] in ("provider_error", "llm_response", "tool_start")]
                # RFC-ASSERT §8.4-25
                self.assertEqual([(e["type"], e.get("partial_text"), e.get("finish_reason")) for e in events],
                                 [("provider_error", "losing text", None), ("llm_response", None, "stop")])

                responses.unlink()
                self.success("-q", "-c", self.wal, args=("fresh process",))
                resumed, = self.records(self.calls)
                assistant = [r for r in resumed["ir"] if r.get("role") == "assistant"]
                # RFC-ASSERT §8.2-17
                self.assertEqual(([r.get("provider_opaque") for r in history],
                                  [(r["text"], r.get("provider_opaque")) for r in assistant],
                                  resumed["env"]["ANIX_SESSION_ID"]),
                                 ([committed], [("winning text", committed)], rows[0]["session_id"]))

    # RFC §8.2-20 — 协进程在新请求发了正文和 opaque 后提前 EOF，不带终止帧。新实例应重发同一 IR。
    # RFC §4.1-11 — stdout 只交付重启后收到正常 done 的回答。断开的半截正文及 opaque 不进入 WAL。
    # RFC §8.4-26 — 先记录未收到终止帧的失败，再记录新进程正常回答。
    def test_coprocess_recovers_from_eof_before_done_using_the_committed_history(self):
        self.configure_mode("coprocess")
        earlier = {"detail": "closed turn"}
        responses = self.root / "responses.json"
        responses.write_text(json.dumps([[
            {"type": "text_delta", "text": "seed response"},
            {"type": "opaque", "data": earlier}, {"type": "done", "finish_reason": "stop"},
        ]]))
        self.success("-q", "-c", self.wal, args=("seed input",))
        prefix = self.wal.read_bytes()
        session_id = self.records(self.wal)[0]["session_id"]
        with (self.root / "first").open("a") as provider:
            # The fixture's request loop exits after writing the first partial response.
            provider.write("    if index == 1:\n        raise SystemExit(0)\n")
        responses.write_text(json.dumps([
            [{"type": "text_delta", "text": "abandoned EOF text"},
             {"type": "opaque", "data": {"detail": "abandoned EOF state"}}],
            [{"type": "text_delta", "text": "restored after EOF"}, {"type": "done", "finish_reason": "stop"}],
        ]))
        result = self.success("-q", "-c", self.wal, args=("resume after seed",))
        dropped, recovered = self.records(self.calls)
        assistants = [r for r in recovered["ir"] if r.get("role") == "assistant"]
        # RFC-ASSERT §8.2-20
        self.assertEqual((dropped["pid"] != recovered["pid"], dropped["ir"], recovered["env"]["ANIX_SESSION_ID"],
                          [(r["text"], r.get("provider_opaque")) for r in assistants]),
                         (True, recovered["ir"], session_id, [("seed response", earlier)]))
        rows = [r for r in self.records(self.wal) if r.get("role") == "assistant"]
        # RFC-ASSERT §4.1-11
        self.assertEqual((result.stdout, self.wal.read_bytes().startswith(prefix),
                          [(r["text"], r.get("provider_opaque")) for r in rows]),
                         (b"restored after EOF", True, [("seed response", earlier), ("restored after EOF", None)]))
        events = [e for e in self.records(self.trace)
                  if e["type"] in ("provider_error", "llm_response")]
        # RFC-ASSERT §8.4-26
        self.assertEqual([(e["type"], e.get("code"), e.get("partial_text")) for e in events],
                         [("provider_error", "missing_done_event", "abandoned EOF text"), ("llm_response", None, None)])

    # RFC §8.2-21 — 按保留的 v0.3 用量契约比较重试成功、最终失败两种情况；凡已上报的尝试都计入本次运行。
    # RFC §5.1-16 — 成功回答的上下文水位只来自该回答的 input + output，历史助理记录也只保存成功请求的计数。
    # RFC §8.4-27 — 对照每个尝试的失败或成功 Trace，把各自五项原值与 run_end 区分。
    def test_retry_usage_counts_both_attempts_without_inflating_the_context(self):
        self.make_oneshot_errors_exit_nonzero()
        first = dict(input_tokens=17, output_tokens=7, cached_tokens=9, cache_write_tokens=3, reasoning_tokens=5)
        last = dict(input_tokens=23, output_tokens=11, cached_tokens=13, cache_write_tokens=2, reasoning_tokens=4)
        total = {key: first[key] + last[key] for key in first}
        retryable = {"type": "error", "code": "busy", "message": "retry accounted attempt", "retryable": True}
        permanent = {"type": "error", "code": "denied", "message": "stop after usage", "retryable": False}
        success = [{"type": "text_delta", "text": "accounted response"}, {"type": "done", "finish_reason": "stop"}]
        for mode in ("coprocess", "oneshot"):
            for succeeds in (False, True):
                with self.subTest(mode=mode, succeeds=succeeds):
                    self.configure_mode(mode)
                    self.wal.unlink(missing_ok=True)
                    (self.root / "responses.json").write_text(json.dumps([
                        [{"type": "usage", **first}, retryable],
                        [{"type": "usage", **last}, *(success if succeeds else [permanent])],
                    ]))
                    result = self.invoke("-q", "--no-compact", "-c", self.wal)
                    events = self.records(self.trace)
                    end, = [e for e in events if e["type"] == "run_end"]
                    responses = [(e["type"], e.get("usage")) for e in events
                                 if e["type"] in ("provider_error", "llm_response")]
                    # RFC-ASSERT §8.4-27
                    self.assertEqual((result.returncode, responses, len(self.records(self.calls))),
                                     (0 if succeeds else 1,
                                      [("provider_error", first), ("llm_response" if succeeds else "provider_error", last)], 2))
                    rows = [r.get("usage") for r in self.records(self.wal) if r.get("role") == "assistant"]
                    if succeeds:
                        # RFC-ASSERT §5.1-16
                        self.assertEqual((end["context"]["tokens"], rows),
                                         (last["input_tokens"] + last["output_tokens"], [last]))
                    # RFC-ASSERT §8.2-21
                    self.assertEqual((end["usage"], end["session_usage"], rows),
                                     (total, total, [last] if succeeds else []),
                                     f'run usage={end["usage"]}, session usage={end["session_usage"]}, expected={total}')

    # RFC §8.2-18 — v0.4 §8.2 保留 opaque 归属。对同一叶先续跑原 Provider，再换独立 Provider；正文仍须可见。
    # RFC §5.2-41 — 新 Provider 的分叉续跑与原日志前缀隔离，旧助理节点的原始不透明对象保持不变。
    def test_switching_providers_keeps_transcript_without_foreign_opaque(self):
        opaque = {"opaque_origin": "first", "nested": [42, {"synthetic": "A"}]}
        responses = self.root / "responses.json"
        responses.write_text(json.dumps([[
            {"type": "text_delta", "text": "portable assistant text"},
            {"type": "opaque", "data": opaque}, {"type": "done", "finish_reason": "stop"},
        ]]))
        self.success("-q", "-c", self.wal, args=("historical input",))
        responses.unlink()
        seed = self.records(self.wal)
        original, = [r for r in seed if r.get("role") == "assistant"]
        self.success("-q", "-c", self.wal, "--provider", "first", args=("same provider",))
        same, = self.records(self.calls)
        prefix = self.wal.read_bytes()
        self.success("-q", "-c", self.wal, "--leaf", str(original["id"]), "--provider", "second",
                     args=("other provider",))
        switched, = self.records(self.calls)
        current = self.records(self.wal)
        # RFC-ASSERT §5.2-41
        self.assertEqual((self.wal.read_bytes().startswith(prefix),
                          [r.get("provider_opaque") for r in current if r["id"] == original["id"]]), (True, [opaque]))
        histories = [[(r["text"], r.get("provider_opaque")) for r in call["ir"] if r.get("role") == "assistant"]
                     for call in (same, switched)]
        # RFC-ASSERT §8.2-18
        self.assertEqual(([call["provider_bin"] for call in (same, switched)],
                          [call["env"]["ANIX_SESSION_ID"] for call in (same, switched)], histories),
                         (["first", "second"], [seed[0]["session_id"]] * 2,
                          [[("portable assistant text", opaque)], [("portable assistant text", None)]]))

    # RFC §6.2-05 — 外部工具附加 image/png 后，内核将 mime、path 送入同一 tool 消息，保留延迟读盘语义。
    # RFC §8.1-03 — 从最终请求核对 MediaAttachment 仅含 mime 和 path；Core 在调度前不要求图像文件存在。
    # RFC §8.2-04 — RFC 给出的最小 unsupported_media 错误帧须保留原错误码、不可重试，并结束会话。
    def test_media_reference_reaches_adapter_and_minimal_unsupported_error_survives(self):
        self.configure_mode("oneshot")
        path = str(self.root / "lazy-image.png")
        media = {"op": "media", "mime": "image/png", "path": path, "source": "fixture"}
        cmd = "cat > \"$ANIX_CTL\" <<'FRAME'\n" + json.dumps(media) + "\nFRAME"
        tool = {"type": "tool_call", "id": "m", "name": "shell", "arguments": {"cmd": cmd}}
        error = {"type": "error", "code": "unsupported_media", "retryable": False}
        # The RFC specifies this exact frame, without a message key. Provide extra responses so
        # unintended retries stay fully offline and observable by counting actual requests.
        (self.root / "responses.json").write_text(json.dumps([[tool, {"type": "done", "finish_reason": "tool_calls"}]]
                                                            + [[error]] * 4))
        r = self.invoke()
        calls = self.records(self.calls)
        item, = [m for m in calls[1]["ir"] if m.get("role") == "tool"]
        # RFC-ASSERT §6.2-05, §8.1-03
        self.assertEqual((item.get("media"), item["tool_call_id"]), ([{"mime": "image/png", "path": path}], "m"))
        errors = [e for e in self.records(self.trace) if e["type"] == "provider_error"]
        # RFC-ASSERT §8.2-04
        self.assertEqual((r.returncode, len(calls), [(e["code"], e["retryable"]) for e in errors]),
                         (1, 2, [("unsupported_media", False)]))

    # RFC §8.4-04 — Trace 管道读端提前关闭时主进程继续完成任务，正常返回 payload，安静模式无 EPIPE 诊断。
    def test_closed_trace_reader_does_not_interrupt_or_pollute_output(self):
        read, write = os.pipe()
        os.close(read)
        try:
            r = subprocess.run([self.binary, "-q", f"--trace-fd={write}", self.agent, "--", "still-run"],
                               env=self.env, cwd=self.root, stdin=subprocess.DEVNULL, capture_output=True,
                               pass_fds=(write,), timeout=8)
        finally:
            os.close(write)
        # RFC-ASSERT §8.4-04
        self.assertEqual((r.returncode, r.stdout, r.stderr), (0, b"answer", b""))

    # RFC §6.2-06 — 生成含 LF 共 63999 与 65538 字节的 UTF-8 帧，分别观察低于/高于两种 KB 口径的附件。
    def test_control_frame_size_accepts_small_and_never_delivers_oversize(self):
        self.configure_mode("oneshot")
        frames = self.root / "responses.json"
        cmd = 'cat control-frame > "$ANIX_CTL"'
        tool = {"type": "tool_call", "id": "size", "name": "shell", "arguments": {"cmd": cmd}}
        frames.write_text(json.dumps([[tool, {"type": "done", "finish_reason": "tool_calls"}],
                                      [{"type": "text_delta", "text": "ok"}, {"type": "done", "finish_reason": "stop"}]]))
        for size in (63999, 65538):
            with self.subTest(bytes_including_lf=size):
                media = {"op": "media", "mime": "image/png", "path": str(self.root / "frame-image"), "source": ""}
                def encode():
                    return (json.dumps(media, separators=(",", ":")) + "\n").encode()
                media["source"] = "x" * (size - len(encode()))
                wire = encode()
                self.assertEqual(len(wire), size)
                (self.root / "control-frame").write_bytes(wire)
                r = self.invoke()
                calls = self.records(self.calls)
                attachments = [m for c in calls[1:] for msg in c["ir"] for m in msg.get("media", [])]
                # RFC-ASSERT §6.2-06
                self.assertEqual(attachments, [{"mime": "image/png", "path": media["path"]}] if size == 63999 else [])
                if size == 63999:
                    self.assertEqual(r.returncode, 0, r.stderr)
