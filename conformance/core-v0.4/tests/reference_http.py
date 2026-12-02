"""Serve fixture-only upstream responses to the application's actual adapter executable."""
from collections import deque
from http.server import HTTPServer
import json
import os
from pathlib import Path
import sys
import threading

from offline_app import OfflineApp

sys.path.append(str(Path(__file__).resolve().parents[3] / "tests"))
from test_provider_dialects import completion, sse
from test_provider_streaming import StreamingResponse


class ReferenceHTTP(StreamingResponse):
    def do_GET(self):
        if self.path != "/v1/models":
            self.send_error(404)
            return
        body = b'{"object":"list","data":[{"id":"offline","object":"model"}]}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    do_HEAD = do_GET

    def do_POST(self):
        self.close_connection = True
        self.server.requests.append(json.loads(self.body()))
        self.server.request_headers.append(self.headers)
        self.server.paths.append(self.path)
        if not self.server.replies:
            self.send_reply(400, b'{"error":{"message":"unexpected request"}}')
            return
        reply = self.server.replies.popleft()
        if callable(reply):
            try:
                reply(self)
            except (BrokenPipeError, ConnectionResetError):
                self.server.disconnected += 1
        else:
            self.send_reply(*reply)

    def send_reply(self, status, body, headers=None):
        self.send_response(status)
        self.send_header("Content-Type", "text/event-stream" if status == 200 else "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)


class ReferenceHTTPApp(OfflineApp):
    def setUp(self):
        super().setUp()
        self.http = HTTPServer(("127.0.0.1", 0), ReferenceHTTP)
        self.http.replies = deque()
        self.http.requests = []
        self.http.request_headers = []
        self.http.paths = []
        self.http.disconnected = 0
        worker = threading.Thread(target=self.http.serve_forever, kwargs={"poll_interval": 0.01})
        worker.start()
        self.addCleanup(self.http.server_close)
        self.addCleanup(worker.join)
        self.addCleanup(self.http.shutdown)

    def configure_adapter(self, dialect, *, mode=None, timeout=4, key="synthetic", shell="none"):
        adapter = self.root / f"anix-provider-{dialect}"
        if not adapter.is_symlink():
            adapter.symlink_to(os.environ["ANIX_RFC_PROVIDER"])
        settings = ['[defaults]', f'provider="{dialect}"', 'model="offline"', f'shell={json.dumps(shell)}',
                    f'[providers.{dialect}]', f'bin={json.dumps(str(adapter))}',
                    f'base_url="http://127.0.0.1:{self.http.server_port}/v1"',
                    f'api_key={json.dumps(key)}', 'api_key_env=""', f'timeout_sec={timeout}']
        if mode is not None:
            settings.append(f'mode="{mode}"')
        self.config.write_text("\n".join(settings) + "\n")

    def queue_text(self, dialect, text):
        event = text_event(dialect, text)
        self.http.replies.append((200, sse(event) + completion(dialect)))


def text_event(dialect, text):
    if dialect == "openai-responses":
        return {"type": "response.output_text.delta", "delta": text}
    if dialect == "openai-compat":
        return {"choices": [{"index": 0, "delta": {"content": text}}]}
    return {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}
