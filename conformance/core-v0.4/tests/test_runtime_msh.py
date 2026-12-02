"""Observe the reference msh through actual tool calls and their returned Canonical IR."""
import fcntl
import json
import os
from pathlib import Path
import re
import shlex
import stat
import subprocess
import sys
import time

from offline_app import OfflineApp


class RuntimeMsh(OfflineApp):
    def tool(self, command, **options):
        binary = Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "msh"
        self.script({"shell": shlex.quote(str(binary))})
        call = {"type": "tool_call", "id": "msh-check", "name": "shell", "arguments": {"cmd": command, **options}}
        frames = [[call, {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "model completed"}, {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(frames))
        output = self.success("-q")
        reply, = [row for row in self.records(self.calls)[-1]["ir"] if row.get("role") == "tool"]
        return output.stdout, reply

    def artifact(self, text, suffix):
        matches = set(re.findall(r"/tmp/msh_[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\." + suffix, text))
        if not matches:
            return None
        path, = [Path(name) for name in matches]
        self.assertEqual(path.stat().st_uid, os.geteuid())
        self.addCleanup(path.unlink, missing_ok=True)
        return path

    # RFC §6.1-04 — 实际 msh 中的普通退出码及 stdout/stderr 原文一起返回模型，顺序保留。
    # RFC §R3-01 — 在真正执行的 shell 后代检查独立 session、进程组和六个非交互设置，而非读取 wrapper 配置。
    def test_msh_session_environment_and_merged_output_reach_the_model(self):
        expected = {"NONINTERACTIVE": "1", "DEBIAN_FRONTEND": "noninteractive", "PAGER": "cat",
                    "GIT_TERMINAL_PROMPT": "0", "TERM": "dumb", "NO_COLOR": "1"}
        self.env.update({key: "parent-value" for key in expected})
        work = self.root / "observed"
        script = self.root / "observe.py"
        script.write_text(f"""import json, os
from pathlib import Path
Path({str(work)!r}).write_text(json.dumps({{
    "env": {{key: os.environ.get(key) for key in {tuple(expected)!r}}},
    "kept": os.environ["MSH_FIXTURE_MARKER"],
    "session": os.getsid(0), "group": os.getpgrp(), "parent_session": {os.getsid(0)},
}}))
os.write(1, b"stdout marker\\n")
os.write(2, b"stderr marker\\n")
raise SystemExit(17)
""")
        self.env["MSH_FIXTURE_MARKER"] = "preserved"
        command = shlex.join([sys.executable, str(script)])
        stdout, row = self.tool(command)
        observed = json.loads(work.read_text())
        # RFC-ASSERT §R3-01
        self.assertEqual((observed["env"], observed["kept"], observed["session"] == observed["group"],
                          observed["session"] != observed["parent_session"]), (expected, "preserved", True, True))
        # RFC-ASSERT §6.1-04
        self.assertEqual((stdout, row["text"].splitlines()),
                         (b"model completed", [f'[t{row["turn_id"]}] exit=17', "stdout marker", "stderr marker"]))

    # RFC §6.1-04 — 真实工具返回非零退出码，折返内容为摘要而非含 NUL 的原始字节。
    # RFC §R3-02 — 用 PNG magic 和紧随其后的 NUL 触发抑制，路径上的 0600 文件与输入逐字节一致。
    def test_nul_output_is_preserved_only_in_a_private_binary_artifact(self):
        payload = b"\x89PNG\r\n\x1a\n\x00PRIVATE_BINARY_END\xff"
        (self.root / "payload").write_bytes(payload)
        _, row = self.tool("cat payload; exit 9")
        text = row["text"]
        saved = self.artifact(text, "bin")
        # RFC-ASSERT §6.1-04
        self.assertEqual((text.splitlines()[0], "PRIVATE_BINARY_END" in text, "\x00" in text),
                         (f'[t{row["turn_id"]}] exit=9', False, False))
        # RFC-ASSERT §R3-02
        self.assertEqual((saved is not None, f"{len(payload)}B" in text, "image/png" in text,
                          (saved.read_bytes(), stat.S_IMODE(saved.stat().st_mode)) if saved else None),
                         (True, True, True, (payload, 0o600)))

    # RFC §6.1-04 — 除工具协议的退出码锚点之外，模型只收到经过参考执行器处理的输出。
    # RFC §R3-03 — 首段全部是不可打印 C0 控制字节，虽为合法 UTF-8，仍应触发摘要与原始字节转存。
    def test_high_control_character_density_is_treated_as_binary_output(self):
        payload = b"\x01" * 1024
        (self.root / "payload").write_bytes(payload)
        _, row = self.tool("cat payload")
        text = row["text"]
        saved = self.artifact(text, "bin")
        # RFC-ASSERT §6.1-04
        self.assertEqual(text.split("\n", 1)[0], f'[t{row["turn_id"]}] exit=0')
        # RFC-ASSERT §R3-03
        self.assertEqual(("\x01" in text, saved.read_bytes() == payload if saved else False),
                         (False, True), f"model received {text.count(chr(1))} C0 control characters")

    # RFC §6.1-16 — Provider 直接发含中文的命令，用 printf | cat 传输原文，核对下一请求的工具内容和退出码。
    # RFC §R3-14 — 8 KiB 探测边界切进「雪」的 UTF-8 编码时仍是文本；超过默认折叠阈值后日志含原文首尾及中间段。
    def test_chinese_pipeline_preserves_model_text_and_full_folded_log(self):
        lines = [f"第{i:02}行 " + "文" * 52 for i in range(48)]
        prefix = "\n".join(lines) + "\n"
        # Byte offset 8191 holds the first byte of 雪, leaving its other bytes beyond the probe.
        large = prefix + "x" * (8191 - len(prefix.encode())) + "雪\n最后一行\n"
        self.assertEqual(large.encode()[8191:8194], "雪".encode())
        for payload, code, folded in (("管道中文\n完整输出\n", 0, False), ("末行带中文错误\n", 23, False),
                                      (large, 0, True)):
            with self.subTest(size=len(payload.encode()), exit_code=code):
                command = f"printf '%s' {shlex.quote(payload)} | (cat; exit {code})"
                _, reply = self.tool(command)
                header, body = reply["text"].split("\n", 1)
                # RFC-ASSERT §6.1-16
                self.assertEqual((reply["tool_call_id"], header), ("msh-check", f'[t{reply["turn_id"]}] exit={code}'))
                log = self.artifact(body, "log")
                if folded:
                    # RFC-ASSERT §R3-14
                    self.assertEqual((body.splitlines()[0], body.splitlines()[-1], log.read_bytes() if log else None),
                                     (lines[0], "最后一行", payload.encode()))
                else:
                    # RFC-ASSERT §R3-14
                    self.assertEqual((body, log), (payload, None))

    # RFC §6.1-04 — 模型读到清洗后的实际 stdout，以及工具状态锚点。
    # RFC §R3-04 — 去掉 OSC 标题与 ANSI 颜色，CR 进度只保留最后一帧，含 Unicode 的后续行完整。
    def test_ansi_cleanup_keeps_only_the_latest_progress_frame(self):
        raw = "\x1b]0;internal title\x07\x1b[31mfirst\x1b[0m\rhalf\rlast\n\x1b[32m保留\x1b[0m\n"
        (self.root / "payload").write_text(raw)
        _, row = self.tool("cat payload")
        # RFC-ASSERT §6.1-04, §R3-04
        self.assertEqual(row["text"].splitlines(), [f'[t{row["turn_id"]}] exit=0', "last", "保留"])

    # RFC §6.1-04 — 同一工具的大小阈值分支均保留实际退出码锚点。
    # RFC §R3-05 — 默认 200 行和 8192 字节的等值应完整交付，超出一行或一字节才折叠。独立验证两个环境覆盖。
    def test_msh_folds_only_above_default_and_configured_output_limits(self):
        for key, limits in [("lines", (200, 45)), ("bytes", (8192, 2500))]:
            for i, limit in enumerate(limits):
                for extra in (0, 1):
                    with self.subTest(key=key, limit=limit, extra=extra):
                        self.env.pop("MSH_MAX_LINES", None)
                        self.env.pop("MSH_MAX_BYTES", None)
                        if i:
                            self.env[f"MSH_MAX_{key.upper()}"] = str(limit)
                        count = limit + extra if key == "lines" else 50
                        lines = [f"行-{n:04d}" for n in range(count)]
                        if key == "bytes":
                            baseline = len(("\n".join(lines) + "\n").encode())
                            # Distribute bytes across every line to make a meaningful 20+20 preview.
                            padding, remainder = divmod(limit + extra - baseline, count)
                            lines = [line + "x" * (padding + (n < remainder)) for n, line in enumerate(lines)]
                        raw = "\n".join(lines) + "\n"
                        (self.root / "payload").write_text(raw)
                        _, row = self.tool("cat payload; exit 19")
                        header, body = row["text"].split("\n", 1)
                        path = self.artifact(body, "log")
                        # RFC-ASSERT §6.1-04
                        self.assertEqual(header, f'[t{row["turn_id"]}] exit=19')
                        if extra:
                            preview = body.strip().splitlines()
                            self.assertIsNotNone(path, body)
                            # RFC-ASSERT §R3-05
                            self.assertEqual((preview[:20], preview[-20:], path.read_text(), stat.S_IMODE(path.stat().st_mode)),
                                             (lines[:20], lines[-20:], raw, 0o600))
                        else:
                            # RFC-ASSERT §R3-05
                            self.assertEqual((body.splitlines(), path), (lines, None))

    # RFC §6.1-02 — 实际 msh 的 kill 超时在下一请求显示 124 锚点，并将 tool 消息标为 is_error。
    # RFC §R3-06 — 先走 MSH_* 回退，再用每次调用参数取代相反的回退配置。两个 worker 都收到 SIGTERM。
    def test_msh_timeout_and_signal_follow_per_call_options_and_environment_fallback(self):
        child = self.root / "wait-for-term.py"
        child.write_text("""from pathlib import Path
import signal
import sys
import time

def on_term(*_):
    Path("received-term").write_text("SIGTERM")
    sys.exit(0)

signal.signal(signal.SIGTERM, on_term)
print("worker ready", flush=True)
time.sleep(10)
""")
        for fallback, kill, options in [("1", "true", {}), ("6", "false", {"timeout_sec": 1, "kill_on_timeout": True})]:
            with self.subTest(fallback=fallback):
                marker = self.root / "received-term"
                marker.unlink(missing_ok=True)
                self.env.update(MSH_TIMEOUT_SEC=fallback, MSH_KILL_ON_TIMEOUT=kill)
                _, row = self.tool(shlex.join([sys.executable, str(child)]), **options)
                # RFC-ASSERT §6.1-02
                self.assertEqual((row["text"].splitlines()[0], row.get("is_error")),
                                 (f'[t{row["turn_id"]}] exit=124', True))
                # RFC-ASSERT §R3-06
                self.assertEqual(("timed out after 1s" in row["text"], "worker ready" in row["text"], marker.read_text()),
                                 (True, True, "SIGTERM"))

    # RFC §R3-10 — 只设置 MSH_TIMEOUT_SEC=0，默认 false 使工作进程交接后台并能在放行后完成。
    # RFC §R3-11 — 直接读真实 msh 写进匿名管道的 hold 帧，核对期限、命令标签及与后台退出文件相同的 ID。
    # RFC §6.2-14 — ANIX_CTL 只收到一行有效 UTF-8 JSON，标准 hold 契约可由独立消费者解码。
    def test_default_background_mode_writes_one_hold_frame_to_the_control_pipe(self):
        msh = Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "msh"
        jobs = self.root / "background"
        gate = self.root / "release-worker"
        ready = self.root / "worker-ready"
        worker = self.root / "background.py"
        worker.write_text("""from pathlib import Path
import time
Path("worker-ready").touch()
deadline = time.monotonic() + 8
while not Path("release-worker").exists():
    if time.monotonic() >= deadline:
        raise SystemExit(99)
    time.sleep(0.01)
print("finished after hand-off")
raise SystemExit(13)
""")
        command = shlex.join([sys.executable, worker.name]) + " # 后台"
        read, write = os.pipe()
        with os.fdopen(read, "rb"), os.fdopen(write, "wb"):
            env = {**self.env, "ANIX_CTL": f"/dev/fd/{write}", "MSH_JOBS_DIR": str(jobs),
                   "MSH_TIMEOUT_SEC": "0", "MSH_HOLD_DEADLINE_SEC": "24"}
            try:
                child = subprocess.run([msh, "-c", command], env=env, cwd=self.root, pass_fds=(write,),
                                       stdin=subprocess.DEVNULL, capture_output=True, timeout=6)
                os.set_blocking(read, False)
                wire = os.read(read, 4096)
                frame, = [json.loads(line) for line in wire.splitlines()]
                exit_file = jobs / f'{frame["id"]}.exit'
                log_file = jobs / f'{frame["id"]}.log'
                deadline = time.monotonic() + 5
                while not ready.exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                before = (ready.exists(), exit_file.exists())
            finally:
                gate.touch()
        deadline = time.monotonic() + 5
        while not exit_file.exists() and time.monotonic() < deadline:
            time.sleep(0.01)
        # RFC-ASSERT §R3-10
        self.assertEqual((child.returncode, before, exit_file.read_text().strip(), log_file.read_bytes()),
                         (0, (True, False), "13", b"finished after hand-off\n"))
        # RFC-ASSERT §R3-11, §6.2-14
        self.assertEqual((wire.count(b"\n"), wire.endswith(b"\n"), frame["op"], frame["deadline_sec"], frame["label"],
                          frame["id"].encode() in child.stdout),
                         (1, True, "hold", 24, command, True))

    # RFC §6.1-02 — msh 强杀抗 SIGTERM 的真实工具后仍按协议向模型返回 124 并标记工具错误。
    # RFC §R3-08 — 抗 TERM 的 worker 在宽限期内仍持锁；在 worker 内部计时，区分两秒清理和旧文档的三秒。
    def test_msh_kills_a_term_resistant_worker_and_releases_its_lock(self):
        script = self.root / "resistant.py"
        script.write_text("""import fcntl
from pathlib import Path
import signal
import time

def on_term(*_):
    Path("received-term").write_text("SIGTERM")
    time.sleep(1)
    Path("inside-grace").touch()
    # Leave scheduling margin on either side of the two-second deadline.
    # This marker is reachable with a three-second grace, even if the next
    # Provider request takes much longer to return to the test process.
    time.sleep(1.75)
    Path("outlived-grace").touch()

signal.signal(signal.SIGTERM, on_term)
with Path("lifetime").open("wb") as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    print("worker holds lock", flush=True)
    time.sleep(10)
    Path("natural-exit").touch()
""")
        _, row = self.tool(shlex.join([sys.executable, str(script)]), timeout_sec=1, kill_on_timeout=True)
        # RFC-ASSERT §6.1-02
        self.assertEqual((row["text"].splitlines()[0], row.get("is_error")),
                         (f'[t{row["turn_id"]}] exit=124', True))
        lock = self.root / "lifetime"
        released = False
        with lock.open("rb") as probe:
            try:
                fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
                released = True
            except BlockingIOError:
                pass
        # RFC-ASSERT §R3-08
        self.assertEqual(((self.root / "received-term").read_text(), (self.root / "inside-grace").exists(),
                          (self.root / "outlived-grace").exists(), released, (self.root / "natural-exit").exists()),
                         ("SIGTERM", True, False, True, False))
