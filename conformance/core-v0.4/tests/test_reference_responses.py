"""Runtime §6 Responses with the Core's real WAL, params and adapter protocol, entirely on loopback."""
import json
import subprocess

from reference_http import ReferenceHTTPApp, sse


class ReferenceResponses(ReferenceHTTPApp):
    # RFC §8.2-30 — #4 的原入口是 Responses。在两种进程模式下让同一适配器先不带密钥，再带合成密钥请求真实环回服务。
    # RFC §R8-09 — 对每组凭据用同一份配置执行 --doctor 和普通推理；同时观察自检状态、线上请求头和返回正文。
    def test_responses_doctor_and_inference_agree_on_empty_endpoint_credentials(self):
        dialect = "openai-responses"
        for mode in ("oneshot", "coprocess"):
            for key in ("", "fixture-token"):
                with self.subTest(mode=mode, has_key=bool(key)):
                    self.configure_adapter(dialect, mode=mode, key=key)
                    # Permit a future doctor to probe either the model list or the inference endpoint.
                    self.queue_text(dialect, "probe answer")
                    doctor = subprocess.run([self.binary, "--doctor"], env=self.env, cwd=self.root,
                                            stdin=subprocess.DEVNULL, capture_output=True, timeout=8)
                    self.http.replies.clear()
                    before = len(self.http.paths)
                    self.queue_text(dialect, "local answer")
                    result = self.invoke("-q")
                    # RFC-ASSERT §R8-09
                    self.assertEqual((doctor.returncode, result.returncode, result.stdout),
                                     (0, 0, b"local answer"), (doctor.stderr, result.stderr))
                    # RFC-ASSERT §8.2-30
                    self.assertEqual((self.http.paths[before:],
                                      [h.get_all("Authorization", []) for h in self.http.request_headers[before:]]),
                                     (["/v1/responses"], [["Bearer " + key] if key else []]))

    # RFC §3.4-09 — 中间一次 CLI --param 只影响该次请求；比对真实 HTTP body 内的 instructions 与冻结记录。
    # RFC §5.2-15 — 启动三个独立 Core 进程，后续请求按 WAL 实际节点重放历史、保留 session_id 和首条系统提示。
    # RFC §8.2-05 — 以发行包 Responses 驱动运行真实协进程协议并用本地 SSE 完成三轮；另对照 Runtime §6 的映射。
    # RFC §R6-05 — 验证安装态适配器生成的 HTTP body 独立映射 developer 前缀与动态 instructions。
    def test_reference_responses_replays_wal_and_scopes_dynamic_instructions(self):
        self.configure_adapter("openai-responses")
        self.script(prompt="冻结\n提示词")
        dynamic = "current-turn-only"
        for n in range(3):
            with self.subTest(turn=n):
                answer = f"reply-{n}"
                self.queue_text("openai-responses", answer)
                cli = ["--param", "instructions=" + dynamic] if n == 1 else []
                r = self.success("-c", self.wal, *cli, args=(f"question-{n}",))
                # RFC-ASSERT §8.2-05
                self.assertEqual((r.stdout, len(self.http.requests)), (answer.encode(), n + 1))
                body = self.http.requests[-1]
                rows = self.records(self.wal)
                frozen, = [row["text"] for row in rows if row.get("role") == "system"]
                first, *history = body["input"]
                # RFC-ASSERT §3.4-09, §R6-05
                self.assertEqual(("instructions" in body, body.get("instructions"), dynamic in json.dumps(body["input"])),
                                 (n == 1, dynamic if n == 1 else None, False))
                # RFC-ASSERT §5.2-15, §R6-05
                self.assertEqual((first["role"], first["content"], body["prompt_cache_key"]),
                                 ("developer", [{"type": "input_text", "text": frozen}], rows[0]["session_id"]))
                # RFC-ASSERT §5.2-15
                self.assertEqual([(item["role"], item["content"][0]["text"]) for item in history],
                                 [(row["role"], row["text"]) for row in rows[:-1] if row.get("role") in ("user", "assistant")])

    # RFC §8.2-11 — 接收真实响应头与加密 reasoning 项，逐字校验 WAL 保存的数据及再次请求时实际的 HTTP 回放。
    # RFC §R6-04 — 两条分支的 x-codex-turn-state 各自选择，保持相同的稳定 prompt_cache_key。
    # RFC §R6-06 — 逐次观察 Runtime 所列的 session_id HTTP 请求头是否使用同一 WAL 会话。
    def test_responses_turn_state_and_encrypted_items_follow_selected_wal_lineage(self):
        self.configure_adapter("openai-responses")
        reasoning = {"type": "reasoning", "id": "rs_first", "summary": [], "encrypted_content": "encrypted-fixture"}
        events = [
            {"type": "response.output_item.done", "item": reasoning},
            {"type": "response.output_text.delta", "delta": "first answer"},
            {"type": "response.completed", "response": {}},
        ]
        self.http.replies.append((200, sse(*events), {"x-codex-turn-state": "first-state"}))
        self.success("-q", "-c", self.wal, args=("first",))
        history = self.records(self.wal)
        first_leaf = history[-1]["id"]
        saved = history[-1].get("provider_opaque")
        session_id = history[0]["session_id"]
        second = sse({"type": "response.output_text.delta", "delta": "sibling answer"},
                     {"type": "response.completed", "response": {}})
        self.http.replies.append((200, second, {"x-codex-turn-state": "sibling-state"}))
        self.success("-q", "-c", self.wal, args=("sibling",))
        self.queue_text("openai-responses", "normal resume")
        self.success("-q", "-c", self.wal, args=("resume latest",))
        self.queue_text("openai-responses", "branched resume")
        self.success("-q", "-c", self.wal, "--leaf", str(first_leaf), args=("resume earlier",))
        requests, headers = self.http.requests, self.http.request_headers
        # RFC-ASSERT §8.2-11
        self.assertEqual((saved, [[item for item in body["input"] if item.get("type") == "reasoning"]
                                  for body in requests]),
                         ({"responses_turn_state": "first-state", "responses_reasoning_items": [reasoning]},
                          [[], [reasoning], [reasoning], [reasoning]]))
        # RFC-ASSERT §R6-04
        self.assertEqual(([head.get("x-codex-turn-state") for head in headers],
                          [body.get("prompt_cache_key") for body in requests]),
                         ([None, "first-state", "sibling-state", "first-state"], [session_id] * 4))
        # RFC-ASSERT §R6-06
        self.assertEqual([head.get("session_id") for head in headers], [session_id] * 4,
                         f"observed x-session-id: {[head.get('x-session-id') for head in headers]}")
