"""Isolated application checkout binary with observable Provider IR and structured Trace."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


class OfflineApp(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.config = self.root / "config.toml"
        script_dir = self.root / "scripts"
        script_dir.mkdir()
        self.agent = script_dir / "sample.agent"
        self.binary = os.environ["ANIX_RFC_BINARY"]
        self.env = {"HOME": str(self.root), "ANIX_CONFIG": str(self.config),
                    "XDG_RUNTIME_DIR": str(self.root / "run"), "PATH": "/usr/bin:/bin"}
        self.calls = self.root / "provider.jsonl"
        self.trace = self.root / "trace.jsonl"
        self.wal = self.root / "session.wal"
        fixture = Path(__file__).resolve().parents[1] / "fixtures/ir_provider.py"
        for name in ("first", "second"):
            binary = self.root / name
            binary.write_text(f"#!{sys.executable}\n" + fixture.read_text())
            binary.chmod(0o700)
        self.configure()
        self.script()

    def configure(self, *, model="config-model", extra=""):
        self.config.write_text(f'[defaults]\nprovider="first"\nmodel="{model}"\nshell="none"\n'
                               f'[providers.first]\nbin="{self.root / "first"}"\nmode="oneshot"\n'
                               f'[providers.second]\nbin="{self.root / "second"}"\nmode="oneshot"\n{extra}')
        self.config.chmod(0o600)

    def script(self, fields=None, prompt="prompt"):
        header = "" if fields is None else "---\n" + json.dumps(fields, ensure_ascii=False) + "\n---\n"
        self.agent.write_text(header + prompt)

    def mask_contract_hook(self):
        directory = self.root / "hooks/pre-context.d"
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "00-posix-runtime").touch()

    def invoke(self, *options, args=("input",), stdin=b"", cwd=None, timeout=8):
        working_directory = self.root if cwd is None else cwd
        (working_directory / self.calls.name).unlink(missing_ok=True)
        with self.trace.open("wb") as trace:
            argv = [self.binary, *options, f"--trace-fd={trace.fileno()}", self.agent, "--", *args]
            return subprocess.run(argv, capture_output=True, input=stdin, timeout=timeout, env=self.env,
                                  cwd=working_directory, pass_fds=(trace.fileno(),))

    def success(self, *options, **kwargs):
        proc = self.invoke(*options, **kwargs)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        return proc

    @staticmethod
    def records(path):
        return [json.loads(line) for line in path.read_bytes().splitlines()]

    def header(self):
        return self.records(self.calls)[-1]["ir"][0]
