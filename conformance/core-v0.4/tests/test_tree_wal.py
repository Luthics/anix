"""Observe Tree WAL via the public CLI, the Provider's actual input and the persisted bytes."""
from concurrent.futures import ThreadPoolExecutor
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


def encode_records(rows):
    return b"".join(json.dumps(row, ensure_ascii=False).encode() + b"\n" for row in rows)


def tool_group(after, result_ids):
    node_id = after["id"] + 1
    turn_id = after["turn_id"] + 1
    common = {"type": "message", "ts": after["ts"]}
    request = dict(common, role="assistant", id=node_id, parent_id=after["id"], turn_id=turn_id,
                   tool_calls=[{"id": label, "name": "shell", "arguments": {"cmd": "printf fixture"}}
                               for label in ("a", "b")])
    results = [dict(common, role="tool", id=node_id + offset, parent_id=node_id + offset - 1,
                    turn_id=turn_id + offset, tool_call_id=label, text=f"recorded result {label}")
               for offset, label in enumerate(result_ids, 1)]
    return [request, *results]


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
    # RFC §5.2-15 — 最先落盘的两个节点是初始化和冻结系统提示，根节点省略父指针，系统节点回挂根。
    # RFC §5.2-38 — 首轮冻结节点的文本等于真实 Provider 看到的系统提示，节点 id 刚好为 2。
    # RFC §5.2-39 — fsck 接受真实多分支 WAL；两次显式 log 分别显示所选叶而排除其兄弟。
    def test_interleaved_siblings_replay_only_the_selected_lineage(self):
        self.turn(self.wal, "ROOT")
        initial = self.records(self.wal)
        root, system = initial[:2]
        frozen, = [row["text"] for row in self.records(self.request) if row.get("role") == "system"]
        # RFC-ASSERT §5.2-15, §5.2-38
        self.assertEqual((root["type"], root["id"], "parent_id" in root,
                          system["type"], system["id"], system["parent_id"], system["role"], system["text"]),
                         ("session_init", 1, False, "message", 2, 1, "system", frozen))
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
        checked = self.cli("fsck", self.wal)
        for marker, excluded in [("A2", "B2"), ("B2", "A2")]:
            inspected = self.cli("log", self.wal, "--leaf", str(leaves[marker]))
            # RFC-ASSERT §5.2-39
            self.assertEqual((checked.returncode, inspected.returncode,
                              marker.encode() in inspected.stdout, excluded.encode() in inspected.stdout),
                             (0, 0, True, False), (checked.stderr, inspected.stderr))

    # RFC §5.2-03 — 两级 fork 各只写一个 branch_base。祖先持独占锁期间，孙分支仍按固定节点续跑，fsck 和 log 只读同一祖先。
    # RFC §1.4-06 — 公开工具链创建跨文件分叉并续写，源文件加写锁时也可通过分支读取固定祖先。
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
                # RFC-ASSERT §5.2-03, §1.4-06
                self.assertEqual(self.turn(grand, "GRAND"), ["ROOT", "CHILD"])
                tip = self.records(grand)[-1]["id"]
                grand_prefix = grand.read_bytes()
                self.success("fsck", grand)
                inspected = self.success("log", grand, "--leaf", str(tip))
                # RFC-ASSERT §5.2-03
                self.assertEqual(([label for label in (b"ROOT", b"CHILD", b"GRAND") if label in inspected],
                                  b"PARENT-LATER" in inspected, b"CHILD-LATER" in inspected,
                                  [p.read_bytes() for p in (self.wal, child, grand)]),
                                 ([b"ROOT", b"CHILD", b"GRAND"], False, False, [*before, grand_prefix]))

    # RFC §5.2-03 — 孙 WAL 继承祖辈选中的历史；fsck 与续跑不改写两份祖先文件。
    # RFC §5.2-37 — 在每层增加未知可选字段仍应回放；只把祖先头版本改为 2 时，拒绝派发和继续分叉。
    def test_multifile_replay_preserves_v1_extensions_and_rejects_a_future_ancestor(self):
        child, grand = self.root / "child.wal", self.root / "grand.wal"
        self.turn(self.wal, "from root")
        self.success("fork", self.wal, "-o", child)
        self.turn(child, "from child")
        self.success("fork", child, "-o", grand)
        self.turn(grand, "from grandchild")

        paths = (self.wal, child, grand)
        saved = {}
        for path in paths:
            rows = self.records(path)
            for row in rows:
                row["future_metadata"] = {"source": path.name, "labels": ["扩展", None, 42]}
            saved[path] = encode_records(rows)
            path.write_bytes(saved[path])
        self.success("fsck", grand)
        observed = self.turn(grand, "continued")
        # RFC-ASSERT §5.2-03, §5.2-37
        self.assertEqual((observed, self.wal.read_bytes(), child.read_bytes(), grand.read_bytes().startswith(saved[grand])),
                         (["from root", "from child", "from grandchild"], saved[self.wal], saved[child], True))

        for ancestor in (self.wal, child):
            with self.subTest(future_header=ancestor.name):
                for path, raw in saved.items():
                    path.write_bytes(raw)
                rows = self.records(ancestor)
                rows[0]["ir_version"] = 2
                ancestor.write_bytes(encode_records(rows))
                before = [path.read_bytes() for path in paths]
                self.request.unlink(missing_ok=True)
                destination = self.root / (ancestor.name + ".fork")
                checked = self.cli("fsck", grand)
                forked = self.cli("fork", grand, "-o", destination)
                resumed = self.cli("-q", "-c", grand, "case.agent", "--", "should not be sent")
                # RFC-ASSERT §5.2-37
                self.assertEqual((checked.returncode != 0, forked.returncode != 0, destination.exists(),
                                  resumed.returncode, self.request.exists(), [p.read_bytes() for p in paths]),
                                 (True, True, False, 2, False, before), (checked.stderr, forked.stderr, resumed.stderr))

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

    # RFC §5.2-34 — 健康的文件尾点保持不变，逐次只破坏旧兄弟节点的一项拓扑约束。
    def test_fsck_checks_id_and_parent_constraints_outside_the_active_leaf(self):
        self.turn(self.wal, "ROOT")
        base = self.records(self.wal)[-1]
        prefix = self.wal.read_bytes()
        sibling = {"type": "message", "role": "user", "text": "archived sibling", "ts": base["ts"],
                   "turn_id": base["turn_id"] + 1, "id": base["id"] + 2, "parent_id": base["id"]}
        active = dict(sibling, id=sibling["id"] + 1, text="good active leaf")
        for label, fields, valid in [
            ("valid gap", {}, True),
            ("zero id", {"id": 0}, False),
            ("duplicate id", {"id": base["id"]}, False),
            ("zero parent", {"parent_id": 0}, False),
            ("unknown earlier parent", {"parent_id": base["id"] + 1}, False),
            ("self parent", {"parent_id": sibling["id"]}, False),
            ("forward parent", {"parent_id": active["id"]}, False),
            ("missing parent", {"parent_id": None}, False),
        ]:
            with self.subTest(mutation=label):
                altered = dict(sibling, **fields)
                if altered["parent_id"] is None:
                    del altered["parent_id"]
                raw = prefix + b"".join(json.dumps(row).encode() + b"\n" for row in (altered, active))
                self.wal.write_bytes(raw)
                checked = self.cli("fsck", self.wal)
                # RFC-ASSERT §5.2-34
                self.assertEqual((checked.returncode == 0, self.wal.read_bytes() == raw), (valid, True),
                                 (checked.stdout, checked.stderr))

    # RFC §5.2-48 — 普通 session_init 和跨文件 branch_base 都是无父节点的根；仅给根添加 parent_id 后 fsck 必须失败。
    def test_fsck_rejects_parent_pointers_on_both_root_types(self):
        self.turn(self.wal, "valid root")
        child = self.root / "child.wal"
        self.success("fork", self.wal, "-o", child)
        parent_bytes = self.wal.read_bytes()
        for source in (self.wal, child):
            with self.subTest(source=source.name):
                self.success("fsck", source)
                root, *history = self.records(source)
                self.assertNotIn("parent_id", root)
                raw = encode_records([dict(root, parent_id=root["id"]), *history])
                malformed = self.root / f"bad-{source.name}"
                malformed.write_bytes(raw)
                verdict = self.cli("fsck", malformed)
                # RFC-ASSERT §5.2-48
                self.assertEqual((verdict.returncode != 0, malformed.read_bytes() == raw,
                                  self.wal.read_bytes() == parent_bytes),
                                 (True, True, True), (verdict.stdout, verdict.stderr))

    # RFC §5.2-44 — 全部无 id 的历史文件可续跑；Tree WAL 中间或最后一条缺 id 则须拒绝回放并保留原始字节。
    def test_mixed_wal_does_not_downgrade_to_legacy_on_an_idless_tail(self):
        self.turn(self.wal, "original tree answer")
        seed = self.records(self.wal)
        legacy = self.root / "legacy.wal"

        def without_identity(row):
            return {key: value for key, value in row.items() if key not in ("id", "parent_id")}

        legacy.write_bytes(encode_records(map(without_identity, seed)))
        self.success("fsck", legacy)
        # RFC-ASSERT §5.2-44
        self.assertEqual(self.turn(legacy, "legacy still works"), ["original tree answer"])

        for offset in (1, len(seed) - 1):
            with self.subTest(idless_record=offset):
                records = seed.copy()
                records[offset] = without_identity(records[offset])
                malformed = encode_records(records)
                self.wal.write_bytes(malformed)
                self.request.unlink(missing_ok=True)
                checked = self.cli("fsck", self.wal)
                replayed = self.cli("-q", "-c", self.wal, "case.agent", "--", "must not linearize")
                # RFC-ASSERT §5.2-44
                self.assertEqual((checked.returncode != 0, replayed.returncode != 0,
                                  self.request.exists(), self.wal.read_bytes() == malformed),
                                 (True, True, False, True), (checked.stderr, replayed.stderr))

    # RFC §5.2-42 — 相邻的大整数叶必须各自精确定位；跨文件引用保留整数，原文件按文件级最大 ID 继续单调追加。
    def test_large_node_ids_are_exact_in_explicit_forks_and_appends(self):
        self.turn(self.wal, "shared root")
        prefix = self.wal.read_bytes()
        ancestor = self.records(self.wal)[-1]
        for high in ((1 << 53) + 1, (1 << 64) - 3):
            with self.subTest(high=high):
                shared = dict(type="message", role="user", ts=ancestor["ts"], turn_id=ancestor["turn_id"] + 1,
                              id=high - 2, parent_id=ancestor["id"], text="common question")
                low = high - 1
                distinct = [(low, "lower adjacent leaf"), (high, "upper adjacent leaf")]
                branch = [dict(shared, id=leaf, parent_id=shared["id"], role="assistant",
                               turn_id=shared["turn_id"] + 1, text=text) for leaf, text in distinct]
                original = prefix + encode_records([shared, *branch])
                self.wal.write_bytes(original)
                self.success("fsck", self.wal)
                for leaf, text in distinct:
                    with self.subTest(leaf=leaf):
                        fork = self.root / f"exact-{leaf}.wal"
                        self.success("fork", self.wal, "--leaf", str(leaf), "-o", fork)
                        base, = self.records(fork)
                        history = self.turn(fork, "fork answer")
                        new_ids = [row["id"] for row in self.records(fork)]
                        # RFC-ASSERT §5.2-42
                        self.assertEqual((base["base"], history, new_ids, self.wal.read_bytes()),
                                         (f"{self.wal}#{leaf}", ["shared root", text], [1, 2, 3], original))
                history = self.turn(self.wal, "last in original", low)
                appended = self.records(self.wal)[-2:]
                after = self.cli("fsck", self.wal)
                # RFC-ASSERT §5.2-42
                self.assertEqual((history, self.wal.read_bytes().startswith(original),
                                  [(row["id"], row["parent_id"]) for row in appended], after.returncode),
                                 (["shared root", distinct[0][1]], True, [(high + 1, low), (high + 2, high + 1)], 0),
                                 after.stderr)

    # RFC §5.2-43 — 已用尽文件级 uint64 ID 时，无论默认选叶还是显式选旧叶，都不得复用编号或追加非法记录。
    def test_exhausted_node_ids_do_not_corrupt_a_valid_wal(self):
        self.turn(self.wal, "original ancestor")
        seed = self.records(self.wal)
        raw = self.wal.read_bytes()
        self.turn(self.wal, "last valid id")
        user, assistant = self.records(self.wal)[-2:]
        limit = (1 << 64) - 1
        full = raw + encode_records([dict(user, id=limit - 1), dict(assistant, id=limit, parent_id=limit - 1)])
        self.wal.write_bytes(full)
        self.success("fsck", self.wal)
        child = self.root / "new-id-space.wal"
        self.success("fork", self.wal, "--leaf", str(limit), "-o", child)
        # RFC-ASSERT §5.2-43
        self.assertEqual((self.turn(child, "independent child ID space"), self.wal.read_bytes()),
                         (["original ancestor", "last valid id"], full))

        for selection in ([], ["--leaf", str(seed[-1]["id"])]):
            with self.subTest(selection=selection):
                self.wal.write_bytes(full)
                self.request.unlink(missing_ok=True)
                result = self.cli("-q", "-c", self.wal, *selection, "case.agent", "--", "no larger ID exists")
                remains_valid = self.cli("fsck", self.wal)
                # RFC-ASSERT §5.2-43
                self.assertEqual((result.returncode != 0, self.wal.read_bytes() == full, remains_valid.returncode),
                                 (True, True, 0), (result.stderr, remains_valid.stderr, self.request.exists()))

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
    # RFC §5.2-36 — 实际被中断的 WAL 在默认续跑时将首个新节点回挂到最后闭合节点，并保持原字节。
    # RFC §5.3-01 — 第一个工具已落盘、第二个正在运行时发送 SIGINT，进程退出 130。
    # RFC §8.4-01 — cycle_end 与 run_end 的 leaf_id 应能直接交给下一次 --leaf 续跑。
    # RFC §1.3-04 — 外部控制进程只读公开 Trace 取得最后叶子，再以 --leaf 续跑且不会带入半轮结果。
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
        # RFC-ASSERT §8.4-01, §1.3-04
        self.assertEqual(self.turn(self.wal, "RESUMED", ends[-1]["leaf_id"]), ["PREVIOUS"])
        # RFC-ASSERT §5.2-07
        self.assertFalse(any(r.get("role") == "tool" or r.get("tool_calls") for r in self.records(self.request)))
        reopened = self.root / "default-resume.wal"
        reopened.write_bytes(before)
        replayed = self.turn(reopened, "DEFAULT RESUME")
        persisted = reopened.read_bytes()
        new_input = json.loads(persisted[len(before):].splitlines()[0])
        reopened_ir = self.records(self.request)
        # RFC-ASSERT §5.2-36
        self.assertEqual((replayed, persisted.startswith(before), new_input["parent_id"],
                          any(row.get("tool_calls") or row.get("role") == "tool" for row in reopened_ir)),
                         (["PREVIOUS"], True, closed, False))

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

    # RFC §5.2-21 — 通过相对软链 fork 后，首行使用带 # 的 UTF-8 源绝对路径及选定叶子；删除软链后仍可回放。
    def test_fork_persists_an_absolute_reference_to_the_selected_leaf(self):
        source = self.root / "项目 #parent# 旧.wal"
        self.turn(source, "PINNED")
        leaf = self.records(source)[-1]["id"]
        self.turn(source, "NEWER")
        prefix = source.read_bytes()
        alias = self.root / "source-alias"
        alias.symlink_to(source.name)
        child = self.root / "child branch"
        self.success("fork", alias.name, "--leaf", str(leaf), "-o", child.name)
        base, = self.records(child)
        alias.unlink()
        # RFC-ASSERT §5.2-21
        self.assertEqual((base["type"], base["id"], base["ir_version"], base.get("parent_id"), base["base"],
                          self.turn(child, "BRANCHED"), source.read_bytes()),
                         ("branch_base", 1, 1, None, f"{source}#{leaf}", ["PINNED"], prefix))

    # RFC §5.2-22 — 自引用、双文件环、软链回指和非法引用不得卡住验证、选叶检视、续跑或另建分叉。
    def test_branch_base_cycles_and_broken_targets_fail_without_mutation(self):
        self.turn(self.wal, "ROOT")
        leaf = self.records(self.wal)[-1]["id"]
        parent_bytes = self.wal.read_bytes()
        left, right = self.root / "left.wal", self.root / "right.wal"
        self.success("fork", self.wal, "-o", left)
        base, = self.records(left)
        dest = self.root / "must-not-be-created"
        alias = self.root / "left-alias"
        alias.symlink_to(left.name)
        self.request.unlink()
        cases = {
            "self": f"{left}#1",
            "two-files": f"{right}#1",
            "symlink": f"{alias}#1",
            "missing-file": f"{self.root / 'absent'}#1",
            "missing-leaf": f"{self.wal}#{leaf + 50}",
            "zero-leaf": f"{self.wal}#0",
            "missing-separator": str(self.wal),
        }
        for name, ref in cases.items():
            with self.subTest(kind=name):
                for path, value in ((left, ref), (right, f"{left}#1")):
                    path.write_text(json.dumps(dict(base, base=value)) + "\n")
                originals = [file.read_bytes() for file in (left, right)]
                verify = self.cli("fsck", left)
                inspect = self.cli("log", left, "--leaf", "1")
                reopen = self.cli("-q", "-c", left, "case.agent", "--", "unreachable")
                fork = self.cli("fork", left, "-o", dest)
                # RFC-ASSERT §5.2-22
                self.assertEqual(([proc.returncode > 0 for proc in (verify, inspect, reopen, fork)],
                                  self.request.exists(), dest.exists(), [file.read_bytes() for file in (left, right)],
                                  self.wal.read_bytes()),
                                 ([True] * 4, False, False, originals, parent_bytes))

    # RFC §5.2-47 — 子文件引用的是祖先较早的合法叶；祖先尾行损坏仍阻止 fsck、选叶检视、回放与二次 fork。
    def test_corrupt_parent_tail_stops_existing_child_and_new_fork_without_writes(self):
        self.turn(self.wal, "pinned parent")
        pinned = self.records(self.wal)[-1]["id"]
        child = self.root / "existing child.wal"
        self.success("fork", self.wal, "--leaf", str(pinned), "-o", child)
        self.turn(child, "valid child")
        tip = self.records(child)[-1]["id"]
        self.turn(self.wal, "later parent sibling")
        parent_bytes, child_bytes = self.wal.read_bytes(), child.read_bytes()
        extra = self.root / "no fork of broken lineage.wal"
        self.request.unlink(missing_ok=True)
        for tail in (b'{"type":', b"\xff\n"):
            with self.subTest(tail=tail):
                damaged = parent_bytes + tail
                self.wal.write_bytes(damaged)
                verification = self.cli("fsck", child)
                inspection = self.cli("log", child, "--leaf", str(tip))
                replay = self.cli("-q", "-c", child, "case.agent", "--", "must not run")
                fork = self.cli("fork", child, "--leaf", str(tip), "-o", extra)
                # RFC-ASSERT §5.2-47
                self.assertEqual(([p.returncode for p in (verification, inspection, replay, fork)],
                                  self.request.exists(), extra.exists(), self.wal.read_bytes(), child.read_bytes()),
                                 ([1, 1, 1, 1], False, False, damaged, child_bytes),
                                 [p.stderr for p in (verification, inspection, replay, fork)])
        self.wal.write_bytes(parent_bytes)
        self.success("fsck", child)
        # RFC-ASSERT §5.2-47
        self.assertEqual((self.turn(child, "continued child"), self.wal.read_bytes()),
                         (["pinned parent", "valid child"], parent_bytes))

    # RFC §5.2-45 — fork 的显式叶子和启动一致，拒绝缺号、分节头、线性历史和未闭合工具请求，不创建输出目录。
    def test_fork_rejects_non_branchable_leaves_before_creating_a_destination(self):
        self.turn(self.wal, "last closed message")
        valid = self.wal.read_bytes()
        root, *history = self.records(self.wal)
        closed = history[-1]
        linear = self.root / "legacy.wal"
        linear.write_bytes(encode_records({k: v for k, v in r.items() if k not in ("id", "parent_id")}
                                          for r in (root, *history)))
        section = self.root / "checkpoint.wal"
        checkpoint = dict(root, type="checkpoint", id=closed["id"] + 1, parent_id=closed["id"],
                          turn_id=closed["turn_id"] + 1)
        section.write_bytes(valid + encode_records([checkpoint]))
        unfinished = dict(type="message", id=closed["id"] + 1, parent_id=closed["id"], ts=closed["ts"],
                          turn_id=closed["turn_id"] + 1, role="assistant",
                          tool_calls=[{"id": "pending", "name": "shell", "arguments": {"cmd": "printf pending"}}])
        self.wal.write_bytes(valid + encode_records([unfinished]))
        forbidden = self.root / "must not exist" / "branch.wal"
        selections = [(self.wal, 0), (self.wal, root["id"]), (self.wal, unfinished["id"] + 1),
                      (self.wal, unfinished["id"]), (section, checkpoint["id"]), (linear, closed["id"])]
        for source, leaf in selections:
            with self.subTest(source=source.name, leaf=leaf):
                before = source.read_bytes()
                result = self.cli("fork", source, "--leaf", str(leaf), "-o", forbidden)
                # RFC-ASSERT §5.2-45
                self.assertEqual((result.returncode, forbidden.parent.exists(), source.read_bytes()),
                                 (2, False, before), result.stderr)
        happy = self.root / "closed branch.wal"
        self.success("fork", self.wal, "--leaf", str(closed["id"]), "-o", happy)
        # RFC-ASSERT §5.2-45
        self.assertEqual(self.turn(happy, "child answer"), ["last closed message"])

    # RFC §5.2-46 — fork 只能创建新 WAL。已存在的文件、目录、软链与硬链接目标都保持原样。
    def test_fork_refuses_occupied_destinations_and_preserves_links_and_bytes(self):
        self.turn(self.wal, "safe source")
        original = self.wal.read_bytes()
        ordinary = self.root / "occupied.wal"
        ordinary.write_bytes(b"independent file\n")
        alias = self.root / "source symlink"
        alias.symlink_to(self.wal.name)
        hardlink = self.root / "source hardlink"
        os.link(self.wal, hardlink)
        dangling = self.root / "dangling symlink"
        absent = self.root / "missing link target"
        dangling.symlink_to(absent.name)
        directory = self.root / "existing directory"
        directory.mkdir()
        marker = directory / "keep"
        marker.write_bytes(b"keep\n")
        verdicts = [self.cli("fork", self.wal, "-o", target)
                    for target in (self.wal, ordinary, alias, hardlink, dangling, directory)]
        # RFC-ASSERT §5.2-46
        self.assertEqual(([p.returncode != 0 for p in verdicts], self.wal.read_bytes(), ordinary.read_bytes(),
                          alias.is_symlink(), os.readlink(alias), hardlink.samefile(self.wal),
                          dangling.is_symlink(), os.readlink(dangling), absent.exists(),
                          sorted(p.name for p in directory.iterdir()), marker.read_bytes()),
                         ([True] * 6, original, b"independent file\n", True, self.wal.name, True,
                          True, absent.name, False, ["keep"], b"keep\n"),
                         [p.stderr for p in verdicts])

    # RFC §5.2-23 — 多个进程向同一输出 fork 时仅成功一次；新的独立目标均可续跑，源 WAL 保持原样。
    def test_concurrent_forks_create_one_complete_file_per_destination(self):
        self.turn(self.wal, "ROOT")
        leaf = self.records(self.wal)[-1]["id"]
        prefix = self.wal.read_bytes()
        shared = self.root / "shared.wal"
        siblings = [self.root / f"sibling-{n}.wal" for n in range(4)]
        destinations = [shared] * 6 + siblings
        with ThreadPoolExecutor(max_workers=len(destinations)) as pool:
            codes = list(pool.map(lambda path: self.cli("fork", self.wal, "-o", path).returncode, destinations))
        # RFC-ASSERT §5.2-23
        self.assertEqual((codes[:6].count(0), codes[6:]), (1, [0] * len(siblings)))
        for dest in (shared, *siblings):
            with self.subTest(dest=dest.name):
                base, = self.records(dest)
                # RFC-ASSERT §5.2-23
                self.assertEqual((base["base"], self.cli("fsck", dest).returncode, self.turn(dest, dest.stem),
                                  self.wal.read_bytes()), (f"{self.wal}#{leaf}", 0, ["ROOT"], prefix))

    # RFC §5.2-24 — fsck 全量检验旧分支上的工具调用，不能因 EOF 位于合法兄弟节点而接受错配的工具结果。
    def test_fsck_checks_tool_call_pairing_outside_the_active_leaf(self):
        self.turn(self.wal, "ROOT")
        initial = self.records(self.wal)
        leaf = initial[-1]["id"]
        common = {"type": "message", "ts": initial[-1]["ts"], "turn_id": initial[-1]["turn_id"] + 1}
        request = dict(common, id=leaf + 1, parent_id=leaf, role="assistant",
                       tool_calls=[{"id": "original", "name": "shell", "arguments": {"cmd": "printf fixture"}}])
        healthy_sibling = dict(common, id=leaf + 3, parent_id=leaf, role="user", text="active sibling")
        for call_id in ("original", "unrelated"):
            with self.subTest(tool_result_id=call_id):
                response = dict(common, id=leaf + 2, parent_id=request["id"], role="tool",
                                tool_call_id=call_id, text="fixture result")
                raw = "".join(json.dumps(row) + "\n" for row in [*initial, request, response, healthy_sibling]).encode()
                self.wal.write_bytes(raw)
                explicit = self.cli("log", self.wal, "--leaf", str(response["id"]))
                self.assertEqual(explicit.returncode == 0, call_id == "original", explicit.stderr)
                result = self.cli("fsck", self.wal)
                # RFC-ASSERT §5.2-24
                self.assertEqual((result.returncode == 0, self.wal.read_bytes() == raw), (call_id == "original", True),
                                 (result.stdout, result.stderr))

    # RFC §5.2-58 — 对旧线性 WAL 校验完整、缺失、重复及游离工具结果；普通默认回放仍可丢弃末尾未闭合组。
    def test_fsck_checks_legacy_tool_closure_before_default_recovery_prunes_it(self):
        self.turn(self.wal, "old linear answer")
        initial = self.records(self.wal)

        def legacy(rows):
            return encode_records({k: v for k, v in row.items() if k not in ("id", "parent_id")} for row in rows)

        groups = [tool_group(initial[-1], ids) for ids in (("a", "b"), ("a",), ("a", "a", "b"), ("foreign",))]
        cases = [("closed", groups[0], True), ("missing result", groups[1], False),
                 ("repeated result", groups[2], False), ("orphan result", groups[3][1:], False)]
        for label, suffix, valid in cases:
            with self.subTest(group=label):
                raw = legacy([*initial, *suffix])
                self.wal.write_bytes(raw)
                checked = self.cli("fsck", self.wal)
                # RFC-ASSERT §5.2-58
                self.assertEqual((checked.returncode == 0, self.wal.read_bytes()), (valid, raw),
                                 (checked.stdout, checked.stderr))

        incomplete = legacy([*initial, *groups[1]])
        self.wal.write_bytes(incomplete)
        recovered = self.turn(self.wal, "linear recovery succeeded")
        # RFC-ASSERT §5.2-58
        self.assertEqual((recovered, self.wal.read_bytes().startswith(incomplete),
                          any(r.get("tool_calls") or r.get("role") == "tool" for r in self.records(self.request))),
                         (["old linear answer"], True, False))

    # RFC §5.2-59 — 同一活跃工具组分别从 fsck、log、fork 和续跑入口验证，重复、缺失、额外结果不可绕过闭合约束。
    def test_explicit_tool_leaves_have_consistent_verdicts_across_wal_commands(self):
        self.turn(self.wal, "closed ancestor")
        original = self.wal.read_bytes()
        closed = self.records(self.wal)[-1]
        for label, ids, valid in (("paired", ("a", "b"), True), ("incomplete", ("a",), False),
                                  ("duplicate", ("a", "a", "b"), False), ("extra", ("a", "b", "spare"), False)):
            with self.subTest(group=label):
                group = tool_group(closed, ids)
                raw = original + encode_records(group)
                self.wal.write_bytes(raw)
                self.request.unlink(missing_ok=True)
                leaf = str(group[-1]["id"])
                destination = self.root / f"fork-{label}.wal"
                checked = self.cli("fsck", self.wal)
                inspected = self.cli("log", self.wal, "--leaf", leaf)
                forked = self.cli("fork", self.wal, "--leaf", leaf, "-o", destination)
                pinned = self.records(destination)[0]["base"] if destination.exists() else None
                read_only = self.wal.read_bytes() == raw and not self.request.exists()
                resumed = self.cli("-q", "-c", self.wal, "--leaf", leaf, "case.agent", "--", "selected input")
                captured = self.records(self.request) if self.request.exists() else []
                actual_tools = [r["tool_call_id"] for r in captured if r.get("role") == "tool"]
                codes = [p.returncode for p in (checked, inspected, forked, resumed)]
                persisted = self.wal.read_bytes()
                preserved = persisted.startswith(raw) and len(persisted) > len(raw) if valid else persisted == raw
                # RFC-ASSERT §5.2-59
                self.assertEqual((codes, read_only, pinned, actual_tools, self.request.exists(), preserved),
                                 ([0, 0, 0, 0], True, f"{self.wal}#{leaf}", list(ids), True, True) if valid else
                                 ([1, 2, 2, 2], True, None, [], False, True),
                                 [p.stderr for p in (checked, inspected, forked, resumed)])
                if not valid:
                    # The older closed leaf remains a valid selection of this same file.
                    older = self.success("log", self.wal, "--leaf", str(closed["id"]))
                    # RFC-ASSERT §5.2-59
                    self.assertEqual((b"closed ancestor" in older, b"recorded result" in older, self.wal.read_bytes()),
                                     (True, False, raw))

    # RFC §5.2-25 — 改变实际 Shell 和 fd 1 契约，仅沿选中叶子追加一次 runtime_update，冻结提示和兄弟分支保持独立。
    def test_config_drift_appends_once_to_the_selected_wal_lineage(self):
        self.turn(self.wal, "ROOT")
        initial = self.records(self.wal)
        leaf = initial[-1]["id"]
        prefix = self.wal.read_bytes()
        frozen, = [row["text"] for row in self.records(self.request) if row.get("role") == "system"]
        (self.root / "case.agent").write_text("changed script does not replace the frozen prompt")
        for expected_input in ("first drift", "same configuration"):
            self.success("-q", "-c", self.wal, "-o", "none", "--shell", "/bin/sh", "case.agent", "--", expected_input)
            updates = [row for row in self.records(self.wal) if row["type"] == "runtime_update"]
            update, = updates
            ir = self.records(self.request)
            # RFC-ASSERT §5.2-25
            self.assertEqual((update["parent_id"], update["config"]["output"], update["config"]["shell"],
                              [row["text"] for row in ir if row.get("role") == "system"], ir[-1]["text"],
                              self.wal.read_bytes().startswith(prefix)),
                             (leaf, "none", "/bin/sh", [frozen, f'<runtime_update>{update["content"]}</runtime_update>'],
                              expected_input, True))
        self.assertEqual(self.turn(self.wal, "SIBLING", leaf), ["ROOT"])
        # RFC-ASSERT §5.2-25
        self.assertEqual([row["text"] for row in self.records(self.request) if row.get("role") == "system"], [frozen])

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

    # RFC §3.4-30 — 对不存在和存在但为空的上下文分别选叶；两者都退出 2，并保留路径原始状态。
    def test_invalid_leaf_does_not_create_missing_wal_or_change_an_empty_one(self):
        missing, empty = self.root / "missing.wal", self.root / "empty.wal"
        empty.touch(mode=0o600)
        for path, expected in ((empty, b""), (missing, None)):
            with self.subTest(path=path.name):
                result = self.cli("-q", "-c", path, "--leaf", "1", "case.agent", "--", "resume")
                disk = path.read_bytes() if path.exists() else None
                # RFC-ASSERT §3.4-30
                self.assertEqual((result.returncode, self.request.exists(), disk), (2, False, expected), result.stderr)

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

    # RFC §5.2-60 — 固定检查点之后的选支文本和节点 ID，仅改其被遮蔽的父 ID。全树和链路摘要都应反映该变化。
    def test_leaf_log_reports_the_parent_behind_the_checkpoint_boundary(self):
        self.turn(self.wal, "old hidden answer")
        root, system, _, closed = self.records(self.wal)
        prefix = self.wal.read_bytes()
        tip = 8103
        views = []
        for anchor in (8001, 8007):
            turn = closed["turn_id"] + 1
            checkpoint = dict(root, type="checkpoint", id=anchor, parent_id=closed["id"], turn_id=turn)
            frozen = dict(system, id=tip - 1, parent_id=anchor, text="visible frozen prompt", turn_id=turn)
            summary = dict(type="message", role="user", id=tip, parent_id=tip - 1, turn_id=turn + 1,
                           ts=root["ts"], text="visible checkpoint summary")
            raw = prefix + encode_records([checkpoint, frozen, summary])
            self.wal.write_bytes(raw)
            self.success("fsck", self.wal)
            views.append((self.success("log", self.wal), self.success("log", self.wal, "--leaf", str(tip))))
            # RFC-ASSERT §5.2-60
            self.assertEqual((b"visible frozen prompt" in views[-1][1], b"visible checkpoint summary" in views[-1][1],
                              self.wal.read_bytes()), (True, True, raw))
        # RFC-ASSERT §5.2-60
        self.assertNotEqual(views[0][0], views[1][0], "the full tree must reflect the changed parent")
        # RFC-ASSERT §5.2-60
        self.assertNotEqual(views[0][1], views[1][1], "the selected lineage must reflect the changed parent")

    # RFC §5.2-57 — 末尾 JSON 完整时分别给出 LF、CRLF、无换行与仅 CR。获准续写须保留前缀且新文件仍通过 fsck。
    def test_resuming_a_complete_final_record_preserves_jsonl_framing(self):
        self.turn(self.wal, "完整 EOF 记录 λ")
        source = self.wal.read_bytes()
        for label, raw, terminated in (("LF", source, True), ("CRLF", source.replace(b"\n", b"\r\n"), True),
                                       ("no delimiter", source[:-1], False), ("bare CR", source[:-1] + b"\r", False)):
            with self.subTest(ending=label):
                self.wal.write_bytes(raw)
                self.request.unlink(missing_ok=True)
                before = self.cli("fsck", self.wal)
                resumed = self.cli("-q", "-c", self.wal, "case.agent", "--", "next input")
                after = self.cli("fsck", self.wal)
                persisted = self.wal.read_bytes()
                history = self.records(self.request) if self.request.exists() else []
                retained = [r["text"] for r in history if r.get("role") == "assistant"]
                complete = (resumed.returncode, after.returncode, self.request.exists(),
                            retained, persisted.startswith(raw), len(persisted) > len(raw))
                recovered = (not terminated or before.returncode == 0) and complete == (0, 0, True, ["完整 EOF 记录 λ"], True, True)
                rejected = resumed.returncode == 1 and not history and persisted == raw
                # RFC-ASSERT §5.2-57
                self.assertTrue(recovered or (not terminated and rejected),
                                (before.returncode, complete, resumed.stderr, after.stderr))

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
    # RFC §3.1-13 — 混合默认续写与显式 --leaf，逐轮对照独立模型给出的祖先历史。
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
                    # RFC-ASSERT §5.2-18, §3.1-13
                    self.assertEqual(history, expected)
                    leaf = self.records(dest)[-1]["id"]
                    model[dest][leaf] = [*expected, answer]
                    # RFC-ASSERT §5.2-19
                    self.assertEqual({path: path.read_bytes() for path in previous if path != dest},
                                     {path: data for path, data in previous.items() if path != dest})
            for path in model:
                # RFC-ASSERT §5.2-19
                self.assertEqual(self.cli("fsck", path).returncode, 0, path.name)
