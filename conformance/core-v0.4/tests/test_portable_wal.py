"""Exercise historical Tree WALs with native CLI processes, without a Shell or Provider."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class PortableWal(unittest.TestCase):
    # RFC §5.2-64 — 从历史 WAL 的两个兄弟叶各建两级同名文件。每次 fork 只写根节点，引用固定的源文件和叶 ID。
    # RFC §5.2-65 — 换工作目录，以独立进程核对两级祖先的选支摘要。祖先移走后 fsck 报错，恢复后原链可再读。
    def test_historical_sibling_forks_keep_their_lineage_across_cli_restarts(self):
        fixture = Path(__file__).resolve().parents[1] / "fixtures/wal-history/rfc-v0.3.0.jsonl"
        original = fixture.read_bytes()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            source = root / "旧档 #0.wal"
            source.write_bytes(original)
            env = {key: os.environ[key] for key in ("SystemRoot", "PATH") if key in os.environ}
            env.update(HOME=tmp, USERPROFILE=tmp, TMP=tmp, TEMP=tmp, XDG_RUNTIME_DIR=str(root / "run"))

            def cli(cwd, *args):
                return subprocess.run([os.environ["ANIX_RFC_BINARY"], *args], cwd=cwd, env=env,
                                      stdin=subprocess.DEVNULL, capture_output=True, timeout=8)

            branches = []
            for leaf, selected, sibling in ((6, b"left", b"right"), (8, b"right", b"left")):
                directory = root / selected.decode()
                directory.mkdir()
                parent = source
                for level, selected_id in (("child", leaf), ("grandchild", 1)):
                    destination = directory / level / "分支 #1.wal"
                    destination.parent.mkdir()
                    result = cli(directory, "fork", parent, "--leaf", str(selected_id), "-o", destination)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    node, = [json.loads(line) for line in destination.read_bytes().splitlines()]
                    path, sep, node_id = node["base"].rpartition("#")
                    # samefile accepts Windows' extended path prefix and POSIX path aliases.
                    # RFC-ASSERT §5.2-64
                    self.assertEqual((node["type"], node["ir_version"], node["id"], "parent_id" in node,
                                      Path(path).is_absolute(), Path(path).samefile(parent), sep, node_id),
                                     ("branch_base", 1, 1, False, True, True, "#", str(selected_id)))
                    parent = destination
                branches.append((parent, selected + b" historical answer", sibling + b" historical answer"))

            descendants = {p: p.read_bytes() for p in root.rglob("分支 #1.wal")}
            hidden = source.rename(root / "saved")
            try:
                for grandchild, _, _ in branches:
                    checked = cli(root, "fsck", grandchild)
                    # RFC-ASSERT §5.2-65
                    self.assertNotEqual(checked.returncode, 0, checked.stdout)
            finally:
                hidden.rename(source)

            for grandchild, selected, sibling in branches:
                checked = cli(root, "fsck", grandchild)
                history = cli(grandchild.parent, "log", grandchild.name, "--leaf", "1")
                # RFC-ASSERT §5.2-65
                self.assertEqual((checked.returncode, history.returncode, selected in history.stdout,
                                  sibling in history.stdout, b"historical answer v0.3" in history.stdout),
                                 (0, 0, True, False, True), (checked.stderr, history.stderr, history.stdout))
            # RFC-ASSERT §5.2-64
            self.assertEqual((source.read_bytes(), {p: p.read_bytes() for p in descendants}), (original, descendants))
