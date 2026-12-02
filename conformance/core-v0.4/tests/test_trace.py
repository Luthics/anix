"""Exercise Trace transports with independent POSIX readers and an offline Provider."""
from contextlib import ExitStack, contextmanager
import errno
import json
import os
from pathlib import Path
import select
import shlex
import socket
import subprocess
import sys
import tempfile
import time

from offline_app import OfflineApp
from test_history import text_frames, tool_frames


class Trace(OfflineApp):
    @contextmanager
    def journal_listener(self, backlog=8):
        # Keep the private Unix-domain address short enough for macOS.
        with tempfile.TemporaryDirectory(dir="/tmp") as directory, socket.socket(socket.AF_UNIX) as listener:
            self.env["XDG_RUNTIME_DIR"] = directory
            journal = Path(directory) / "anix/journal.sock"
            journal.parent.mkdir(mode=0o700)
            listener.bind(str(journal))
            listener.listen(backlog)
            listener.settimeout(6)
            yield listener, journal

    def prepare_journal_tool(self, command):
        self.script({"shell": "/bin/sh"})
        frames = [tool_frames(command, "journal-tool"), text_frames("journal answer")]
        (self.root / "responses.json").write_text(json.dumps(frames))

    def spawn_journal_trial(self):
        argv = [self.binary, "-q", "-c", self.wal, self.agent, "--", "journal question"]
        return subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)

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
        with self.journal_listener() as (listener, _):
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

    # RFC §8.4-37 — 保持真实 journal 监听器在线，用独立连接占满 accept 队列。Core 不依赖采集者接入即可交付并落盘。
    def test_full_journal_accept_queue_does_not_hold_core_startup_open(self):
        self.prepare_journal_tool("printf journal-tool-output")
        with self.journal_listener(backlog=1) as (listener, journal), ExitStack() as peers:
            queued = 0
            for _ in range(16):
                conn = peers.enter_context(socket.socket(socket.AF_UNIX))
                conn.setblocking(False)
                status = conn.connect_ex(str(journal))
                if status:
                    break
                queued += 1
            self.assertGreater(queued, 0)
            self.assertIn(status, {errno.EAGAIN, errno.EWOULDBLOCK, errno.ECONNREFUSED})
            with self.spawn_journal_trial() as child:
                needed_listener_close = False
                try:
                    output, stderr = child.communicate(timeout=4)
                except subprocess.TimeoutExpired:
                    needed_listener_close = True
                    listener.close()
                    try:
                        output, stderr = child.communicate(timeout=6)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        output, stderr = child.communicate(timeout=3)
        rows = self.records(self.wal) if self.wal.exists() else []
        tool_outputs = [row["text"].splitlines()[-1] for row in rows if row.get("role") == "tool"]
        request_count = len(self.records(self.calls)) if self.calls.exists() else 0
        # RFC-ASSERT §8.4-37
        self.assertEqual((needed_listener_close, child.returncode, output, stderr,
                          tool_outputs, request_count),
                         (False, 0, b"journal answer", b"", ["journal-tool-output"], 2))

    # RFC §8.4-38 — journal 收到工具启动并且实际工具仍在运行时断线。工具继续完成，后续 Provider 与提交的 WAL 均保留结果。
    def test_journal_disconnect_does_not_abort_a_real_tool_or_wal_commit(self):
        gate = self.root / "journal-tool"
        gate.write_text("""import time
from pathlib import Path

Path("journal-tool-ready").touch()
deadline = time.monotonic() + 15
while not Path("journal-tool-release").exists():
    if time.monotonic() >= deadline:
        raise SystemExit(9)
    time.sleep(0.02)
print("journal tool completed", end="")
""")
        self.prepare_journal_tool(shlex.join([sys.executable, str(gate)]))
        with self.journal_listener() as (listener, _), self.spawn_journal_trial() as child:
            try:
                conn, _ = listener.accept()
                with conn, conn.makefile("rb") as frames:
                    conn.settimeout(6)
                    for line in frames:
                        start = json.loads(line)
                        if start["type"] == "tool_start":
                            break
                    else:
                        self.fail("journal closed before the tool started")
                    deadline = time.monotonic() + 6
                    ready = self.root / "journal-tool-ready"
                    while not ready.exists() and time.monotonic() < deadline:
                        time.sleep(0.02)
                    observed_live_tool = ready.exists() and child.poll() is None
                (self.root / "journal-tool-release").touch()
                output, stderr = child.communicate(timeout=6)
            finally:
                (self.root / "journal-tool-release").touch()
                if child.poll() is None:
                    child.kill()
                    child.communicate(timeout=3)
        rows = self.records(self.wal)
        tool, = [row for row in rows if row.get("role") == "tool"]
        calls = self.records(self.calls)
        replayed_tool, = [row for row in calls[-1]["ir"] if row.get("role") == "tool"]
        # RFC-ASSERT §8.4-38
        self.assertEqual((start.get("tool_call_id"), observed_live_tool, child.returncode, output, stderr,
                          len(calls), tool["text"].splitlines()[-1], replayed_tool["text"], rows[-1]["text"]),
                         ("journal-tool", True, 0, b"journal answer", b"", 2, "journal tool completed",
                          tool["text"], "journal answer"))

    # RFC §4.1-12 — fd 1 与 WAL 保留全部实际正文，Trace 背压不能影响这两个交付。
    # RFC §4.1-13 — 通过显式 Trace FD 输出的每条完整行仍是可解析的 JSONL。
    # RFC §8.4-39 — 独立读端只暂停至第一条大增量已交付，再恢复读取。此后任何以 LF 完成的记录均可单独解析。
    def test_trace_can_resume_after_partial_write_without_merging_jsonl_records(self):
        self.env["ANIX_TRACE_LEVEL"] = "deltas"
        expected_prefix = b"L" * 65536
        provider = self.root / "first"
        provider.write_text(f"#!{sys.executable}\n" + """import json, sys, time
from pathlib import Path

def wait_for(name):
    deadline = time.monotonic() + 12
    while not Path(name).exists():
        if time.monotonic() >= deadline:
            raise SystemExit(9)
        time.sleep(0.02)

sys.stdin.buffer.read()
wait_for("allow-large-delta")
print(json.dumps({"type": "text_delta", "text": "L" * 65536}), flush=True)
wait_for("allow-tail-delta")
print(json.dumps({"type": "text_delta", "text": "tail"}), flush=True)
print(json.dumps({"type": "done", "finish_reason": "stop"}), flush=True)
""")
        consumer, writer = socket.socketpair()
        with consumer, writer:
            writer.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
            self.assertLess(writer.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF), len(expected_prefix))
            writer.setblocking(False)
            fd = writer.fileno()
            argv = [self.binary, "-q", "-c", self.wal, f"--trace-fd={fd}", self.agent, "--", "partial trace"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, pass_fds=(fd,)) as child:
                writer.close()
                trace_bytes, output = bytearray(), bytearray()
                try:
                    consumer.settimeout(6)
                    while not any(json.loads(line)["type"] == "llm_request_start"
                                  for line in trace_bytes.split(b"\n")[:-1]):
                        chunk = consumer.recv(4096)
                        self.assertTrue(chunk, "trace closed before recording the initial Provider request")
                        trace_bytes.extend(chunk)
                    (self.root / "allow-large-delta").touch()
                    deadline = time.monotonic() + 6
                    while len(output) < len(expected_prefix):
                        # Core attempts the Trace write before streaming this delta to fd 1.
                        ready, _, _ = select.select([child.stdout], [], [], max(0, deadline - time.monotonic()))
                        self.assertTrue(ready, "paused Trace reader prevented stdout delivery")
                        chunk = os.read(child.stdout.fileno(), len(expected_prefix) - len(output))
                        self.assertTrue(chunk, "stdout closed during the large delta")
                        output.extend(chunk)
                    consumer.setblocking(False)
                    try:
                        while chunk := consumer.recv(65536):
                            trace_bytes.extend(chunk)
                    except BlockingIOError:
                        pass
                    (self.root / "allow-tail-delta").touch()
                    tail, stderr = child.communicate(timeout=6)
                    consumer.settimeout(6)
                    while chunk := consumer.recv(65536):
                        trace_bytes.extend(chunk)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.communicate(timeout=3)
        saved, = [row["text"] for row in self.records(self.wal) if row.get("role") == "assistant"]
        # RFC-ASSERT §4.1-12
        self.assertEqual((child.returncode, output + tail == expected_prefix + b"tail", saved.encode() == output + tail),
                         (0, True, True), stderr)
        invalid = []
        envelope = {"v", "ts", "pid", "ppid", "agent", "type"}
        # Allow a stream to close after partial output. Only LF-terminated records are credited.
        for line in trace_bytes.split(b"\n")[:-1]:
            try:
                record = json.loads(line)
            except ValueError:
                record = None
            if not isinstance(record, dict) or not envelope <= record.keys():
                invalid.append((len(line), line[-36:]))
        # RFC-ASSERT §4.1-13, §8.4-39
        self.assertEqual(invalid, [])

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
