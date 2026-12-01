"""Measure the WAL bytes actually read by the Linux branch inspection path."""
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


def read_spans(trace, path):
    event = re.compile(rf"^(read|pread64|lseek)\((\d+)<{re.escape(str(path))}>, (.*)\)\s+=\s+(\d+)$")
    offsets = {}
    spans = []
    for line in trace.splitlines():
        match = event.match(line)
        if match is None:
            continue
        syscall, fd, args, returned = match.groups()
        n = int(returned)
        if syscall == "lseek":
            offsets[fd] = n
        elif n:
            if syscall == "read":
                start = offsets.get(fd, 0)
                offsets[fd] = start + n
            else:
                start = int(args.rsplit(", ", 1)[-1])
            spans.append((start, start + n))
    return spans


class WalReplayIO(unittest.TestCase):
    # RFC §5.2-35 — 在旧叶后追加数千兄弟节点，跟踪真实文件偏移从 EOF 倒序抵达首部且区间不重叠。
    def test_old_leaf_reads_wal_in_one_reverse_pass_without_rereading_siblings(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        wal = root / "tree.wal"
        agent = root / "case.agent"
        agent.write_text("frozen fixture")
        provider = root / "provider"
        provider.write_text(
            "#!/bin/sh\ncat >/dev/null\n"
            "printf '%s\\n' '{\"type\":\"text_delta\",\"text\":\"SELECTED_WAL_REPLY\"}' "
            "'{\"type\":\"done\",\"finish_reason\":\"stop\"}'\n")
        provider.chmod(0o700)
        config = root / "config.toml"
        config.write_text(f'[defaults]\nmodel="offline"\nprovider="mock"\nshell="none"\n'
                          f'[providers.mock]\nbin="{provider}"\nmode="oneshot"\n')
        config.chmod(0o600)
        env = {"HOME": str(root), "ANIX_CONFIG": str(config),
               "XDG_RUNTIME_DIR": str(root / "run"), "PATH": "/usr/bin:/bin"}
        binary = os.environ["ANIX_RFC_BINARY"]
        result = subprocess.run([binary, "-q", "-c", wal, agent, "--", "selected input"],
                                cwd=root, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=8)
        self.assertEqual(result.returncode, 0, result.stderr)
        genesis = wal.read_bytes()
        last = json.loads(genesis.splitlines()[-1])
        sibling = {"type": "message", "role": "user", "text": "ARCHIVED_SIBLING " + "x" * 160,
                   "parent_id": last["id"], "ts": last["ts"], "turn_id": last["turn_id"] + 1}
        with wal.open("ab") as stream:
            for node_id in range(last["id"] + 1, last["id"] + 6001):
                stream.write(json.dumps(dict(sibling, id=node_id)).encode() + b"\n")
        before = wal.read_bytes()
        log = root / "reads.log"
        result = subprocess.run(["strace", "-qq", "-yy", "-s", "16", "-o", log, "-e", "trace=read,pread64,lseek",
                                 binary, "log", wal, "--leaf", str(last["id"])],
                                cwd=root, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=12)
        self.assertEqual(result.returncode, 0, result.stderr)
        spans = read_spans(log.read_text(), wal)
        # RFC-ASSERT §5.2-35
        self.assertEqual((len(spans) > 1, spans[0][1] if spans else None, spans[-1][0] if spans else None,
                          all(second_end <= first_start for (first_start, _), (_, second_end) in zip(spans, spans[1:])),
                          b"SELECTED_WAL_REPLY" in result.stdout, b"ARCHIVED_SIBLING" in result.stdout,
                          wal.read_bytes() == before),
                         (True, len(before), 0, True, True, False, True), spans)
