"""Observe successful file syncs and renames in the isolated Linux tracee, including their order."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


SYNC = {"fsync", "fdatasync"}
WRITE = {"write", "writev", "pwrite64", "pwritev", "pwritev2"}
RENAME = {"rename", "renameat", "renameat2"}


class MaildirSync(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.box = self.root / "box"
        self.env = {"HOME": str(self.root), "XDG_RUNTIME_DIR": str(self.root / "run"), "PATH": "/usr/bin:/bin"}

    def trace(self, *args, data=b""):
        trace = self.root / "syscall"
        argv = ["strace", "-ff", "-qq", "-yy", "-s", "16384", "-o", trace,
                "-e", "trace=%file,%desc", os.environ["ANIX_RFC_BINARY"], *args]
        r = subprocess.run(argv, env=self.env, cwd=self.root, input=data, capture_output=True, timeout=15)
        self.assertEqual(r.returncode, 0, r.stderr)
        # Each traced task has its own file. Inspect the task that claimed or published the message.
        owners = [log for log in self.root.glob("syscall.*") if f'"{self.box}/' in log.read_text()
                  and re.search(r"^rename(?:at2?)?\(", log.read_text(), re.M)]
        self.assertEqual(len(owners), 1, owners)
        return owners[0].read_text().splitlines()

    def position(self, trace, syscalls, *needles, after=-1, positive=False):
        # -yy annotates descriptor arguments with their resolved file paths. Failed syscalls cannot be witnesses.
        for n in range(after + 1, len(trace)):
            line = trace[n]
            if line.partition("(")[0] not in syscalls or not all(part in line for part in needles):
                continue
            if re.search(r"\s=\s+([1-9]\d*|0)$" if not positive else r"\s=\s+[1-9]\d*$", line):
                return n
        self.fail(f"missing successful {sorted(syscalls)} with {needles} after trace line {after + 1}")

    # RFC §4.3-18 — 在 Linux 的真实 send 进程中观察同一 tmp 文件的有效写入、同步、关闭以及发布到 new 的改名。
    def test_send_syncs_and_closes_the_staged_file_before_publication(self):
        body = b"full payload in new\n"
        trace = self.trace("send", self.box, data=body)
        final, = (self.box / "new").iterdir()
        staged = self.box / "tmp" / final.name
        descriptor = f"<{staged}>"
        write = self.position(trace, WRITE, descriptor, positive=True)
        synced = self.position(trace, SYNC, descriptor, after=write)
        closed = self.position(trace, {"close"}, descriptor, after=synced)
        renamed = self.position(trace, RENAME, f'"{staged}"', f'"{final}"')
        # RFC-ASSERT §4.3-18
        self.assertEqual((closed < renamed, final.read_bytes().split(b"\n\n", 1)[1], staged.exists()),
                         (True, body, False))

    # RFC §5.2-14 — 对照 WAL 文件描述符与两个唯一正文标记，从系统调用确认输入、输出各自写入后均有成功同步。
    # RFC §4.3-19 — 对同一封邮件同时观测 new→cur、输入同步、输出同步和 cur→done，验证严格提交顺序。
    def test_inbox_orders_both_wal_syncs_before_archiving(self):
        for queue in ("tmp", "new", "cur", "done"):
            (self.box / queue).mkdir(mode=0o700, parents=True)
        name = "one"
        new, cur, done = (self.box / queue / name for queue in ("new", "cur", "done"))
        new.write_bytes(b"Anix-Message-Id: SYNC_INPUT_783\n\nwork\n")
        driver = self.root / "driver"
        driver.write_text('#!/bin/sh\ncat >/dev/null\n' +
                          """printf '%s\\n' '{"type":"text_delta","text":"SYNC_OUTPUT_457"}' """ +
                          """'{"type":"done","finish_reason":"stop"}'\n""")
        driver.chmod(0o700)
        config = self.root / "config.toml"
        config.write_text(f'[defaults]\nmodel="offline"\nprovider="mock"\nshell="none"\n'
                          f'[providers.mock]\nbin="{driver}"\nmode="oneshot"\n')
        config.chmod(0o600)
        agent = self.root / "sync.agent"
        agent.write_text("prompt")
        wal = self.root / "history.wal"
        trace = self.trace("-q", "--config", config, "-c", wal, "--inbox", self.box,
                           "--inbox-debounce-ms", "0", "--idle-timeout", "1", agent)
        claim = self.position(trace, RENAME, f'"{new}"', f'"{cur}"')
        tag = f"<{wal}>"
        input_write = self.position(trace, WRITE, tag, "SYNC_INPUT_783", positive=True)
        input_sync = self.position(trace, SYNC, tag, after=input_write)
        output_write = self.position(trace, WRITE, tag, "SYNC_OUTPUT_457", positive=True)
        output_sync = self.position(trace, SYNC, tag, after=output_write)
        archive = self.position(trace, RENAME, f'"{cur}"', f'"{done}"')
        # RFC-ASSERT §5.2-14
        self.assertTrue(claim < input_write < input_sync < output_write < output_sync)
        # RFC-ASSERT §4.3-19
        self.assertGreater(archive, output_sync, {"claim": claim, "input_sync": input_sync,
                                                  "output_sync": output_sync, "archive": archive})
