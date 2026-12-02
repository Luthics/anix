"""Observe and fault the actual WAL sync barriers around a checkpoint."""
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import unittest


SYNC = {"fdatasync", "fsync"}
WRITE = {"write", "writev", "pwrite64", "pwritev", "pwritev2"}


def records(path):
    return [json.loads(line) for line in path.read_bytes().splitlines()] if path.exists() else []


@dataclass
class Trial:
    result: subprocess.CompletedProcess
    wal: Path
    trace: Path
    syscalls: list
    events: list
    requests: list

    def positions(self, path, names, snippet="", *, completed=True):
        return [i for i, line in enumerate(self.syscalls)
                if line.partition("(")[0] in names and f"<{path}>" in line and snippet in line
                and (not completed or re.search(r"\s=\s+[0-9]+$", line))]


class WalSectionSync(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()

    def run_checkpoint(self, name, *, fault=None):
        root = self.root / name
        root.mkdir()
        wal = root / "history.wal"
        events = root / "events.jsonl"
        trace_prefix = root / "syscalls"
        adapter = root / "provider"
        fixture = Path(__file__).resolve().parents[2] / "fixtures/ir_provider.py"
        adapter.write_text(f"#!{sys.executable}\n" + fixture.read_text())
        adapter.chmod(0o700)
        compactor = root / "compact"
        compactor.write_text("#!/bin/sh\ncat >/dev/null\nprintf 'DURABLE_SUMMARY_MARKER'\n")
        compactor.chmod(0o700)
        config = root / "config.toml"
        config.write_text(f'[defaults]\nmodel="offline"\nprovider="mock"\nshell="/bin/sh"\n'
                          f'[providers.mock]\nbin={json.dumps(str(adapter))}\nmode="oneshot"\n'
                          f'[compact]\nbin={json.dumps(str(compactor))}\n')
        config.chmod(0o600)
        hook = root / "hooks/pre-context.d/00-posix-runtime"
        hook.parent.mkdir(parents=True)
        hook.touch()
        agent = root / "case.agent"
        agent.write_text("DURABLE_SYSTEM_MARKER")
        command = "printf '%s\\n' " + shlex.quote(json.dumps({"op": "compact"})) + ' > "$ANIX_CTL"'
        (root / "responses.json").write_text(json.dumps([
            [{"type": "tool_call", "id": "compact-trigger", "name": "shell", "arguments": {"cmd": command}},
             {"type": "done", "finish_reason": "tool_calls"}],
            [{"type": "text_delta", "text": "durable reply"}, {"type": "done", "finish_reason": "stop"}],
        ]))
        env = {"HOME": str(root), "XDG_RUNTIME_DIR": str(root / "run"), "PATH": "/usr/bin:/bin"}
        argv = ["strace", "-ff", "-qq", "-yy", "-s", "8192", "-o", trace_prefix,
                "-e", "trace=" + ",".join(sorted(SYNC | WRITE))]
        if fault is not None:
            syscall, nth = fault
            argv.extend(["-e", f"inject={syscall}:error=EIO:when={nth}+"])
        with events.open("wb") as sink:
            argv.extend([os.environ["ANIX_RFC_BINARY"], "--config", config, "-q", "--no-compact", "-c", wal,
                         f"--trace-fd={sink.fileno()}", agent, "--", "initial question"])
            result = subprocess.run(argv, env=env, cwd=root, stdin=subprocess.DEVNULL, capture_output=True,
                                    pass_fds=(sink.fileno(),), timeout=12)
        trace = records(events)
        starts = [row["pid"] for row in trace if row["type"] == "run_start"]
        self.assertEqual(len(starts), 1, result.stderr)
        syscalls = trace_prefix.with_suffix(f".{starts[0]}").read_text().splitlines()
        return Trial(result, wal, events, syscalls, trace, records(root / "provider.jsonl"))

    def init_sync(self, trial):
        first_request = min(trial.positions(trial.trace, WRITE, "llm_request_start"))
        initial = min(trial.positions(trial.wal, WRITE, "session_init"))
        frozen = min(trial.positions(trial.wal, WRITE, "DURABLE_SYSTEM_MARKER"))
        syncs = [p for p in trial.positions(trial.wal, SYNC) if frozen < p < first_request]
        return initial, frozen, syncs, first_request

    def checkpoint_sync(self, trial):
        checkpoint = min(trial.positions(trial.wal, WRITE, r'\"type\":\"checkpoint\"'))
        frozen = min(p for p in trial.positions(trial.wal, WRITE, "DURABLE_SYSTEM_MARKER") if p >= checkpoint)
        summary = min(trial.positions(trial.wal, WRITE, "DURABLE_SUMMARY_MARKER"))
        commit = min(trial.positions(trial.trace, WRITE, r'\"type\":\"compact\"'))
        next_request = max(trial.positions(trial.trace, WRITE, "llm_request_start"))
        syncs = [p for p in trial.positions(trial.wal, SYNC) if summary < p < commit]
        return checkpoint, frozen, summary, syncs, commit, next_request

    # RFC §5.2-52 — 首次调度前同时核对真实 session_init、冻结 system 和同一 WAL fd 的成功同步。
    def test_initial_context_sync_precedes_the_first_provider_request(self):
        trial = self.run_checkpoint("init")
        initialized, frozen, synced, dispatched = self.init_sync(trial)
        root, system = records(trial.wal)[:2]
        initial_ir = trial.requests[0]["ir"][1:]
        # RFC-ASSERT §5.2-52
        self.assertEqual((trial.result.returncode, initialized <= frozen < dispatched, bool(synced),
                          (root["type"], root["id"], system["role"], system["parent_id"]),
                          (initial_ir[0]["role"], initial_ir[0]["text"])),
                         (0, True, True, ("session_init", 1, "system", 1), ("system", "DURABLE_SYSTEM_MARKER")),
                         trial.result.stderr)

    # RFC §5.2-53 — 检查点头、system 和摘要均写入真实 WAL，摘要写完后成功同步，再报告 compact 事件。
    # RFC §8.4-28 — compact 的 checkpoint_node_id 和 leaf_id 指向已同步的分节；事件先于后续 Provider 调度。
    def test_completed_checkpoint_sync_precedes_the_commit_trace_and_next_request(self):
        trial = self.run_checkpoint("compact")
        head, frozen, summary, synced, commit, next_request = self.checkpoint_sync(trial)
        rows = records(trial.wal)
        marker, = [e for e in trial.events if e["type"] == "compact"]
        index, = [i for i, row in enumerate(rows) if row["type"] == "checkpoint"]
        section = rows[index:index + 3]
        ir = trial.requests[-1]["ir"][1:]
        # RFC-ASSERT §5.2-53, §8.4-28
        self.assertEqual((trial.result.returncode, trial.result.stdout,
                          head <= frozen <= summary < commit < next_request, bool(synced),
                          [(r["id"], r["parent_id"]) for r in section[1:]],
                          (marker["checkpoint_node_id"], marker["leaf_id"]),
                          [(r["role"], r["text"]) for r in ir]),
                         (0, b"durable reply", True, True,
                          [(section[1]["id"], section[0]["id"]), (section[2]["id"], section[1]["id"])],
                          (section[0]["id"], section[2]["id"]),
                          [("system", "DURABLE_SYSTEM_MARKER"),
                           ("user", "<checkpoint>\nDURABLE_SUMMARY_MARKER\n</checkpoint>")]),
                         trial.result.stderr)

    # RFC §5.2-54 — 先找到两个真实持久化边界，再单独在其系统调用上注入 EIO。未确认同步的状态不能报告成功。
    # RFC §8.4-29 — 检查点摘要同步失败时没有 compact 提交事件，也没有后续 Provider 请求。
    def test_wal_sync_failure_cannot_publish_or_dispatch_an_uncommitted_section(self):
        baseline = self.run_checkpoint("calibration")
        self.assertEqual(baseline.result.returncode, 0, baseline.result.stderr)
        start = self.init_sync(baseline)[2][0]
        checkpoint = self.checkpoint_sync(baseline)[3][0]
        for stage, sync, marker, allowed_requests in (("startup", start, "DURABLE_SYSTEM_MARKER", 0),
                                                      ("checkpoint", checkpoint, "DURABLE_SUMMARY_MARKER", 1)):
            with self.subTest(stage=stage):
                syscall = baseline.syscalls[sync].partition("(")[0]
                nth = sum(line.startswith(syscall + "(") for line in baseline.syscalls[:sync + 1])
                trial = self.run_checkpoint(stage, fault=(syscall, nth))
                failed_sync = [p for p in trial.positions(trial.wal, {syscall}, "EIO", completed=False)
                               if "(INJECTED)" in trial.syscalls[p]]
                staged = [p for p in trial.positions(trial.wal, WRITE, marker) if failed_sync and p < failed_sync[0]]
                committed = [p for p in trial.positions(trial.wal, SYNC) if staged and p > staged[-1]]
                event_types = [e["type"] for e in trial.events]
                # RFC-ASSERT §5.2-54, §8.4-29
                self.assertEqual((bool(failed_sync), bool(staged), committed, trial.result.returncode,
                                  trial.result.stdout, len(trial.requests), event_types.count("llm_request_start"),
                                  "compact" in event_types),
                                 (True, True, [], 1, b"", allowed_requests, allowed_requests, False),
                                 (trial.result.stderr, [trial.syscalls[p] for p in failed_sync]))
