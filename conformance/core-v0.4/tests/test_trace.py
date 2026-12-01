"""Exercise Trace transports with independent POSIX readers and an offline Provider."""
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile

from offline_app import OfflineApp


class Trace(OfflineApp):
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
