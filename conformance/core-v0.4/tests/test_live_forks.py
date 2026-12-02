"""Check independent branch writers at the instant their real Provider requests overlap."""
from contextlib import ExitStack, contextmanager
import json
from pathlib import Path
import socket
import subprocess
import tempfile

from offline_app import OfflineApp
from test_history import text_frames


class LiveForks(OfflineApp):
    @contextmanager
    def pending_writer(self, wal, label):
        work = self.root / label
        work.mkdir()
        (work / "responses.json").write_text(json.dumps([text_frames(label + " answer")]))
        # Short addresses also work on macOS CI, regardless of the runner's TMPDIR.
        with tempfile.TemporaryDirectory(dir="/tmp") as short, socket.socket(socket.AF_UNIX) as listener:
            address = str(Path(short) / "gate")
            listener.bind(address)
            listener.listen(1)
            listener.settimeout(6)
            (work / "before-terminal.sock").symlink_to(address)
            argv = [self.binary, "-q", "-c", wal, self.agent, "--", label + " question"]
            with subprocess.Popen(argv, cwd=work, env=self.env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                try:
                    peer, _ = listener.accept()
                    with peer:
                        peer.settimeout(6)
                        self.assertEqual(peer.recv(1), b"R")
                        request, = self.records(work / self.calls.name)
                        yield child, peer, request["ir"]
                finally:
                    if child.poll() is None:
                        child.terminate()
                        try:
                            child.wait(timeout=4)
                        except subprocess.TimeoutExpired:
                            child.kill()

    # RFC §5.2-62 — 父进程尚在推理时，从同一已提交叶新建两个只有 branch_base 的子 WAL。
    # RFC §5.4-01 — 三个真实 Provider 同时等候终结帧，逐一竞争各 WAL 均以 1 退出，未派发或改写。
    # RFC §5.2-63 — 按子、父、另一子顺序放行；每次只有该文件追加。全部解锁后独立重启验证实际历史。
    def test_live_parent_and_two_children_commit_independently_from_one_pinned_leaf(self):
        self.success("-q", "-c", self.wal, args=("shared question",))
        pinned = self.records(self.wal)[-1]["id"]
        paths = {"parent": self.wal, "left": self.root / "left.wal", "right": self.root / "right.wal"}
        with ExitStack() as stack:
            writers = {"parent": stack.enter_context(self.pending_writer(self.wal, "parent"))}
            for name in ("left", "right"):
                fork = subprocess.run([self.binary, "fork", self.wal, "--leaf", str(pinned), "-o", paths[name]],
                                      env=self.env, cwd=self.root, capture_output=True, timeout=5)
                self.assertEqual(fork.returncode, 0, fork.stderr)
                base, = self.records(paths[name])
                # RFC-ASSERT §5.2-62
                self.assertEqual((base["type"], base["id"], base["base"]), ("branch_base", 1, f"{self.wal}#{pinned}"))
                writers[name] = stack.enter_context(self.pending_writer(paths[name], name))

            snapshots = {name: path.read_bytes() for name, path in paths.items()}
            for name, path in paths.items():
                observed = [row["text"] for row in writers[name][2] if row.get("role") in ("user", "assistant")]
                # RFC-ASSERT §5.2-62
                self.assertEqual(observed, ["shared question", "answer", name + " question"])
                conflict = self.invoke("-q", "-c", path, args=("competing writer",))
                # RFC-ASSERT §5.4-01
                self.assertEqual((conflict.returncode, self.calls.exists(), path.read_bytes() == snapshots[name]),
                                 (1, False, True), conflict.stderr)

            for name in ("left", "parent", "right"):
                child, peer, _ = writers[name]
                peer.sendall(b"G")
                out, err = child.communicate(timeout=5)
                after = paths[name].read_bytes()
                changed_siblings = [other for other, path in paths.items()
                                    if other != name and path.read_bytes() != snapshots[other]]
                # RFC-ASSERT §5.2-63
                self.assertEqual((child.returncode, out, after.startswith(snapshots[name]), after != snapshots[name],
                                  changed_siblings),
                                 (0, (name + " answer").encode(), True, True, []), err)
                snapshots[name] = after

        for name, path in paths.items():
            with self.subTest(reopened=name):
                self.success("-q", "-c", path, args=("read branch",))
                call, = self.records(self.calls)
                transcript = [row["text"] for row in call["ir"] if row.get("role") in ("user", "assistant")]
                expected = ["shared question", "answer", name + " question", name + " answer", "read branch"]
                # RFC-ASSERT §5.2-63
                self.assertEqual(transcript, expected)
