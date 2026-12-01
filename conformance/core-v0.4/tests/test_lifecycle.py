"""Drive the same inbox process through signals, idle, resume, locks and exit notifications."""
import fcntl
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import time

from offline_app import OfflineApp


def inbox_files(directory):
    return list((directory / "new").iterdir())


def notification(path):
    header, body = path.read_bytes().split(b"\n\n", 1)
    return dict(line.decode().split(": ", 1) for line in header.splitlines()), body


class Lifecycle(OfflineApp):
    def start_inbox(self, *, options=(), args=("first-input",)):
        self.inbox = self.root / "inbox"
        self.notify = self.root / "notify"
        self.stderr = self.root / "stderr"
        with self.trace.open("wb") as trace, self.stderr.open("wb") as err:
            argv = [self.binary, "-q", "-c", self.wal, "--inbox", self.inbox, "--idle-timeout", "0",
                    "--inbox-debounce-ms", "0", "--notify", self.notify, "--notify-id", "lifecycle",
                    f"--trace-fd={trace.fileno()}", *options, self.agent, "--", *args]
            self.child = subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                          stdout=subprocess.DEVNULL, stderr=err, pass_fds=(trace.fileno(),))

        child = self.child

        def stop():
            if child.poll() is None:
                child.send_signal(signal.SIGCONT)
                child.terminate()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=5)

        self.addCleanup(stop)
        self.wait_for_idle(1)

    def until(self, description, probe):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            result = probe()
            if result:
                return result
            if self.child.poll() is not None:
                break
            time.sleep(0.01)
        self.fail(f"waiting for {description}, rc={self.child.poll()}, stderr={self.stderr.read_bytes()!r}")

    def events(self):
        # Only parse complete trace records while the child still has this file open.
        return [json.loads(line) for line in self.trace.read_bytes().split(b"\n")[:-1]]

    def wait_for_idle(self, count):
        self.until("idle", lambda: sum(e["type"] == "idle" for e in self.events()) >= count)

    def send(self, body):
        r = subprocess.run([self.binary, "send", self.inbox, body], env=self.env, cwd=self.root,
                           stdin=subprocess.DEVNULL, capture_output=True, timeout=6)
        self.assertEqual(r.returncode, 0, r.stderr)

    # RFC §3.1-02 — 同一真实 flock 争用下，默认立即拒绝与限时等锁分别返回 1 和 124；释放后可正常续跑。
    # RFC §5.2-10 — 持锁期间两个失败入口都不可追加；解锁并允许等锁时只新增一次实际输入。
    # RFC §5.4-01 — 观察真正本地独占锁冲突对应 GENERAL_ERR。
    # RFC §5.4-02 — 持锁超时对应 EX_TIMEOUT，不应触发 Provider。
    def test_wal_lock_conflict_timeout_then_success(self):
        self.success("-c", self.wal)
        before = self.wal.read_bytes()
        with self.wal.open("rb") as locked:
            fcntl.flock(locked, fcntl.LOCK_EX | fcntl.LOCK_NB)
            for options, code in [([], 1), (["--lock-wait=1"], 124)]:
                start = time.monotonic()
                r = self.invoke("-c", self.wal, *options)
                # RFC-ASSERT §3.1-02, §5.2-10
                self.assertEqual((r.returncode, self.wal.read_bytes(), self.calls.exists()), (code, before, False))
                if options:
                    # RFC-ASSERT §5.4-02
                    self.assertEqual((r.returncode, time.monotonic() - start >= 1), (124, True))
                else:
                    # RFC-ASSERT §5.4-01
                    self.assertEqual(r.returncode, 1)
        self.success("-c", self.wal, "--lock-wait", args=("after-unlock",))
        # RFC-ASSERT §5.2-10
        self.assertEqual([r["text"] for r in self.records(self.wal) if r.get("role") == "user"],
                         ["input", "after-unlock"])

    # RFC §5.3-02 — 等待真实 idle 后逐个发送 SIGINT、SIGTERM；验证返回 130/143、回执、释放 WAL 锁。
    # RFC §5.3-03 — SIGTERM 运行与 SIGINT 相同的退出通知及清理流程。
    # RFC §4.3-13 — 信号退出的 Maildir 通知携带过程状态、发送者与先前指定的关联 ID。
    # RFC §5.4-03 — 两种信号的进程状态均须等于 128 + 信号编号。
    def test_interrupt_and_terminate_notify_and_release_writer_lock(self):
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=sig):
                self.start_inbox(args=(sig.name,))
                self.child.send_signal(sig)
                code = self.child.wait(timeout=7)
                # RFC-ASSERT §5.3-02, §5.3-03, §5.4-03
                self.assertEqual(code, 128 + sig)
                notices = [notification(f) for f in inbox_files(self.notify)]
                # RFC-ASSERT §4.3-13
                self.assertEqual([(h["Anix-Exit-Code"], h["Anix-In-Reply-To"], h["Anix-From"]) for h, _ in notices],
                                 [(str(code), "lifecycle", "sample")])
                with self.wal.open("rb") as wal:
                    fcntl.flock(wal, fcntl.LOCK_EX | fcntl.LOCK_NB)
                for f in inbox_files(self.notify):
                    f.unlink()

    # RFC §5.3-04 — 用 waitpid 观察 SIGSTOP 的真实内核状态；停止期间排队的消息只能在 SIGCONT 后被处理。
    def test_stopped_inbox_process_resumes_pending_delivery(self):
        self.start_inbox()
        self.child.send_signal(signal.SIGSTOP)
        def stopped():
            pid, status = os.waitpid(self.child.pid, os.WUNTRACED | os.WNOHANG)
            return status if pid and os.WIFSTOPPED(status) else None
        status = self.until("WIFSTOPPED", stopped)
        self.send("queued-while-stopped")
        # RFC-ASSERT §5.3-04
        self.assertEqual((os.WSTOPSIG(status), len(inbox_files(self.inbox)), len(self.records(self.calls))),
                         (signal.SIGSTOP, 1, 1))
        self.child.send_signal(signal.SIGCONT)
        self.wait_for_idle(2)
        ir = self.records(self.calls)[-1]["ir"]
        user = [m["text"] for m in ir if m.get("role") == "user"][-1]
        # RFC-ASSERT §5.3-04
        self.assertEqual(("queued-while-stopped" in user, inbox_files(self.inbox)), (True, []))

    # RFC §5.3-05 — 在 idle 发送 SIGUSR1 后投递一封消息，下一次普通推理之前必须先出现 tools=[] 的压缩调用。
    # RFC §5.1-03 — 全量压缩在 WAL 留下 checkpoint；收到新消息后仍完成普通推理。
    def test_usr1_compacts_before_next_inference(self):
        self.script({"shell": "/bin/sh"})
        self.start_inbox()
        self.child.send_signal(signal.SIGUSR1)
        self.send("after-signal")
        self.wait_for_idle(2)
        calls = self.records(self.calls)
        # RFC-ASSERT §5.3-05
        self.assertEqual([[t["name"] for t in c["ir"][0]["tools"]] for c in calls],
                         [["shell"], [], ["shell"]])
        # RFC-ASSERT §5.1-03
        self.assertIn("checkpoint", [row["type"] for row in self.records(self.wal)])

    # RFC §5.3-06 — 在 idle 发送 SIGUSR2，只读该子进程报告的快照，核实路径、私有权限、消息历史与 IR 首行。
    def test_usr2_snapshot_is_private_parseable_and_announced_on_stderr(self):
        self.start_inbox()
        self.child.send_signal(signal.SIGUSR2)
        pattern = re.compile(rb"^(/tmp/anix_" + str(self.child.pid).encode() + rb"_[0-9]+\.ctx\.jsonl)\n", re.M)
        match = self.until("snapshot path on stderr", lambda: pattern.search(self.stderr.read_bytes()))
        snapshot = Path(os.fsdecode(match[1]))
        self.addCleanup(snapshot.unlink, missing_ok=True)
        frames = self.records(snapshot)
        # RFC-ASSERT §5.3-06
        self.assertEqual((stat.S_IMODE(snapshot.stat().st_mode), frames[0]["type"], frames[0]["ir_version"],
                          [(r["role"], r["text"]) for r in frames[1:] if r["role"] in ("user", "assistant")]),
                         (0o600, "header", 1, [("user", "first-input"), ("assistant", "answer")]))

    # RFC §4.3-14 — 正常完成、运行时锁冲突、外部钩子 75、等锁超时均投递恰好一封携带状态的通知。
    # RFC §4.3-15 — 锁冲突、超时及钩子中止均须将非空错误摘要交给外部收件人。
    # RFC §5.4-04 — 正常完成返回 EX_OK；通知中包含本轮短答的摘要。
    # RFC §5.4-05 — pre-tool 钩子请求外部介入时，整个进程和对外通知都返回 75。
    def test_notify_for_success_runtime_failure_gate_and_timeout(self):
        self.script({"shell": "/bin/sh"})
        notice = self.root / "status"
        for case, want in (("success", 0), ("lock", 1), ("timeout", 124), ("hook", 75)):
            with self.subTest(case=case):
                options = ["--notify", notice, "-c", self.wal]
                with self.wal.open("ab") as lock:
                    if case in ("lock", "timeout"):
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    if case == "timeout":
                        options.append("--lock-wait=1")
                    if case == "hook":
                        hooks = self.root / "hooks/pre-tool.d"
                        hooks.mkdir(parents=True)
                        hook = hooks / "10-pause"
                        hook.write_text("#!/bin/sh\nexit 75\n")
                        hook.chmod(0o700)
                        frames = [{"type": "tool_call", "id": "pause", "name": "shell", "arguments": {"cmd": ":"}},
                                  {"type": "done", "finish_reason": "tool_calls"}]
                        (self.root / "responses.json").write_text(json.dumps([frames]))
                    r = self.invoke(*options)
                notices = inbox_files(notice)
                # RFC-ASSERT §4.3-14
                self.assertEqual((r.returncode, len(notices)), (want, 1), r.stderr)
                h, body = notification(notices[0])
                notices[0].unlink()
                # RFC-ASSERT §4.3-14
                self.assertEqual((h.get("Anix-Exit-Code"), h.get("Anix-From"), h.get("Anix-In-Reply-To")),
                                 (str(want), "sample", None))
                if case == "success":
                    # RFC-ASSERT §5.4-04
                    self.assertEqual((r.returncode, b"answer" in body), (0, True))
                if case == "hook":
                    # RFC-ASSERT §5.4-05
                    self.assertEqual(r.returncode, 75)
                if case != "success":
                    # RFC-ASSERT §4.3-15
                    self.assertTrue(body.strip(), f"exit {r.returncode} had no error summary")
