"""Observe Tree WAL via the public CLI, the Provider's actual input and the persisted bytes."""
import fcntl
import json
import os
from pathlib import Path
import random
import signal
import subprocess
import tempfile
import time
import unittest


class TreeWal(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.wal = self.root / "parent.wal"
        self.request = self.root / "request"
        provider = self.root / "provider"
        provider.write_text('#!/bin/sh\ncat > request\ncat reply\n')
        provider.chmod(0o700)
        self.config = self.root / "config.toml"
        self.config.write_text(f'[defaults]\nmodel="local"\nprovider="mock"\nshell="none"\n'
                               f'[providers.mock]\nbin="{provider}"\nmode="oneshot"\n')
        self.config.chmod(0o600)
        (self.root / "case.agent").write_text("frozen fixture")
        self.env = {"HOME": str(self.root), "ANIX_CONFIG": str(self.config),
                    "XDG_RUNTIME_DIR": str(self.root / "run"), "PATH": "/usr/bin:/bin"}

    def cli(self, *args):
        return subprocess.run([os.environ["ANIX_RFC_BINARY"], *args], env=self.env, cwd=self.root,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=8)

    def success(self, *args):
        result = self.cli(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def turn(self, wal, marker, leaf=None):
        frames = [{"type": "text_delta", "text": marker}, {"type": "done", "finish_reason": "stop"}]
        (self.root / "reply").write_text("".join(json.dumps(f) + "\n" for f in frames))
        self.request.unlink(missing_ok=True)
        args = [] if leaf is None else ["--leaf", str(leaf)]
        self.assertEqual(self.success("-q", "-c", wal, *args, "case.agent", "--", "continue"), marker.encode())
        return [r["text"] for r in self.records(self.request) if r.get("role") == "assistant"]

    @staticmethod
    def records(path):
        return [json.loads(line) for line in path.read_bytes().splitlines()]

    # RFC §5.2-01 — 在同一文件从旧叶分叉再交替恢复；Provider 只收到所选祖先，追加时旧文件字节保持原样。
    # RFC §5.2-02 — 对照真实消息节点，逐个验证全文件 id 递增和分叉首个子节点的 parent_id。
    def test_interleaved_siblings_replay_only_the_selected_lineage(self):
        self.turn(self.wal, "ROOT")
        initial = self.records(self.wal)
        self.assertEqual((initial[0]["id"], initial[1]["id"], initial[1]["parent_id"]), (1, 2, 1))
        root_id = initial[-1]["id"]
        leaves = {}
        for marker, parent, expected in [("A", root_id, ["ROOT"]), ("B", root_id, ["ROOT"]),
                                         ("A2", "A", ["ROOT", "A"]), ("B2", "B", ["ROOT", "B"])]:
            with self.subTest(marker=marker):
                leaf = leaves.get(parent, parent)
                before = self.wal.read_bytes()
                history = self.turn(self.wal, marker, leaf)
                after = self.wal.read_bytes()
                # RFC-ASSERT §5.2-01
                self.assertEqual((history, after[:len(before)]), (expected, before))
                added = [json.loads(line) for line in after[len(before):].splitlines()]
                ids = [r["id"] for r in self.records(self.wal)]
                # RFC-ASSERT §5.2-02
                self.assertEqual((ids, added[0]["parent_id"], added[-1]["parent_id"]),
                                 (sorted(set(ids)), leaf, added[-2]["id"]))
                leaves[marker] = added[-1]["id"]
        self.success("fsck", self.wal)
        for marker, excluded in [("A2", "B2"), ("B2", "A2")]:
            log = self.success("log", self.wal, "--leaf", str(leaves[marker]))
            self.assertIn(marker.encode(), log)
            self.assertNotIn(excluded.encode(), log)

    # RFC §5.2-03 — 两级 fork 各只写一个 branch_base，父文件独占锁保持期间孙分支仍可读取固定祖先并独立追加。
    def test_two_level_fork_replays_pinned_ancestors_under_parent_writer_locks(self):
        self.turn(self.wal, "ROOT")
        root_leaf = self.records(self.wal)[-1]["id"]
        self.turn(self.wal, "PARENT-LATER")
        child, grand = self.root / "child", self.root / "grand"
        with self.wal.open("rb") as parent_reader:
            fcntl.flock(parent_reader, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.success("fork", self.wal, "--leaf", str(root_leaf), "-o", child)
            base, = self.records(child)
            # RFC-ASSERT §5.2-03
            self.assertEqual((base["type"], base["base"]), ("branch_base", f"{self.wal}#{root_leaf}"))
            self.assertEqual(self.turn(child, "CHILD"), ["ROOT"])
            child_leaf = self.records(child)[-1]["id"]
            self.turn(child, "CHILD-LATER")
            with child.open("rb") as child_reader:
                fcntl.flock(child_reader, fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.success("fork", child, "--leaf", str(child_leaf), "-o", grand)
                node, = self.records(grand)
                self.assertEqual(node["base"], f"{child}#{child_leaf}")
                before = [p.read_bytes() for p in (self.wal, child)]
                # RFC-ASSERT §5.2-03
                self.assertEqual(self.turn(grand, "GRAND"), ["ROOT", "CHILD"])
                self.success("fsck", grand)
                # RFC-ASSERT §5.2-03
                self.assertEqual([p.read_bytes() for p in (self.wal, child)], before)

    # RFC §5.2-04 — 分别提交单独的坏 JSON、非法 UTF-8 和无法识别的记录；fsck 必须报告失败并保留输入字节。
    def test_fsck_rejects_a_file_containing_only_invalid_records(self):
        for raw in (b"{broken\n", b"\xff\n", b'{"type":"unrecognized"}\n'):
            with self.subTest(raw=raw):
                self.wal.write_bytes(raw)
                result = self.cli("fsck", self.wal)
                # RFC-ASSERT §5.2-04
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertEqual(self.wal.read_bytes(), raw)

    # RFC §5.2-05 — 已有有效前缀时分别破坏 JSON、UTF-8、节点编号或父指针，fsck 均须拒绝。
    def test_fsck_rejects_corruption_after_a_valid_prefix(self):
        self.turn(self.wal, "ROOT")
        valid = self.wal.read_bytes()
        last = self.records(self.wal)[-1]
        for tail in (b"{broken", b"\xff", json.dumps(last).encode(),
                     json.dumps(dict(last, id=last["id"] + 1, parent_id=9999)).encode()):
            with self.subTest(tail=tail):
                raw = valid + tail + b"\n"
                self.wal.write_bytes(raw)
                result = self.cli("fsck", self.wal)
                # RFC-ASSERT §5.2-05
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertEqual(self.wal.read_bytes(), raw)

    # RFC §5.2-06 — 损坏尾行时默认续跑和显式选择较早叶子都应退出 1，Provider 没有收到请求且 WAL 字节不变。
    def test_corrupt_tail_stops_resume_before_provider_dispatch(self):
        self.turn(self.wal, "ROOT")
        leaf = self.records(self.wal)[-1]["id"]
        raw = self.wal.read_bytes() + b'{"type":'
        self.wal.write_bytes(raw)
        self.request.unlink()
        for options in ([], ["--leaf", str(leaf)]):
            with self.subTest(options=options):
                result = self.cli("-q", "-c", self.wal, *options, "case.agent", "--", "again")
                # RFC-ASSERT §5.2-06
                self.assertEqual((result.returncode, self.request.exists(), self.wal.read_bytes()),
                                 (1, False, raw))

    # RFC §5.2-07 — 选中未闭合的第二个工具调用之前的部分结果应退出 2；可恢复的叶子不应带入半轮结果。
    # RFC §5.3-01 — 第一个工具已落盘、第二个正在运行时发送 SIGINT，进程退出 130。
    # RFC §8.4-01 — cycle_end 与 run_end 的 leaf_id 应能直接交给下一次 --leaf 续跑。
    def test_interrupt_in_the_second_tool_reports_a_reusable_closed_leaf(self):
        self.turn(self.wal, "PREVIOUS")
        frames = [{"type": "tool_call", "id": name, "name": "shell", "arguments": {"cmd": cmd}}
                  for name, cmd in [("first", "printf FIRST"), ("second", ": > second-started; exec sleep 12")]]
        frames.append({"type": "done", "finish_reason": "tool_calls"})
        (self.root / "reply").write_text("".join(json.dumps(f) + "\n" for f in frames))
        trace_path = self.root / "trace"
        with trace_path.open("wb") as trace:
            argv = [os.environ["ANIX_RFC_BINARY"], "-q", "-c", self.wal, "--shell", "/bin/sh",
                    f"--trace-fd={trace.fileno()}", "case.agent", "--", "interrupt this group"]
            child = subprocess.Popen(argv, pass_fds=(trace.fileno(),), stdin=subprocess.DEVNULL,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True,
                                     env=self.env, cwd=self.root)
            try:
                deadline = time.monotonic() + 8
                while not (self.root / "second-started").exists():
                    self.assertIsNone(child.poll(), "anix exited before the second tool started")
                    self.assertLess(time.monotonic(), deadline, "waiting for the second tool")
                    time.sleep(.01)
                child.send_signal(signal.SIGINT)
                out, err = child.communicate(timeout=8)
            finally:
                if child.poll() is None:
                    child.kill()
                child.communicate(timeout=15)
        # RFC-ASSERT §5.3-01
        self.assertEqual((child.returncode, out), (130, b""), err)
        records = self.records(self.wal)
        partial, = [r for r in records if r.get("role") == "tool"]
        self.assertEqual(partial["tool_call_id"], "first")
        closed = [r["id"] for r in records if r.get("role") == "user"][-1]
        traces = self.records(trace_path)
        ends = [r for r in traces if r["type"] in ("cycle_end", "run_end")]
        # RFC-ASSERT §8.4-01
        self.assertEqual([(r["type"], r["leaf_id"]) for r in ends], [("cycle_end", closed), ("run_end", closed)])
        before = self.wal.read_bytes()
        self.request.unlink()
        rejected = self.cli("-q", "-c", self.wal, "--leaf", str(partial["id"]), "case.agent", "--", "invalid")
        # RFC-ASSERT §5.2-07
        self.assertEqual((rejected.returncode, self.wal.read_bytes(), self.request.exists()), (2, before, False))
        # RFC-ASSERT §8.4-01
        self.assertEqual(self.turn(self.wal, "RESUMED", ends[-1]["leaf_id"]), ["PREVIOUS"])
        # RFC-ASSERT §5.2-07
        self.assertFalse(any(r.get("role") == "tool" or r.get("tool_calls") for r in self.records(self.request)))

    # RFC §5.2-08 — 孙 WAL 依赖的祖先被移动后，fsck 须拒绝断链；把原文件放回原路径即可恢复同一条历史。
    def test_fsck_follows_branch_base_references_beyond_the_immediate_parent(self):
        self.turn(self.wal, "ROOT")
        child, grand = self.root / "child", self.root / "grand"
        self.success("fork", self.wal, "-o", child)
        self.turn(child, "CHILD")
        self.success("fork", child, "-o", grand)
        self.success("fsck", grand)
        saved = self.wal.rename(self.root / "temporarily-moved")
        result = self.cli("fsck", grand)
        # RFC-ASSERT §5.2-08
        self.assertNotEqual(result.returncode, 0, result.stdout)
        saved.rename(self.wal)
        self.success("fsck", grand)
        # RFC-ASSERT §5.2-08
        self.assertEqual(self.turn(grand, "GRAND"), ["ROOT", "CHILD"])

    # RFC §5.2-09 — 对全新 Tree WAL 选分节头或不存在的叶子，以及对旧线性 WAL 显式选叶，均返回 2 且不追加记录。
    def test_explicit_leaf_rejects_section_headers_missing_nodes_and_linear_wals(self):
        self.turn(self.wal, "ROOT")
        records = self.records(self.wal)
        tree = self.wal.read_bytes()
        linear = b"".join(json.dumps({k: v for k, v in r.items() if k not in ("id", "parent_id")}).encode()
                          + b"\n" for r in records)
        self.request.unlink()
        for kind, original, leaf in [("header", tree, records[0]["id"]), ("missing", tree, records[-1]["id"] + 1),
                                     ("linear", linear, records[-1]["id"])]:
            with self.subTest(kind=kind):
                self.wal.write_bytes(original)
                result = self.cli("-q", "-c", self.wal, "--leaf", str(leaf), "case.agent", "--", "resume")
                # RFC-ASSERT §5.2-09
                self.assertEqual((result.returncode, self.request.exists(), self.wal.read_bytes()),
                                 (2, False, original))

    # RFC §5.2-16 — 对同一路径、同一棵树只改节点时间，比较全树及指定叶子两种 log 输出，兼容不同时间格式。
    def test_log_summaries_expose_node_timestamps_in_both_views(self):
        self.turn(self.wal, "unique-summary")
        nodes = self.records(self.wal)
        for options in ([], ["--leaf", str(nodes[-1]["id"])]):
            with self.subTest(options=options):
                outputs = []
                for ts in ("2001-01-03T04:05:06Z", "2031-09-21T12:14:16Z"):
                    self.wal.write_text("".join(json.dumps(dict(n, ts=ts)) + "\n" for n in nodes))
                    outputs.append(self.success("log", self.wal, *options))
                self.assertTrue(all(b"unique-summary" in out for out in outputs))
                # RFC-ASSERT §5.2-16
                self.assertNotEqual(outputs[0], outputs[1], "changing all node timestamps must change the summary")

    # RFC §5.2-17 — 保留有效前缀，在最后一个真实 JSON 节点的每个内部字节位置截断，逐次检查恢复和 fsck。
    def test_every_byte_cut_in_the_final_wal_record_fails_without_mutation(self):
        self.turn(self.wal, '尾行 λ "quoted"\\path\nnext')
        lines = self.wal.read_bytes().splitlines(keepends=True)
        prefix = b"".join(lines[:-1])
        payload = lines[-1].removesuffix(b"\n")
        self.assertEqual(json.loads(payload)["role"], "assistant")
        self.assertIn("尾行".encode(), payload)
        self.request.unlink()
        # Exclude the complete JSON record, its line terminator and the intact preceding prefix.
        for offset in range(1, len(payload)):
            with self.subTest(cut=offset, record_bytes=len(payload)):
                damaged = prefix + payload[:offset]
                self.wal.write_bytes(damaged)
                verify = self.cli("fsck", self.wal)
                resume = self.cli("-q", "-c", self.wal, "case.agent", "--", "recover")
                # RFC-ASSERT §5.2-17
                self.assertEqual((verify.returncode != 0, resume.returncode, self.request.exists(),
                                  self.wal.read_bytes() == damaged), (True, 1, False, True))

    # RFC §5.2-18 — 两条固定种子的操作序列交错选叶、默认续写和跨文件 fork，每轮 Provider 历史与独立模型比对。
    # RFC §5.2-19 — 每次操作均检查非活动 WAL 的字节保持不变；对所有生成的文件执行真实 fsck。
    def test_generated_fork_histories_match_independent_parent_path_model(self):
        for seed in (17, 9407):
            rng = random.Random(seed)
            start = self.root / f"root-{seed}.wal"
            self.assertEqual(self.turn(start, "root-answer"), [])
            # Only ids come from disk. Expected histories derive solely from the operations issued by the test.
            model = {start: {self.records(start)[-1]["id"]: ["root-answer"]}}
            for step in range(1, 19):
                with self.subTest(seed=seed, step=step):
                    src = rng.choice(list(model))
                    latest = next(reversed(model[src]))
                    parent = rng.choice(list(model[src])) if step % 4 else latest
                    expected = model[src][parent]
                    previous = {path: path.read_bytes() for path in model}
                    if step in (3, 7, 12, 16):
                        dest = self.root / f"fork-{seed}-{step}.wal"
                        self.success("fork", src, "--leaf", str(parent), "-o", dest)
                        model[dest] = {}
                        selector = None
                    else:
                        dest = src
                        selector = None if step % 4 == 0 else parent
                    answer = f"seed-{seed}-step-{step}"
                    history = self.turn(dest, answer, selector)
                    # RFC-ASSERT §5.2-18
                    self.assertEqual(history, expected)
                    leaf = self.records(dest)[-1]["id"]
                    model[dest][leaf] = [*expected, answer]
                    # RFC-ASSERT §5.2-19
                    self.assertEqual({path: path.read_bytes() for path in previous if path != dest},
                                     {path: data for path, data in previous.items() if path != dest})
            for path in model:
                # RFC-ASSERT §5.2-19
                self.assertEqual(self.cli("fsck", path).returncode, 0, path.name)
