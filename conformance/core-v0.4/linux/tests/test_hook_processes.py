"""Inspect which child processes the Core creates for one controlled tool call."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest


class HookProcesses(unittest.TestCase):
    # RFC §7.2-16 — 前置目录分别缺失、为空和有脚本；记录 Core 成功创建的进程，只有有脚本时额外启动前置钩子。
    # RFC §7.2-17 — 同轮比较后置目录的缺失、空目录和有脚本状态，验证真实 fork 与执行顺序。
    def test_empty_and_missing_tool_hook_directories_create_no_processes(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        binary = os.environ["ANIX_RFC_BINARY"]
        fixture = Path(__file__).resolve().parents[2] / "fixtures/ir_provider.py"
        provider = root / "provider"
        provider.write_text(f"#!{sys.executable}\n" + fixture.read_text())
        provider.chmod(0o700)
        shell = root / "shell"
        shell.write_text("#!/bin/sh\nprintf 'fixture tool result'\n")
        shell.chmod(0o700)
        config = root / "config.toml"
        config.write_text(f'[defaults]\nmodel="offline"\nprovider="mock"\nshell="{shell}"\n'
                          f'[providers.mock]\nbin="{provider}"\nmode="oneshot"\n')
        config.chmod(0o600)
        agent = root / "case.agent"
        agent.write_text("prompt")
        env = {"HOME": str(root), "ANIX_CONFIG": str(config), "XDG_RUNTIME_DIR": str(root / "run"),
               "PATH": "/usr/bin:/bin"}
        hooks = root / "hooks"
        pre, post = hooks / "pre-tool.d/10-pre", hooks / "post-tool.d/10-post"
        frames = [[{"type": "tool_call", "id": "phases", "name": "shell", "arguments": {"cmd": "fixture"}},
                   {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "finished"}, {"type": "done", "finish_reason": "stop"}]]
        (root / "responses.json").write_text(json.dumps(frames))

        spawned = re.compile(r"^(?:clone3?|fork|vfork)\(.*\)\s+=\s+([1-9][0-9]*)$")
        executed = re.compile(r'^execve\("([^"]+)", .*\)\s+=\s+0$')
        for setting in ("missing", "empty", "active"):
            with self.subTest(setting=setting):
                if setting == "empty":
                    for hook in (pre, post):
                        hook.parent.mkdir(parents=True)
                elif setting == "active":
                    for hook in (pre, post):
                        hook.write_text("#!/bin/sh\ncat >/dev/null\n")
                        hook.chmod(0o700)
                observations = root / "provider.jsonl"
                observations.unlink(missing_ok=True)
                with tempfile.TemporaryDirectory(dir=root) as traces:
                    prefix = Path(traces) / "tasks"
                    trace = ["strace", "-ff", "-qq", "-s", "1024", "-o", prefix, "-e",
                             "trace=clone,clone3,fork,vfork,execve", binary, "-q", agent, "--", "input"]
                    returned = subprocess.run(trace, cwd=root, env=env, stdin=subprocess.DEVNULL,
                                              capture_output=True, timeout=12)
                    logs = {path.suffix[1:]: path.read_text().splitlines()
                            for path in prefix.parent.glob(prefix.name + ".*")}
                core, = [lines for lines in logs.values() if any(line.startswith(f'execve("{binary}",') for line in lines)]
                children = [match[1] for line in core if "CLONE_THREAD" not in line and (match := spawned.match(line))]
                paths = [next((Path(match[1]) for line in logs[pid] if (match := executed.match(line))), None)
                         for pid in children]
                enabled = setting == "active"
                expected = [provider, pre, shell, post, provider] if enabled else [provider, shell, provider]
                # RFC-ASSERT §7.2-16, §7.2-17
                self.assertEqual((returned.returncode, returned.stdout, paths), (0, b"finished", expected),
                                 (returned.stderr, core))
