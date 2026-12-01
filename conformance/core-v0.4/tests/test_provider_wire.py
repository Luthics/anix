"""Test Core's external adapter protocol using synthetic credentials, local processes and JSONL."""
import json
import os
import subprocess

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
