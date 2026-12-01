"""Runtime §6 Responses with the Core's real WAL, params and adapter protocol, entirely on loopback."""
from collections import deque
from http.server import HTTPServer
import json
import os
from pathlib import Path
import sys
import threading

from offline_app import OfflineApp

# Reuse the loopback SSE fixture also used to check the historical Responses wire format.
sys.path.append(str(Path(__file__).resolve().parents[3] / "tests"))
from test_provider_dialects import AdapterHTTP, completion, sse


class ReferenceResponses(OfflineApp):
    # RFC §3.4-09 — 中间一次 CLI --param 只影响该次请求；比对真实 HTTP body 内的 instructions 与冻结记录。
    # RFC §5.2-15 — 启动三个独立 Core 进程，后续请求按 WAL 实际节点重放历史、保留 session_id 和首条系统提示。
    # RFC §8.2-05 — 以发行包 Responses 驱动运行真实协进程协议并用本地 SSE 完成三轮；另对照 Runtime §6 的映射。
    def test_reference_responses_replays_wal_and_scopes_dynamic_instructions(self):
        http = HTTPServer(("127.0.0.1", 0), AdapterHTTP)
        http.replies = deque()
        http.requests = []
        http.request_headers = []
        worker = threading.Thread(target=http.serve_forever, kwargs={"poll_interval": 0.01})
        worker.start()
        self.addCleanup(http.server_close)
        self.addCleanup(worker.join)
        self.addCleanup(http.shutdown)
        adapter = self.root / "anix-provider-openai-responses"
        adapter.symlink_to(os.environ["ANIX_RFC_PROVIDER"])
        self.config.write_text(f'[defaults]\nprovider="openai-responses"\nmodel="offline"\nshell="none"\n'
                               f'[providers.openai-responses]\nbin="{adapter}"\n'
                               f'base_url="http://127.0.0.1:{http.server_port}/v1"\n'
                               'api_key="synthetic"\napi_key_env=""\ntimeout_sec=4\n')
        self.script(prompt="冻结\n提示词")
        dynamic = "current-turn-only"
        for n in range(3):
            with self.subTest(turn=n):
                answer = f"reply-{n}"
                event = {"type": "response.output_text.delta", "delta": answer}
                http.replies.append((200, sse(event) + completion("openai-responses"), None))
                cli = ["--param", "instructions=" + dynamic] if n == 1 else []
                r = self.success("-c", self.wal, *cli, args=(f"question-{n}",))
                # RFC-ASSERT §8.2-05
                self.assertEqual((r.stdout, len(http.requests)), (answer.encode(), n + 1))
                body = http.requests[-1]
                rows = self.records(self.wal)
                frozen, = [row["text"] for row in rows if row.get("role") == "system"]
                first, *history = body["input"]
                # RFC-ASSERT §3.4-09
                self.assertEqual(("instructions" in body, body.get("instructions"), dynamic in json.dumps(body["input"])),
                                 (n == 1, dynamic if n == 1 else None, False))
                # RFC-ASSERT §5.2-15
                self.assertEqual((first["role"], first["content"], body["prompt_cache_key"]),
                                 ("developer", [{"type": "input_text", "text": frozen}], rows[0]["session_id"]))
                # RFC-ASSERT §5.2-15
                self.assertEqual([(item["role"], item["content"][0]["text"]) for item in history],
                                 [(row["role"], row["text"]) for row in rows[:-1] if row.get("role") in ("user", "assistant")])
