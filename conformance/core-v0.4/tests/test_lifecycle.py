"""Drive the same inbox process through signals, idle, resume, locks and exit notifications."""
import fcntl
import json
import os
from pathlib import Path
import shlex
import re
import signal
import socket
import stat
import subprocess
import sys
import sys
import tempfile
import time

from offline_app import OfflineApp
from test_history import text_frames, tool_frames
from test_maildir import make_maildir, publish, single_mail_body


def inbox_files(directory):
    return list((directory / "new").iterdir())


def notification(path):
    header, body = path.read_bytes().split(b"\n\n", 1)
    return dict(line.decode().split(": ", 1) for line in header.splitlines()), body


def snapshot_paths(pid, stderr):
    pattern = rb"^(/tmp/anix_" + str(pid).encode() + rb"_[0-9]+\.ctx\.jsonl)\n"
    return [Path(os.fsdecode(path)) for path in re.findall(pattern, stderr, re.M)]


class Lifecycle(OfflineApp):
    def start_inbox(self, *, idle=0, debounce=0, options=(), args=("first-input",)):
        self.inbox = self.root / "inbox"
        self.notify = self.root / "notify"
        self.stderr = self.root / "stderr"
        idle_option = () if idle is None else ("--idle-timeout", str(idle))
        with self.trace.open("wb") as trace, self.stderr.open("wb") as err:
            argv = [self.binary, "-q", "-c", self.wal, "--inbox", self.inbox.name, *idle_option,
                    "--inbox-debounce-ms", str(debounce), "--notify", self.notify, "--notify-id", "lifecycle",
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

    def until(self, description, probe, timeout=8):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            result = probe()
            if result:
                return result
            if self.child.poll() is not None:
                # The receiver may publish its last reply between the first probe and exit.
                result = probe()
                if result:
                    return result
                break
            time.sleep(0.05)
        self.fail(f"waiting for {description}, rc={self.child.poll()}, stderr={self.stderr.read_bytes()!r}")

    def events(self):
        # Only parse complete trace records while the child still has this file open.
        return [json.loads(line) for line in self.trace.read_bytes().split(b"\n")[:-1]]

    def stopped_status(self):
        pid, status = os.waitpid(self.child.pid, os.WUNTRACED | os.WNOHANG)
        return status if pid and os.WIFSTOPPED(status) else None

    def wait_for_idle(self, count):
        self.until("idle", lambda: sum(e["type"] == "idle" for e in self.events()) >= count)

    def send(self, body):
        r = subprocess.run([self.binary, "send", self.inbox, body], env=self.env, cwd=self.root,
                           stdin=subprocess.DEVNULL, capture_output=True, timeout=6)
        self.assertEqual(r.returncode, 0, r.stderr)

    def take_snapshot(self, previous=0):
        self.child.send_signal(signal.SIGUSR2)
        paths = self.until("new snapshot path on stderr",
                           lambda: snapshot_paths(self.child.pid, self.stderr.read_bytes())[previous:])
        snapshot = paths[0]
        self.addCleanup(snapshot.unlink, missing_ok=True)
        return snapshot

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

    # RFC §3.1-02 — 裸 --lock-wait 在真实冲突期间跨过一秒期限，且两种终止信号仍可中断。
    # RFC §5.2-10 — 等锁中断时，已有 WAL 字节完整，Provider 没有收到后续请求。
    def test_unbounded_wal_lock_wait_remains_interruptible(self):
        self.success("-q", "-c", self.wal)
        self.calls.unlink()
        prefix = self.wal.read_bytes()
        with self.wal.open("rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            for sig in (signal.SIGINT, signal.SIGTERM):
                with self.subTest(signal=sig.name):
                    argv = [self.binary, "-q", "-c", self.wal, "--lock-wait", self.agent, "--", "never dispatched"]
                    with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
                        try:
                            with self.assertRaises(subprocess.TimeoutExpired):
                                process.wait(timeout=1.1)
                            process.send_signal(sig)
                            stdout, stderr = process.communicate(timeout=6)
                        finally:
                            if process.poll() is None:
                                process.kill()
                                process.communicate(timeout=5)
                    # RFC-ASSERT §3.1-02
                    self.assertEqual((process.returncode, stdout), (128 + sig.value, b""), stderr)
                    # RFC-ASSERT §5.2-10
                    self.assertEqual((self.calls.exists(), self.wal.read_bytes() == prefix), (False, True))

    # RFC §3.1-26 — 极大等锁期限若有效，无争用时立即续跑；若超出实现范围，须用配置错误提前拒绝。
    def test_oversized_wal_lock_deadline_does_not_crash_or_create_a_partial_wal(self):
        self.success("-q", "-c", self.wal, args=("preserved input",))
        prefix = self.wal.read_bytes()
        for target, previous in ((self.wal, prefix), (self.root / "new.wal", b"")):
            with self.subTest(target=target.name):
                result = self.invoke("-q", "-c", target, f"--lock-wait={2**64 - 1}", args=("new input",))
                after = target.read_bytes() if target.exists() else None
                calls = self.records(self.calls) if self.calls.exists() else []
                users = [r["text"] for call in calls for r in call["ir"] if r.get("role") == "user"]
                if result.returncode == 0:
                    persisted = after is not None and len(after) > len(previous) and after.startswith(previous)
                    expected_users = ["preserved input", "new input"] if previous else ["new input"]
                    expected = (0, b"answer", 1, expected_users, True)
                else:
                    persisted = after == (previous or None)
                    expected = (2, b"", 0, [], True)
                # RFC-ASSERT §3.1-26
                self.assertEqual((result.returncode, result.stdout, len(calls), users, persisted), expected, result.stderr)

    # RFC §3.1-20 — --idle-timeout 0 的空队列在实际进入 idle 后跨过一秒，不自行退出或触发 Provider。
    # RFC §4.3-39 — 禁用空闲退出时，队列空且无租约也应保持接收进程存活。
    def test_zero_idle_timeout_remains_live_with_no_pending_hold(self):
        self.start_inbox(idle=0, args=())
        with self.assertRaises(subprocess.TimeoutExpired):
            self.child.wait(timeout=1.25)
        idles = [row["active_holds"] for row in self.events() if row["type"] == "idle"]
        # RFC-ASSERT §3.1-20, §4.3-39
        self.assertEqual((self.child.poll(), idles, self.calls.exists()), (None, [0], False))

    # RFC §3.1-23 — 省略 CLI、环境和配置的空闲限制后，真实 idle 事件报告默认的 300 秒。
    def test_unconfigured_inbox_idle_timeout_reports_the_default(self):
        self.start_inbox(idle=None, args=())
        first, = [row for row in self.events() if row["type"] == "idle"]
        # RFC-ASSERT §3.1-23
        self.assertEqual((first["idle_timeout_sec"], first["active_holds"], self.child.poll(), self.calls.exists()),
                         (300, 0, None, False))

    # RFC §4.3-39 — 耗尽真正的空闲期后，常驻 Provider 读到 EOF，接收进程退出 0，WAL 可立即再锁。
    # RFC §8.2-14 — 真实 coprocess 服务首轮与下一封邮件，两个请求使用同一个子进程。
    def test_idle_exit_gracefully_closes_the_coprocess_and_releases_the_wal(self):
        self.config.write_text(self.config.read_text().replace('mode="oneshot"', 'mode="coprocess"'))
        provider = self.root / "first"
        with provider.open("a") as source:
            source.write('\nPath("provider-eof").write_text(str(os.getpid()))\n')
        self.start_inbox(idle=3, args=("initial",))
        self.send("last queued work")
        self.wait_for_idle(2)
        self.assertEqual(self.child.wait(timeout=8), 0, self.stderr.read_bytes())
        calls = self.records(self.calls)
        # RFC-ASSERT §8.2-14
        self.assertEqual((len(calls), {call["pid"] for call in calls},
                          all(call["env"]["ANIX_PROVIDER_MODE"] == "coprocess" for call in calls),
                          any("last queued work" in row.get("text", "") for row in calls[-1]["ir"])),
                         (2, {calls[0]["pid"]}, True, True))
        end, = [row for row in self.events() if row["type"] == "run_end"]
        with self.wal.open("rb") as sink:
            fcntl.flock(sink, fcntl.LOCK_EX | fcntl.LOCK_NB)
        # RFC-ASSERT §4.3-39
        self.assertEqual(((self.root / "provider-eof").read_text(), end["exit_code"],
                          [row["active_holds"] for row in self.events() if row["type"] == "idle"],
                          sorted(entry.name for entry in (self.inbox / "new").iterdir())),
                         (str(calls[0]["pid"]), 0, [0, 0], []))

    # RFC §3.3-18 — 同一常驻进程顺序处理两个批次，每个都恰好耗用两次推理，并照各自上限完成。
    # RFC §4.3-56 — 首封的回执和 WAL 已可读才发送第二封。两个独立批次各有一条 cycle_end 和自己的回复。
    def test_each_maildir_cycle_receives_a_fresh_turn_budget(self):
        self.script({"shell": "/bin/sh", "max_turns": 2})
        requests = []
        for n in (1, 2):
            requests.extend((tool_frames(f"printf 'tool-{n}'", f"tool-{n}"), text_frames(f"answer-{n}")))
        (self.root / "responses.json").write_text(json.dumps(requests))
        self.start_inbox(args=(), options=("--no-compact",))
        for n in (1, 2):
            message_id = f"batch-{n}"
            peer = make_maildir(self.root / f"turn-peer-{n}")
            publish(self.inbox, message_id, {"Anix-Message-Id": message_id, "Anix-Reply-To": peer}, message_id.encode())
            self.until(f"cycle_end for {message_id}", lambda: any(
                row["type"] == "cycle_end" and row.get("message_ids") == [message_id] for row in self.events()))
            reply, = inbox_files(peer)
            headers, body = notification(reply)
            assistants = [row.get("text") for row in self.records(self.wal) if row.get("role") == "assistant"]
            # RFC-ASSERT §3.3-18
            self.assertEqual(len(self.records(self.calls)), 2 * n)
            # RFC-ASSERT §4.3-56
            self.assertEqual((headers["Anix-In-Reply-To"], headers["Anix-Exit-Code"], body, assistants[-1]),
                             (message_id, "0", f"answer-{n}".encode(), f"answer-{n}"))
        calls = self.records(self.calls)
        ends = [row for row in self.events() if row["type"] == "cycle_end"]
        # RFC-ASSERT §3.3-18, §4.3-56
        self.assertEqual((len(calls), len({row["cycle_id"] for row in ends}),
                          [(row["pid"], row["message_ids"], row["exit_code"]) for row in ends]),
                         (4, 2, [(self.child.pid, [f"batch-{n}"], 0) for n in (1, 2)]))

    # RFC §5.1-24 — 首个 Maildir 批次成功后留下实测助理用量，下一封短信也必须按该用量估算水位。
    # RFC §4.3-57 — 同一个收件端为第一封发送成功响应，为预算熔断的第二封发送独立的 124 响应。
    def test_later_maildir_cycle_keeps_the_metered_context_from_the_first(self):
        self.script({"max_tokens": 1024})
        usage = {"input_tokens": 1200, "output_tokens": 5}
        (self.root / "responses.json").write_text(json.dumps([text_frames("first answer", usage=usage),
                                                             text_frames("unexpected second reply")]))
        self.mask_contract_hook()
        self.start_inbox(args=(), options=("--no-compact",))
        for message_id, expected_code, expected_body in (("first", "0", b"first answer"), ("second", "124", b"")):
            peer = make_maildir(self.root / f"context-peer-{message_id}")
            publish(self.inbox, message_id, {"Anix-Message-Id": message_id, "Anix-Reply-To": peer}, message_id.encode())
            self.until(f"reply for {message_id}", lambda: inbox_files(peer))
            reply, = inbox_files(peer)
            headers, body = notification(reply)
            # RFC-ASSERT §4.3-57
            self.assertEqual((headers["Anix-In-Reply-To"], headers["Anix-Exit-Code"], body),
                             (message_id, expected_code, expected_body))
        calls = self.records(self.calls)
        assistants = [row for row in self.records(self.wal) if row.get("role") == "assistant"]
        # RFC-ASSERT §5.1-24
        self.assertEqual((len(calls), [(row["text"], row["usage"]["input_tokens"]) for row in assistants]),
                         (1, [("first answer", 1200)]))

    # RFC §5.3-02 — 等待真实 idle 后逐个发送 SIGINT、SIGTERM；验证返回 130/143、回执、释放 WAL 锁。
    # RFC §5.3-03 — SIGTERM 运行与 SIGINT 相同的退出通知及清理流程。
    # RFC §4.3-13 — 信号退出的 Maildir 通知携带过程状态、发送者与先前指定的关联 ID。
    # RFC §5.4-03 — 两种信号的进程状态均须等于 128 + 信号编号。
    # RFC §3.1-22 — CLI --notify-id 向信号退出的通知写入唯一的相关 ID。
    def test_interrupt_and_terminate_notify_and_release_writer_lock(self):
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=sig):
                self.start_inbox(args=(sig.name,))
                self.child.send_signal(sig)
                code = self.child.wait(timeout=7)
                # RFC-ASSERT §5.3-02, §5.3-03, §5.4-03
                self.assertEqual(code, 128 + sig)
                notices = [notification(f) for f in inbox_files(self.notify)]
                # RFC-ASSERT §4.3-13, §3.1-22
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
        status = self.until("WIFSTOPPED", self.stopped_status)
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
    # RFC §1.4-12 — SIGUSR1 的压缩入口仍在同一个 WAL 追加 checkpoint。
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
        # RFC-ASSERT §5.1-03, §1.4-12
        self.assertIn("checkpoint", [row["type"] for row in self.records(self.wal)])

    # RFC §5.3-06 — 在 idle 发送 SIGUSR2，只读该子进程报告的快照，核实路径、私有权限、消息历史与 IR 首行。
    def test_usr2_snapshot_is_private_parseable_and_announced_on_stderr(self):
        self.start_inbox()
        snapshot = self.take_snapshot()
        frames = self.records(snapshot)
        # RFC-ASSERT §5.3-06
        self.assertEqual((stat.S_IMODE(snapshot.stat().st_mode), frames[0]["type"], frames[0]["ir_version"],
                          [(r["role"], r["text"]) for r in frames[1:] if r["role"] in ("user", "assistant")]),
                         (0o600, "header", 1, [("user", "first-input"), ("assistant", "answer")]))

    # RFC §5.3-12 — 同一常驻进程在普通收件与压缩前后分别发布快照。比较活动 IR、既有快照、WAL 和 Provider 记录。
    # RFC §5.3-13 — SIGUSR2 读取状态后仍可用 SIGUSR1 请求压缩。下一次普通推理及其后快照采用新 checkpoint。
    def test_usr2_snapshots_follow_live_history_across_usr1_compaction(self):
        self.script({"shell": "/bin/sh"})
        replies = ["initial answer", "second answer", "independent summary", "later answer"]
        (self.root / "responses.json").write_text(json.dumps([
            [{"type": "text_delta", "text": reply}, {"type": "done", "finish_reason": "stop"}]
            for reply in replies
        ]))
        self.start_inbox()
        snapshots = []
        saved = []
        unchanged = []

        def capture():
            before = (self.wal.read_bytes(), self.calls.read_bytes())
            snapshot = self.take_snapshot(previous=len(snapshots))
            snapshots.append(snapshot)
            saved.append(snapshot.read_bytes())
            unchanged.append((self.wal.read_bytes(), self.calls.read_bytes()) == before)
            return {role: [r["text"] for r in self.records(snapshot) if r.get("role") == role]
                    for role in ("user", "assistant")}

        first = capture()
        self.send("second-input")
        self.wait_for_idle(2)
        second = capture()
        self.child.send_signal(signal.SIGUSR1)
        self.send("after-compaction")
        self.wait_for_idle(3)
        third = capture()

        # RFC-ASSERT §5.3-12
        self.assertEqual((first, second["assistant"], second["user"][:1], len(second["user"]),
                          len(set(snapshots)), [snapshot.read_bytes() for snapshot in snapshots], unchanged),
                         ({"user": ["first-input"], "assistant": ["initial answer"]},
                          ["initial answer", "second answer"], ["first-input"], 2, 3, saved, [True] * 3))
        # RFC-ASSERT §5.3-12
        self.assertIn("second-input", second["user"][1])
        calls = self.records(self.calls)
        # RFC-ASSERT §5.3-13
        self.assertEqual(([[t["name"] for t in c["ir"][0]["tools"]] for c in calls],
                          sum(r["type"] == "checkpoint" for r in self.records(self.wal)),
                          third["assistant"], third["user"]),
                         ([["shell"], ["shell"], [], ["shell"]], 1, ["later answer"],
                          [r["text"] for r in calls[-1]["ir"] if r.get("role") == "user"]))
        # RFC-ASSERT §5.3-13
        self.assertIn("<checkpoint>\nindependent summary\n</checkpoint>", third["user"])

    # RFC §5.3-14 — Provider 读完请求后用 socket 暂停。此时发 SIGUSR2，正常结束的 Core 必须报告已发布的快照。
    def test_usr2_during_final_inference_publishes_a_snapshot_before_exit(self):
        # Use a short private path so the gate works within macOS sun_path limits.
        with tempfile.TemporaryDirectory(dir="/tmp") as directory, socket.socket(socket.AF_UNIX) as listener:
            gate = str(Path(directory) / "provider.sock")
            listener.bind(gate)
            listener.listen()
            listener.settimeout(6)
            (self.root / "first").write_text(f"""#!{sys.executable}
import json, socket, sys
for line in sys.stdin.buffer:
    json.loads(line)
with socket.socket(socket.AF_UNIX) as gate:
    gate.connect({gate!r})
    if gate.recv(1) != b"+":
        sys.exit(1)
print(json.dumps({{"type": "text_delta", "text": "released answer"}}))
print(json.dumps({{"type": "done", "finish_reason": "stop"}}))
""")
            argv = [self.binary, "-q", "-c", self.wal, self.agent, "--", "snapshot input"]
            with subprocess.Popen(argv, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                try:
                    conn, _ = listener.accept()
                    with conn:
                        child.send_signal(signal.SIGUSR2)
                        conn.sendall(b"+")
                    stdout, stderr = child.communicate(timeout=6)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.communicate()

        paths = snapshot_paths(child.pid, stderr)
        for path in paths:
            self.addCleanup(path.unlink, missing_ok=True)
        # The user message exists both before and after the final Provider response.
        published = [(stat.S_IMODE(path.stat().st_mode),
                      [row["text"] for row in self.records(path) if row.get("role") == "user"])
                     for path in paths if path.is_file()]
        # RFC-ASSERT §5.3-14
        self.assertEqual((child.returncode, stdout, len(paths), published),
                         (0, b"released answer", 1, [(0o600, ["snapshot input"])]), stderr)

    # RFC §4.3-14 — 正常完成、运行时锁冲突、外部钩子 75、等锁超时均投递恰好一封携带状态的通知。
    # RFC §4.3-15 — 锁冲突、超时及钩子中止均须将非空错误摘要交给外部收件人。
    # RFC §5.4-04 — 正常完成返回 EX_OK；通知中包含本轮短答的摘要。
    # RFC §5.4-05 — pre-tool 钩子请求外部介入时，整个进程和对外通知都返回 75。
    # RFC §3.1-22 — CLI --notify 路径收到真实成功、失败、门禁、超时的独立退出通知。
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
                # RFC-ASSERT §4.3-14, §3.1-22
                self.assertEqual((r.returncode, len(notices)), (want, 1), r.stderr)
                h, body = notification(notices[0])
                notices[0].unlink()
                # RFC-ASSERT §4.3-14, §3.1-22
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

    # RFC §4.3-63 — 同一常驻运行上一轮成功、下一轮失败时，退出通知须使用末轮错误摘要；退出码和关联 ID 一并验证。
    def test_failure_notification_describes_the_current_cycle_instead_of_the_last_success(self):
        previous_answer = "PREVIOUS_SUCCESSFUL_OUTPUT"
        failure = "CURRENT_PROVIDER_REJECTION"
        responses = [text_frames(previous_answer),
                     [{"type": "error", "code": "fixture_rejection", "message": failure, "retryable": False}]]
        (self.root / "responses.json").write_text(json.dumps(responses))
        self.start_inbox(args=("successful first input",), options=("--no-compact",))
        self.send("trigger second input failure")
        status = self.child.wait(timeout=7)
        notice, = inbox_files(self.notify)
        headers, body = notification(notice)
        # RFC-ASSERT §4.3-63
        self.assertEqual((status, headers["Anix-Exit-Code"], headers["Anix-In-Reply-To"],
                          failure.encode() in self.stderr.read_bytes()), (1, "1", "lifecycle", True))
        # RFC-ASSERT §4.3-63
        self.assertTrue(body.strip() and body.strip() != previous_answer.encode(), body)

    def plan_leases(self, commands, final_replies):
        self.script({"shell": "/bin/sh"})
        tool = {"type": "tool_call", "name": "shell", "id": "lease", "arguments": {"cmd": commands}}
        responses = [[tool, {"type": "done", "finish_reason": "tool_calls"}]]
        for text in final_replies:
            responses.append([{"type": "text_delta", "text": text}, {"type": "done", "finish_reason": "stop"}])
        (self.root / "responses.json").write_text(json.dumps(responses))

    # RFC §6.2-03 — 同一个外部工具提交两个 hold 帧并显式 release 其中一个，Trace 可逐个核对 ID。
    # RFC §4.3-44 — 活跃租约跨过空闲期限；收到关联邮件解除剩余租约后才能退出。
    # RFC §4.3-45 — 从真实工具控制管道登记两个租约并释放指定 ID，核对 Trace 中的登记及释放。
    # RFC §4.3-39 — 有活跃租约时跨过实际一秒的空闲期限，匹配邮件解除租约后才退出 0。
    # RFC §4.3-16 — 无关的 In-Reply-To 不得释放剩余租约；匹配的回信释放它，随后允许 idle 正常退出。
    # RFC §8.4-02 — 每次进入 idle 的 Trace active_holds 必须反映当时剩余租约数。
    # RFC §6.2-13 — 实际工具发送 hold 和 release，Core 根据每条帧的 ID 独立管理租约。
    def test_explicit_and_correlated_releases_only_remove_the_matching_lease(self):
        controls = [{"op": "hold", "id": "A", "deadline_sec": 30}, {"op": "hold", "id": "B", "deadline_sec": 30},
                    {"op": "release", "id": "B"}]
        lines = "\n".join(map(json.dumps, controls))
        self.plan_leases("cat > \"$ANIX_CTL\" <<'FRAMES'\n" + lines + "\nFRAMES", ["initial", "foreign", "matched"])
        self.start_inbox(idle=1)
        with self.assertRaises(subprocess.TimeoutExpired):
            self.child.wait(timeout=1.25)
        for count, name in enumerate(("unrelated", "A"), 2):
            r = subprocess.run([self.binary, "send", self.inbox, "--in-reply-to", name, "message-" + name],
                               cwd=self.root, env=self.env, capture_output=True, stdin=subprocess.DEVNULL, timeout=5)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.wait_for_idle(count)
        rc = self.child.wait(timeout=6)
        events = self.events()
        # RFC-ASSERT §6.2-03, §6.2-13, §4.3-45
        self.assertEqual([e["id"] for e in events if e["type"] == "hold_started"], ["A", "B"])
        # RFC-ASSERT §4.3-16, §4.3-39, §4.3-45
        self.assertEqual(([e["id"] for e in events if e["type"] == "hold_released"], rc), (["B", "A"], 0))
        # RFC-ASSERT §8.4-02, §4.3-44
        self.assertEqual([e["active_holds"] for e in events if e["type"] == "idle"], [1, 1, 0])

    # RFC §4.3-17 — 租约期限长于 idle-timeout 时仍须等到期，随后合成一次 runtime_update 并最终正常退出。
    # RFC §6.2-04 — 外部 shell 登记的过期 ID 和标签可在下一轮模型实际收到的 runtime_update 中找到。
    def test_lease_deadline_outlives_idle_timeout_and_wakes_model_once(self):
        hold = json.dumps({"op": "hold", "id": "deadline-test", "deadline_sec": 3, "label": "slow worker"})
        self.plan_leases("printf '%s\\n' '" + hold + "' > \"$ANIX_CTL\"", ["waiting", "handled"])
        self.start_inbox(idle=1)
        rc = self.child.wait(timeout=8)
        calls = self.records(self.calls)
        events = self.events()
        # RFC-ASSERT §4.3-17
        self.assertEqual((rc, len(calls), [e["id"] for e in events if e["type"] == "hold_expired"],
                          [e["active_holds"] for e in events if e["type"] == "idle"]),
                         (0, 3, ["deadline-test"], [1, 0]))
        updates = [r["text"] for r in calls[-1]["ir"] if "<runtime_update>Hold expired:" in r.get("text", "")]
        # RFC-ASSERT §6.2-04
        self.assertEqual((len(updates), all(s in updates[0] for s in ("deadline-test", "slow worker", "</runtime_update>"))
                          if updates else False), (1, True))

    # RFC §4.3-49 — 首先登记长租约，再登记短租约。短租约先到期，在下一次实际推理中注入且只追加一次唤醒消息。
    # RFC §4.3-50 — 短租约到期后，长租约仍阻止空闲退出；只在收到长租约的匹配回信后才允许退出。
    # RFC §6.2-15 — 已过期租约的迟到回信仍是普通邮件，不得重新释放旧租约或释放另一个租约。
    # RFC §8.4-23 — 对照到期、迟到回信和匹配回信后的 idle 租约数，核验 expire 和 release 各自的 ID。
    def test_staggered_hold_expiry_and_late_reply_preserve_the_other_lease(self):
        controls = [
            {"op": "hold", "id": "slow-lease", "deadline_sec": 30, "label": "worker still running"},
            {"op": "hold", "id": "fast-lease", "deadline_sec": 3, "label": "worker expired"},
        ]
        frames = "\n".join(map(json.dumps, controls))
        self.plan_leases('cat > "$ANIX_CTL" <<\'FRAMES\'\n' + frames + "\nFRAMES",
                         ["initial reply", "expiration reaction", "late delivery reaction", "matched reaction"])
        self.start_inbox(idle=1)
        self.wait_for_idle(2)
        # Start this wait after the expiry-triggered inference completes, while the other hold is active.
        with self.assertRaises(subprocess.TimeoutExpired):
            self.child.wait(timeout=1.25)
        for count, name, lease in ((3, "late", "fast-lease"), (4, "matched", "slow-lease")):
            publish(self.inbox, name, {"Anix-Message-Id": name, "Anix-In-Reply-To": lease},
                    f"{name} completion payload".encode())
            self.wait_for_idle(count)
        status = self.child.wait(timeout=6)

        calls = self.records(self.calls)
        events = self.events()
        idle_counts = [e["active_holds"] for e in events if e["type"] == "idle"]
        transitions = [(e["type"], e["id"]) for e in events
                       if e["type"] in {"hold_started", "hold_expired", "hold_released"}]
        updates = [[row["text"] for row in request["ir"]
                    if row.get("text", "").startswith("<runtime_update>Hold expired:")]
                   for request in calls]
        # RFC-ASSERT §4.3-49
        self.assertEqual([len(rows) for rows in updates], [0, 0, 1, 1, 1])
        expired, = updates[2]
        # RFC-ASSERT §4.3-49
        self.assertEqual(("fast-lease" in expired, "worker expired" in expired, "slow-lease" in expired,
                          updates[2:] == [updates[2]] * 3), (True, True, False, True))
        # RFC-ASSERT §4.3-50, §8.4-23
        self.assertEqual((idle_counts, status, transitions),
                         ([2, 1, 1, 0], 0, [("hold_started", "slow-lease"), ("hold_started", "fast-lease"),
                                             ("hold_expired", "fast-lease"), ("hold_released", "slow-lease")]))
        followups = [[row["text"] for row in request["ir"] if row.get("role") == "user"][-1]
                     for request in calls[3:]]
        # RFC-ASSERT §6.2-15
        self.assertEqual((["late completion payload" in followups[0], "matched completion payload" in followups[1]],
                          sorted(entry.name for entry in (self.inbox / "done").iterdir())),
                         ([True, True], ["late", "matched"]))

    # RFC §4.3-51 — Provider 正在处理另一封信时让租约到期。到期后才投递匹配回信，唤醒消息仍须被推理消费。
    # RFC §6.2-16 — 用独立 socket 阻挡第三次推理，区分按时释放与过期后仍排在 new 队列的回信。
    def test_reply_arriving_after_deadline_cannot_cancel_expiry_during_inference(self):
        seconds = 3
        frame = json.dumps({"op": "hold", "id": "overdue-worker", "deadline_sec": seconds})
        self.plan_leases("printf '%s\\n' '" + frame + "' > \"$ANIX_CTL\"",
                         ["initial handoff", "finish busy cycle", "reaction one", "reaction two"])
        with tempfile.TemporaryDirectory(dir="/tmp") as directory, socket.socket(socket.AF_UNIX) as barrier:
            address = str(Path(directory) / "paused-provider")
            barrier.bind(address)
            barrier.listen()
            barrier.settimeout(6)
            driver = self.root / "first"
            shebang, _, fixture = driver.read_text().partition("\n")
            driver.write_text(shebang + "\n" + f"""from pathlib import Path
import socket
calls = Path("provider.jsonl")
if calls.exists() and len(calls.read_bytes().splitlines()) == 2:
    with socket.socket(socket.AF_UNIX) as gate:
        gate.settimeout(8)
        gate.connect({address!r})
        if gate.recv(1) != b"+":
            raise SystemExit(1)
""" + fixture)
            self.start_inbox(idle=1)
            # Registration precedes the first idle event, so this is an upper bound on the deadline.
            deadline = time.monotonic() + seconds + 0.2
            publish(self.inbox, "busy", {"Anix-Message-Id": "busy-cycle"}, b"unrelated busy cycle")
            connection, _ = barrier.accept()
            with connection:
                active = [event for event in self.events() if event["type"] == "cycle_start"][-1]
                self.assertEqual(active.get("message_ids"), ["busy-cycle"])
                time.sleep(max(0, deadline - time.monotonic()))
                publish(self.inbox, "overdue", {"Anix-Message-Id": "late-worker-result",
                                               "Anix-In-Reply-To": "overdue-worker"}, b"late result arrived")
                connection.sendall(b"+")
            status = self.child.wait(timeout=9)

        events = self.events()
        requests = [request["ir"] for request in self.records(self.calls)]
        expiry = [event["id"] for event in events if event["type"] == "hold_expired"]
        interpreted = any(row.get("role") == "system"
                          and "<runtime_update>Hold expired: id=overdue-worker" in row.get("text", "")
                          for request in requests[3:] for row in request)
        delivered = any(row.get("role") == "user" and "late result arrived" in row.get("text", "")
                        for request in requests[3:] for row in request)
        # RFC-ASSERT §4.3-51, §6.2-16
        self.assertEqual((status, expiry, interpreted, delivered), (0, ["overdue-worker"], True, True),
                         [e for e in events if e["type"] in ("hold_expired", "hold_released")])

    # RFC §4.3-20 — idle 后让两封预置邮件在同一目录切换中出现，不再向被监听的旧目录写入任何文件。
    # RFC §4.3-21 — 接收端须在默认 60 秒安全扫描窗口内发现这批邮件；额外保留调度裕量，两个文件只触发一轮。
    def test_quiet_inbox_rescans_after_the_watched_directory_is_replaced(self):
        self.start_inbox()
        incoming = self.root / "prepared-new"
        incoming.mkdir(mode=0o700)
        for name in ("late-b", "late-a"):
            (incoming / name).write_text(name + "-body")
        # A watch tied to the old inode cannot observe writes to its replacement. Prepopulate
        # both entries before publishing the replacement so no later per-message event is required.
        self.child.send_signal(signal.SIGSTOP)
        self.until("WIFSTOPPED before replacing directory", self.stopped_status)
        (self.inbox / "new").rename(self.root / "original-new")
        incoming.rename(self.inbox / "new")
        self.child.send_signal(signal.SIGCONT)
        self.until("default safety scan and batch commit", lambda: (self.inbox / "done/late-b").exists()
                   and sum(e["type"] == "idle" for e in self.events()) >= 2, timeout=76)
        calls = self.records(self.calls)
        messages = [m["text"] for m in calls[-1]["ir"] if m.get("role") == "user"]
        # RFC-ASSERT §4.3-20
        self.assertEqual((len(calls), messages[-1].count("late-a-body"), messages[-1].count("late-b-body"),
                          messages[-1].index("late-a-body") < messages[-1].index("late-b-body")),
                         (2, 1, 1, True))
        # RFC-ASSERT §4.3-21
        self.assertEqual(sorted(f.name for f in (self.inbox / "done").iterdir()), ["late-a", "late-b"])

    # RFC §4.3-23 — 用公共 anix send --control 写入真实 Maildir。无正文的控制输入只运行摘要器，随后一封普通信才推理。
    # RFC §5.1-09 — 压缩必须先重建被冻结的系统前缀，再在 checkpoint 与后续模型请求中采用新内容。
    def test_maildir_compact_command_refreshes_context_before_later_input(self):
        self.script({"shell": "/bin/sh"})
        # Change the hook's input after the first run to prove that compact
        # reruns it, rather than just reusing the original frozen context.
        stage = self.root / "hooks/pre-context.d"
        stage.mkdir(parents=True)
        (stage / "00-posix-runtime").touch()
        marker = self.root / "hook-marker"
        marker.write_text("before-checkpoint")
        hook = stage / "10-marker"
        hook.write_text(f"""#!{sys.executable}
import json
from pathlib import Path
import sys
for line in sys.stdin:
    record = json.loads(line)
    if record.get("role") == "system":
        record["text"] += " " + Path({str(marker)!r}).read_text()
    print(json.dumps(record))
""")
        hook.chmod(0o700)
        self.start_inbox()
        marker.write_text("after-checkpoint")
        result = subprocess.run([self.binary, "send", self.inbox, "--control", "compact"],
                                cwd=self.root, env=self.env, input=b"", capture_output=True, timeout=6)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.wait_for_idle(2)
        self.send("ordinary mail")
        self.wait_for_idle(3)
        calls = self.records(self.calls)
        # RFC-ASSERT §4.3-23
        self.assertEqual([[tool["name"] for tool in call["ir"][0]["tools"]] for call in calls],
                         [["shell"], [], ["shell"]])
        systems = [[r["text"] for r in calls[i]["ir"] if r.get("role") == "system"] for i in (0, 2)]
        rows = self.records(self.wal)
        # RFC-ASSERT §5.1-09
        self.assertEqual(([["before-checkpoint" in " ".join(system), "after-checkpoint" in " ".join(system)]
                           for system in systems], sum(r["type"] == "checkpoint" for r in rows)),
                         ([[True, False], [False, True]], 1))

    def run_initial_msh_publisher(self):
        self.script({"shell": shlex.quote(str(Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "msh"))})
        peer = Path(__file__).resolve().parents[1] / "fixtures/initial_maildir_publisher.py"
        cmd = shlex.join([sys.executable, str(peer)])
        replies = [tool_frames(cmd, "direct-publish"), text_frames("initial complete"), text_frames("mail complete")]
        (self.root / "responses.json").write_text(json.dumps(replies))
        return self.invoke("-q", "-c", self.wal, "--inbox", "inbox", "--idle-timeout", "1",
                           "--inbox-debounce-ms", "0", args=("initial",))

    # RFC §3.4-32 — #21 的初始工具经真实 msh 取得绝对 ANIX_INBOX。预建四目录后，独立投递方可直接写 tmp、fsync、关闭并改名到 new。
    # RFC §4.3-83 — 初始工具发出的纯文本只在初始循环提交后送入下一轮。用原文件名关联 Provider 输入、WAL 及 done 中的原始字节。
    def test_initial_msh_tool_publishes_directly_to_an_existing_maildir(self):
        inbox = make_maildir(self.root / "inbox")
        proc = self.run_initial_msh_publisher()
        calls = self.records(self.calls)
        receipt, = [row for row in calls[1]["ir"] if row.get("role") == "tool"]
        # RFC-ASSERT §3.4-32
        self.assertEqual(((self.root / "peer-inbox").read_text(), receipt["tool_call_id"],
                          "exit=0" in receipt["text"].splitlines()[0]), (str(inbox), "direct-publish", True), receipt)
        turns = [[single_mail_body(row["text"]) for row in call["ir"] if row.get("role") == "user"] for call in calls]
        # RFC-ASSERT §4.3-83
        self.assertEqual((proc.returncode, proc.stdout, turns),
                         (0, b"initial completemail complete", [["initial"], ["initial"], ["initial", "queued from tool"]]),
                         proc.stderr)
        # RFC-ASSERT §4.3-83
        self.assertEqual(([i for row in self.records(self.wal) for i in row.get("message_ids", [])],
                          [p.name for p in (inbox / "done").iterdir()], (inbox / "done/100-20-1").read_bytes()),
                         (["100-20-1"], ["100-20-1"], b"queued from tool"))

    # RFC §3.4-32 — 全新队列也核对初始工具收到的绝对路径，排除误投其他目录造成的未就绪现象。
    # RFC §4.3-84 — 初次启动不预建目录。工具直接尝试原子发布；成功的文件必须消费一次，因目录不存在而未发布的文件不能进入 WAL 或 done。
    # RFC §4.3-85 — 初始请求完成并正常空闲退出后，四个私有子目录必须已经就绪。首轮工具启动时是否已就绪仍由 #21 跟踪。
    def test_fresh_maildir_archive_and_history_agree_with_the_first_tools_publication(self):
        inbox = self.root / "inbox"
        self.assertFalse(inbox.exists())
        proc = self.run_initial_msh_publisher()
        # RFC-ASSERT §3.4-32
        self.assertEqual((self.root / "peer-inbox").read_text(), str(inbox))
        outcome = (self.root / "publish-result").read_text()
        calls = self.records(self.calls)
        tool, = [row for row in calls[1]["ir"] if row.get("role") == "tool"]
        self.assertIn(outcome, ("published", "missing directory"))
        if outcome == "published":
            expected_status, expected_output = "[t3] exit=0", b"initial completemail complete"
            expected_ids, extra_users = ["100-20-1"], [["initial", "queued from tool"]]
        else:
            expected_status, expected_output = "[t3] exit=1", b"initial complete"
            expected_ids, extra_users = [], []
        print(f"initial direct publisher on a fresh Maildir: {outcome}", flush=True)
        # RFC-ASSERT §4.3-84
        self.assertEqual((proc.returncode, proc.stdout, tool["text"].splitlines()[0],
                          [p.name for p in (inbox / "done").iterdir()],
                          [i for row in self.records(self.wal) for i in row.get("message_ids", [])]),
                         (0, expected_output, expected_status, expected_ids, expected_ids), proc.stderr)
        users = [[single_mail_body(row["text"]) for row in call["ir"] if row.get("role") == "user"] for call in calls]
        # RFC-ASSERT §4.3-84
        self.assertEqual(users, [["initial"], ["initial"]] + extra_users)
        modes = {name: (inbox / name).stat().st_mode for name in ("tmp", "new", "cur", "done")}
        # RFC-ASSERT §4.3-85
        self.assertEqual({name: (stat.S_ISDIR(mode), stat.S_IMODE(mode)) for name, mode in modes.items()},
                         dict.fromkeys(("tmp", "new", "cur", "done"), (True, 0o700)))

    # RFC §3.4-19 — 已设置错误的父 ANIX_INBOX，工具仍收到实际 --inbox 的绝对路径并能用它回投。
    # RFC §4.3-46 — 独立工具用公共 anix send 回投，常驻 Core 从同一 Maildir 读取该消息。
    # RFC §4.4-03 — 首次请求的冻结契约声明 ANIX_INBOX。同一个 system 原样写入 WAL，工具回投后仍原样复用。
    def test_tool_receives_absolute_maildir_path_and_sends_back_through_public_cli(self):
        self.env["ANIX_INBOX"] = str(self.root / "not-the-inbox")
        self.script({"shell": "/bin/sh"})
        command = 'printf "%s" "$ANIX_INBOX" > child-inbox; exec ' + shlex.quote(self.binary)
        command += ' send "$ANIX_INBOX" "from the shell peer"'
        frames = [
            [{"type": "tool_call", "name": "shell", "id": "send-back", "arguments": {"cmd": command}},
             {"type": "done", "finish_reason": "tool_calls"}],
            [{"type": "text_delta", "text": "accepted"}, {"type": "done", "finish_reason": "stop"}],
            [{"type": "text_delta", "text": "later"}, {"type": "done", "finish_reason": "stop"}],
        ]
        (self.root / "responses.json").write_text(json.dumps(frames))
        self.start_inbox()
        def delivered_input():
            # An inbox message can be picked up at a tool boundary or in a new
            # cycle. In either case only inspect fully written requests.
            requests = [json.loads(line)["ir"] for line in self.calls.read_bytes().split(b"\n")[:-1]]
            for ir in requests:
                users = [row["text"] for row in ir if row.get("role") == "user"]
                if any("from the shell peer" in user for user in users):
                    return requests[0], ir, users

        initial, following, users = self.until("child's message in a Provider request", delivered_input)
        count = sum(user.splitlines().count("from the shell peer") for user in users)
        # RFC-ASSERT §3.4-19, §4.3-46
        self.assertEqual(((self.root / "child-inbox").read_text(), count, (self.root / "not-the-inbox").exists()),
                         (str(self.inbox), 1, False))
        frozen, = [row["text"] for row in initial if row.get("role") == "system"]
        replayed = [row["text"] for row in following if row.get("role") == "system"]
        with self.wal.open("rb") as stream:
            stream.readline()
            persisted = json.loads(stream.readline())
        # RFC-ASSERT §4.4-03
        self.assertEqual(("$ANIX_INBOX" in frozen.partition("<posix_runtime>")[2].partition("</posix_runtime>")[0],
                          replayed, (persisted["id"], persisted["parent_id"], persisted.get("role"), persisted["text"])),
                         (True, [frozen], (2, 1, "system", frozen)))

    # RFC §4.3-26 — 第一封唤醒已空闲的收件人，另外两封在去抖窗口内独立发布；三个 ID 合成一个 ASCII 有序批次。
    # RFC §3.1-21 — CLI --inbox-debounce-ms 合并不同时间实际到达的信，按文件名排序。
    def test_debounce_collects_later_arrivals_into_one_sorted_cycle(self):
        self.start_inbox(debounce=1800, args=())
        publish(self.inbox, "z-first-arrival", {"Anix-Message-Id": "Z"}, b"last by filename")
        time.sleep(0.15)
        publish(self.inbox, "A-next-arrival", {"Anix-Message-Id": "A"}, b"first by filename")
        publish(self.inbox, "b-final-arrival", {"Anix-Message-Id": "B"}, b"second by filename")
        self.wait_for_idle(2)
        calls = self.records(self.calls)
        rows = self.records(self.wal)
        users = [r for r in rows if r.get("role") == "user"]
        sent = [r["text"] for c in calls for r in c["ir"] if r.get("role") == "user"]
        expected = ["first by filename", "second by filename", "last by filename"]
        body_order = [line for line in "\n".join(sent).splitlines() if line in expected]
        # RFC-ASSERT §4.3-26, §3.1-21
        self.assertEqual((len(calls), len(sent), [r["message_ids"] for r in users], body_order,
                          sorted(p.name for p in (self.inbox / "done").iterdir())),
                         (1, 1, [["A", "B", "Z"]], expected, ["A-next-arrival", "b-final-arrival", "z-first-arrival"]))

    # RFC §6.2-08 — 超长 Unicode 工具命令仍登记一个可匹配租约，后续回信释放同一个 ID。
    # RFC §4.3-27 — 完成信按 Anix-In-Reply-To 精确关联并只触发一次后续推理。
    # RFC §R3-07 — 实际 msh 以 timeout_sec=0 交接后台，验证长命令尾部真正执行、真实退出文件及完整日志。
    # RFC §R3-09 — 实际后台 reaper 通过同一 Maildir 完成请求，回信关联已登记的租约并让父 Agent 续跑。
    # RFC §R3-13 — 原始日志逐字保留 OSC 标题与覆盖式 CR，完成信、当前推理、已提交 WAL 和重启后的历史只包含最终可见行。
    def test_msh_background_reaper_finishes_long_command_and_wakes_parent_once(self):
        msh = Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "msh"
        self.script({"shell": shlex.quote(str(msh))})
        jobs = self.root / "private-jobs"
        self.env["MSH_JOBS_DIR"] = str(jobs)
        self.env["MSH_HOLD_DEADLINE_SEC"] = "20"
        raw = b"\x1b]0;fixture terminal title\x07old progress\rcomplete long command\n"
        (self.root / "worker-output").write_bytes(raw)
        worker = self.root / "worker.py"
        worker.write_text("""from pathlib import Path
import sys
import time

Path("worker-ready").touch()
deadline = time.monotonic() + 12
while not Path("worker-go").exists() and time.monotonic() < deadline:
    time.sleep(0.025)
sys.stdout.buffer.write(Path("worker-output").read_bytes())
raise SystemExit(23)
""")
        long_command = "# " + "命" * 12000 + "\n" + shlex.join([sys.executable, str(worker)])
        tool = {"type": "tool_call", "id": "long-msh", "name": "shell",
                "arguments": {"cmd": long_command, "timeout_sec": 0, "kill_on_timeout": False}}
        frames = [[tool, {"type": "done", "finish_reason": "tool_calls"}]]
        frames.extend([[{"type": "text_delta", "text": reply}, {"type": "done", "finish_reason": "stop"}]
                       for reply in ("handed off", "completion processed")])
        (self.root / "responses.json").write_text(json.dumps(frames))
        go = self.root / "worker-go"
        try:
            self.start_inbox(idle=2)
            self.until("the long command reached its suffix", (self.root / "worker-ready").is_file)
            initial, = [e for e in self.events() if e["type"] == "hold_started"]
            self.assertEqual(list((self.inbox / "done").iterdir()), [])
        finally:
            go.touch()
        self.wait_for_idle(2)
        self.assertEqual(self.child.wait(timeout=6), 0, self.stderr.read_bytes())
        job_id = initial["id"]
        released = [e["id"] for e in self.events() if e["type"] == "hold_released"]
        # RFC-ASSERT §6.2-08
        self.assertEqual((released, [e["active_holds"] for e in self.events() if e["type"] == "idle"]),
                         ([job_id], [1, 0]))
        completion, = (self.inbox / "done").iterdir()
        headers, body = notification(completion)
        calls = self.records(self.calls)
        messages = [row["text"] for row in calls[-1]["ir"] if row.get("role") == "user"]
        # RFC-ASSERT §4.3-27, §R3-09
        self.assertEqual((headers.get("Anix-In-Reply-To"), len(calls),
                          sum("complete long command" in text for text in messages)), (job_id, 3, 1))
        log = jobs / f"{job_id}.log"
        status = jobs / f"{job_id}.exit"
        # RFC-ASSERT §R3-07
        self.assertEqual((headers.get("Anix-From"), headers.get("Anix-Exit-Code"), str(log).encode() in body,
                          status.read_text().strip(), log.read_bytes()),
                         ("msh", "23", True, "23", raw))

        # Read the WAL as records so that JSON escaping cannot hide terminal bytes.
        persisted = [row["text"] for row in self.records(self.wal) if "text" in row]
        (self.root / "responses.json").unlink()
        self.success("-q", "-c", self.wal, args=("read history",))
        replay, = self.records(self.calls)
        current = [row["text"] for row in calls[-1]["ir"] if "text" in row]
        resumed = [row["text"] for row in replay["ir"] if "text" in row]
        for stage, texts in (("mail", [body.decode()]), ("provider", current), ("wal", persisted), ("replay", resumed)):
            with self.subTest(stage=stage):
                text = "\n".join(texts)
                leaked = [s for s in ("fixture terminal title", "old progress", "\x1b", "\x07", "\r") if s in text]
                # RFC-ASSERT §R3-13
                self.assertEqual((leaked, text.count("complete long command")), ([], 1))
