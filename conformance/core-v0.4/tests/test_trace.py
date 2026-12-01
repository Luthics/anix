"""Exercise Trace transports with independent POSIX readers and an offline Provider."""
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import tempfile
import time

from offline_app import OfflineApp


class Trace(OfflineApp):
    # RFC §8.4-21 — 先从真实匿名管道读到结构化事件，再关闭读端。Provider 此后交付，Core 不因 EPIPE 中断，也不污染 stderr。
    def test_trace_consumer_can_disconnect_after_observing_live_events(self):
        self.script({"name": "disconnect-fixture"})
        peer = self.root / "first"
        peer.write_text(f"#!{sys.executable}\n" + """import json, sys, time
from pathlib import Path
sys.stdin.buffer.read()
deadline = time.monotonic() + 10
while not Path("peer-can-finish").exists():
    if time.monotonic() >= deadline:
        sys.exit(9)
    time.sleep(0.01)
print(json.dumps({"type": "text_delta", "text": "after receiver close"}))
print(json.dumps({"type": "done", "finish_reason": "stop"}))
""")
        read, write = os.pipe()
        with os.fdopen(read, "rb") as sink, os.fdopen(write, "wb") as source:
            argv = [self.binary, "-q", f"--trace-fd={write}", self.agent, "--", "produce events"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, pass_fds=(write,), stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                source.close()
                try:
                    deadline = time.monotonic() + 7
                    pending = b""
                    events = []
                    while not any(row["type"] == "llm_request_start" for row in events):
                        available, _, _ = select.select([sink], [], [], max(0, deadline - time.monotonic()))
                        self.assertTrue(available, "waiting for the first real Provider request event")
                        chunk = os.read(read, 65536)
                        self.assertTrue(chunk, "Trace closed before a Provider request")
                        *complete, pending = (pending + chunk).split(b"\n")
                        events.extend(json.loads(line) for line in complete if line)
                    sink.close()
                    (self.root / "peer-can-finish").touch()
                    out, err = child.communicate(timeout=7)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.communicate()
        preview = [row["type"] for row in events if row["type"] in ("run_start", "cycle_start", "llm_request_start")]
        # RFC-ASSERT §8.4-21
        self.assertEqual((preview, {(row["pid"], row["ppid"], row["agent"]) for row in events},
                          all(row["v"] and row["ts"] for row in events), child.returncode, out, err),
                         (["run_start", "cycle_start", "llm_request_start"],
                          {(child.pid, os.getpid(), "disconnect-fixture")}, True, 0, b"after receiver close", b""))

    # RFC §8.4-06 — 先填满可写 Trace 管道并恢复普通阻塞模式；读端持续在线但不消费，推理仍须交付完整结果并退出。
    def test_full_trace_pipe_does_not_hold_inference_open(self):
        reader, writer = os.pipe()
        with os.fdopen(reader, "rb") as sink, os.fdopen(writer, "wb") as source:
            os.set_blocking(writer, False)
            for chunk in (b"x" * 65536, b"x"):
                try:
                    while True:
                        os.write(writer, chunk)
                except BlockingIOError:
                    pass
            os.set_blocking(writer, True)
            argv = [self.binary, "-q", f"--trace-fd={writer}", self.agent, "--", "answer now"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, pass_fds=(writer,),
                                  stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                source.close()
                try:
                    stdout, stderr = child.communicate(timeout=5)
                    needed_disconnect = False
                except subprocess.TimeoutExpired:
                    # Release the same blocked writer. If closing the reader restores progress,
                    # report that observation along with the actual exit status and output.
                    sink.close()
                    needed_disconnect = True
                    try:
                        stdout, stderr = child.communicate(timeout=5)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        stdout, stderr = child.communicate()
        # RFC-ASSERT §8.4-06
        self.assertEqual((needed_disconnect, child.returncode, stdout), (False, 0, b"answer"), stderr)

    # RFC §8.4-07 — 用独立 Unix socket 读取完整 JSONL。逐事件核对 pid、ppid、agent 及公共信封，验证运行和推理有首尾事件。
    # RFC §8.4-08 — 首次运行及续跑的 run_start 配置、会话标识和 fresh_session 要与实际 WAL 和启动参数一致。
    def test_journal_peer_observes_fresh_and_resumed_session_events(self):
        self.script({"name": "journal-agent"})
        # sockaddr_un paths can be as short as 104 bytes on macOS. The private
        # short directory keeps the test independent of the host's TMPDIR length.
        with tempfile.TemporaryDirectory(dir="/tmp") as directory, socket.socket(socket.AF_UNIX) as listener:
            self.env["XDG_RUNTIME_DIR"] = directory
            journal = Path(directory) / "anix/journal.sock"
            journal.parent.mkdir(mode=0o700)
            listener.bind(str(journal))
            listener.listen()
            listener.settimeout(6)
            for fresh in (True, False):
                with self.subTest(fresh=fresh):
                    argv = [self.binary, "-q", "-c", self.wal, self.agent, "--", "question"]
                    with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                        try:
                            conn, _ = listener.accept()
                            with conn, conn.makefile("rb") as frames:
                                conn.settimeout(6)
                                events = [json.loads(line) for line in frames]
                            stdout, stderr = child.communicate(timeout=6)
                        finally:
                            if child.poll() is None:
                                child.kill()
                                child.communicate()
                    self.assertEqual((child.returncode, stdout), (0, b"answer"), stderr)
                    names = [e["type"] for e in events]
                    lifecycle = ["run_start", "cycle_start", "llm_request_start", "llm_response", "cycle_end", "run_end"]
                    # RFC-ASSERT §8.4-07
                    self.assertEqual(([n for n in names if n in lifecycle],
                                      {(e["pid"], e["ppid"], e["agent"]) for e in events},
                                      all(e["v"] and e["ts"] for e in events)),
                                     (lifecycle, {(child.pid, os.getpid(), "journal-agent")}, True))
                    start = next(e for e in events if e["type"] == "run_start")
                    expected = {"session_id": self.records(self.wal)[0]["session_id"], "provider": "first",
                                "model": "config-model", "shell": "none", "output": "reply",
                                "fresh_session": fresh, "inbox_mode": False}
                    # RFC-ASSERT §8.4-08
                    self.assertEqual({key: start.get(key) for key in expected}, expected)

    # RFC §8.4-10 — 从同一轮 Trace 校验 Provider 请求、两个实际工具执行与普通应答的可观察边界。
    # RFC §8.4-11 — 对照两个工具结果的 WAL turn_id、最终叶子以及 cycle_start/end 中的同一个 cycle_id。
    # RFC §5.1-10 — 新会话的非 system 轮次从 1 开始且保持递增，两个工具输出带各自的回喂锚点。
    # RFC §6.1-08 — 两个实际工具的成功和错误状态分别进入输出锚点，使用同一轮次的真实退出码。
    # RFC §8.4-22 — 同一轮的两次推理和两次工具各有可对照的开始与结束事件。
    def test_trace_brackets_two_real_tools_between_provider_requests(self):
        self.script({"shell": "/bin/sh"})
        markers = {"first-tool": ("one", 0), "second-tool": ("two", 7)}
        tool_calls = [
            {"type": "tool_call", "id": key, "name": "shell", "arguments": {"cmd": f"printf {label}; exit {status}"}}
            for key, (label, status) in markers.items()
        ]
        frames = [tool_calls + [{"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "trace answer"}, {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(frames))
        result = self.success("-q", "-c", self.wal)
        events = self.records(self.trace)
        names = [row["type"] for row in events]
        positions = {name: [i for i, n in enumerate(names) if n == name]
                     for name in ("llm_request_start", "llm_response", "tool_start", "tool_end")}
        first_request, last_request = positions["llm_request_start"]
        first_response, last_response = positions["llm_response"]
        tool_start = {events[i]["tool_call_id"]: i for i in positions["tool_start"]}
        tool_end = {events[i]["tool_call_id"]: i for i in positions["tool_end"]}
        # RFC-ASSERT §8.4-10, §8.4-22
        self.assertEqual((set(tool_start), set(tool_end), len(positions["tool_start"]), len(positions["tool_end"]),
                          names.index("cycle_start") < first_request < first_response,
                          all(first_response < tool_start[k] < tool_end[k] < last_request for k in markers),
                          last_request < last_response < names.index("cycle_end"), result.stdout),
                         (set(markers), set(markers), 2, 2, True, True, True, b"trace answer"))
        rows = self.records(self.wal)
        tools = {row["tool_call_id"]: row for row in rows if row.get("role") == "tool"}
        start, end = (events[names.index(name)] for name in ("cycle_start", "cycle_end"))
        # RFC-ASSERT §8.4-11
        self.assertEqual((type(start.get("start_turn_id")), start.get("cycle_id") == end.get("cycle_id"),
                          end.get("leaf_id"), [(events[tool_end[k]]["turn_id"], events[tool_end[k]]["exit_code"])
                                               for k in markers]),
                         (int, True, rows[-1]["id"], [(tools[k]["turn_id"], code) for k, (_, code) in markers.items()]))
        turns = [row["turn_id"] for row in rows if row.get("role") in ("user", "assistant", "tool")]
        # RFC-ASSERT §5.1-10, §6.1-08
        self.assertEqual((turns[0], sorted(set(turns)), [tools[k]["text"].splitlines() for k in markers]),
                         (1, turns, [[f'[t{tools[k]["turn_id"]}] exit={code}', label]
                                     for k, (label, code) in markers.items()]))

    # RFC §8.4-12 — 合法不可重试错误发生在 llm_request_start 后与 cycle_end 前；对应这一轮没有 llm_response。
    def test_trace_brackets_terminal_provider_error_without_success_event(self):
        failure = {"type": "error", "code": "unsupported_media", "message": "fixture refused request", "retryable": False}
        (self.root / "responses.json").write_text(json.dumps([[failure]]))
        result = self.invoke("-q")
        relevant = {"cycle_start", "llm_request_start", "llm_response", "provider_error", "cycle_end", "run_end"}
        events = [row for row in self.records(self.trace) if row["type"] in relevant]
        errors = [(row.get("code"), row.get("retryable")) for row in events if row["type"] == "provider_error"]
        # RFC-ASSERT §8.4-12
        self.assertEqual((result.returncode, [row["type"] for row in events], errors, len(self.records(self.calls))),
                         (1, ["cycle_start", "llm_request_start", "provider_error", "cycle_end", "run_end"],
                          [("unsupported_media", False)], 1), result.stderr)
