"""Build-time layer boundary and runtime discovery through the same entry points as installed agents."""
import json
import os
from pathlib import Path
import pty
import shlex
import subprocess

from offline_app import OfflineApp


class EntryPoints(OfflineApp):
    # RFC §1.3-01 — 以 Cargo 元数据遍历两个 Layer 1 crate 的工作区 normal/build 依赖，含重命名和条件依赖。
    def test_layer_one_cannot_reach_reference_runtime_crates(self):
        app = os.environ["ANIX_RFC_APPLICATION"]
        raw = subprocess.check_output(["cargo", "metadata", "--no-deps", "--offline", "--locked",
                                       "--format-version=1"], cwd=app, timeout=20)
        pkgs = {p["name"]: p for p in json.loads(raw)["packages"]}
        allowed_roots = {"anix-core", "anix-proto"}
        forbidden = {"msh", "anix-providers", "anix-tools"}
        self.assertTrue((allowed_roots | forbidden) <= pkgs.keys())
        for root in sorted(allowed_roots):
            visited = set()
            todo = [root]
            while todo:
                name = todo.pop()
                if name in visited:
                    continue
                visited.add(name)
                todo.extend(d["name"] for d in pkgs[name]["dependencies"]
                            if d["kind"] != "dev" and d["name"] in pkgs)
            # RFC-ASSERT §1.3-01
            self.assertFalse(visited & forbidden, (root, visited))

    # RFC §1.2-01 — 将可执行的 .agent 放进 PATH，经真实内核 shebang 调用 anix，保持终端打开直到返回。
    # RFC §3.1-04 — 对比直接绝对路径和 PATH 搜索，两者都保留 -- 后的前导连字符和 Unicode 参数。
    def test_executable_agent_by_path_and_name_with_live_tty(self):
        bindir = self.root / "bin"
        bindir.mkdir()
        (bindir / "anix").symlink_to(self.binary)
        self.agent.write_text("#!/usr/bin/env anix\n第一行提示\n")
        self.agent.chmod(0o700)
        self.env["PATH"] = f"{self.agent.parent}:{bindir}:/usr/bin:/bin"
        master, slave = pty.openpty()
        try:
            for command in (self.agent, self.agent.name):
                self.calls.unlink(missing_ok=True)
                r = subprocess.run([command, "--", "-flag", "消息"], cwd=self.root, env=self.env, stdin=slave,
                                   capture_output=True, timeout=6)
                # RFC-ASSERT §1.2-01
                self.assertEqual((r.returncode, r.stdout), (0, b"answer"), r.stderr)
                ir = self.records(self.calls)[0]["ir"]
                # RFC-ASSERT §3.1-04
                self.assertEqual([row["text"] for row in ir if row.get("role") == "user"], ["-flag 消息"])
        finally:
            os.close(slave)
            os.close(master)

    # RFC §2-02 — 裸 Provider 名先匹配 PATH 中首个可执行文件，跳过无 +x 项，最后回退私有 libexec。
    # RFC §2-03 — 值中出现 / 时，相对 cwd、前导 ~/ 与绝对路径逐个解析；同名 PATH 对手不应抢占。
    def test_component_path_search_and_slash_resolution_select_the_real_executable(self):
        paths = [self.root / "one", self.root / "two", self.root / ".local/libexec/anix"]
        for i, folder in enumerate(paths):
            folder.mkdir(parents=True)
            binary = folder / "wire-peer"
            binary.write_text("#!/bin/sh\ncat >/dev/null\n" + "printf '%s\\n' " +
                              f"""'{{"type":"text_delta","text":"driver-{i}"}}' """ +
                              """'{"type":"done","finish_reason":"stop"}'\n""")
            binary.chmod(0o700)
        self.env["PATH"] = f"{paths[0]}:{paths[1]}:/usr/bin:/bin"
        for enabled, expected in [(0o700, 0), (0o600, 1)]:
            (paths[0] / "wire-peer").chmod(enabled)
            self.config.write_text(self.config.read_text().replace(str(self.root / "first"), "wire-peer"))
            # RFC-ASSERT §2-02
            self.assertEqual(self.success().stdout, f"driver-{expected}".encode())
        (paths[1] / "wire-peer").chmod(0o600)
        # RFC-ASSERT §2-02
        self.assertEqual(self.success().stdout, b"driver-2")
        (paths[0] / "wire-peer").chmod(0o700)
        (paths[1] / "wire-peer").chmod(0o700)
        for path in ("two/wire-peer", "~/two/wire-peer", str(paths[1] / "wire-peer")):
            self.configure()
            self.config.write_text(self.config.read_text().replace(str(self.root / "first"), path))
            # RFC-ASSERT §2-03
            self.assertEqual(self.success().stdout, b"driver-1")

    # RFC §2-05 — Shell 首词和外部压缩器都必须从同一规则选择真实可执行文件，分别观察工具结果与下一次请求。
    # RFC §2-06 — 同一套独立 POSIX 组件可通过公开配置替换发行包的 Shell 与摘要器，Provider 仍交付两轮结果。
    def test_alternate_shell_and_compactor_follow_the_same_component_resolution(self):
        name = "rfc-component"
        folders = [self.root / "first path", self.root / "second path", self.root / ".local/libexec/anix"]
        for folder, label in zip(folders, ("first", "second", "private")):
            folder.mkdir(parents=True)
            candidate = folder / name
            candidate.write_text("#!/bin/sh\n"
                                 'if [ "$#" -gt 0 ]; then\n'
                                 f'  printf "shell-{label}|%s|%s|%s" "$1" "$2" "$3"\n'
                                 "else\n"
                                 "  cat > compact-request\n"
                                 f"  printf 'summary-{label}'\n"
                                 "fi\n")
            candidate.chmod(0o700)
        self.env["PATH"] = ":".join(map(str, [*folders[:2], "/usr/bin", "/bin"]))
        frames = [[{"type": "tool_call", "name": "shell", "id": "resolve", "arguments": {"cmd": "body words"}},
                   {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "after shell"}, {"type": "done", "finish_reason": "stop"}]]
        responses = self.root / "responses.json"
        compact_request = self.root / "compact-request"
        direct = folders[1] / name
        for selector, modes, source in [
            (name, (0o700, 0o700), "first"),
            (name, (0o600, 0o700), "second"),
            (name, (0o600, 0o600), "private"),
            (str(direct.relative_to(self.root)), (0o700, 0o700), "second"),
            ("~/" + str(direct.relative_to(self.root)), (0o700, 0o700), "second"),
            (str(direct), (0o700, 0o700), "second"),
        ]:
            with self.subTest(selector=selector, modes=modes):
                for folder, mode in zip(folders, modes):
                    (folder / name).chmod(mode)
                self.script({"shell": shlex.join([selector, "prefix one"])})
                responses.write_text(json.dumps(frames))
                outgoing = self.success("-q", "--no-compact")
                tool, = [row for row in self.records(self.calls)[-1]["ir"] if row.get("role") == "tool"]
                # RFC-ASSERT §2-05, §2-06
                self.assertEqual((tool["text"].splitlines()[-1], outgoing.stdout),
                                 (f"shell-{source}|prefix one|-c|body words", b"after shell"))

                responses.unlink()
                compact_request.unlink(missing_ok=True)
                self.script({"shell": "none"})
                self.configure(extra="[compact]\nbin=" + json.dumps(selector))
                outgoing = self.success("-q", "--compact-threshold", "1", args=("compact this prompt",))
                request, = self.records(self.calls)
                compact_input = self.records(compact_request)
                # RFC-ASSERT §2-05, §2-06
                self.assertEqual((any(f"summary-{source}" in row.get("text", "") for row in request["ir"]),
                                  any(row.get("text") == "compact this prompt" for row in compact_input),
                                  outgoing.stdout), (True, True, b"answer"))

    # RFC §3.4-07 — 合并完成后拒绝无工具配 explicit、找不到或不可执行的 shell、缺少上下文的 leaf 及 leaf=0。
    # RFC §3.4-24 — 找不到的路径与确实存在但缺少执行权限的 Shell 均在打开 WAL 前拒绝。
    def test_static_combinations_fail_before_wal_or_driver_use(self):
        missing = self.root / "missing"
        ordinary = self.root / "plain-file"
        ordinary.touch(mode=0o600)
        for options in (["-c", self.wal, "-o", "explicit", "--shell", "none"],
                        ["--leaf", "1"], ["-c", self.wal, "--leaf", "0"]):
            with self.subTest(options=options):
                r = self.invoke(*options)
                # RFC-ASSERT §3.4-07
                self.assertEqual((r.returncode, bool(r.stderr), self.wal.exists(), self.calls.exists()),
                                 (2, True, False, False))
        for invalid in (missing, ordinary):
            with self.subTest(shell=invalid):
                r = self.invoke("-c", self.wal, "--shell", invalid)
                # RFC-ASSERT §3.4-07, §3.4-24
                self.assertEqual((r.returncode, bool(r.stderr), self.wal.exists(), self.calls.exists()),
                                 (2, True, False, False), r.stderr)

    # RFC §3.4-22 — 非法 output、stderr 和 tool_name 各自返回 2，现有 WAL 的字节不变且 Provider 未启动。
    def test_invalid_frontmatter_enums_and_tool_name_leave_existing_wal_untouched(self):
        self.success("-c", self.wal)
        original = self.wal.read_bytes()
        for field, invalid in (("output", "unknown"), ("stderr", "verbose"), ("tool_name", "dot.forbidden")):
            with self.subTest(field=field):
                self.script({"shell": "/bin/sh", field: invalid})
                r = self.invoke("-c", self.wal)
                # RFC-ASSERT §3.4-22
                self.assertEqual((r.returncode, r.stdout, bool(r.stderr), self.wal.read_bytes(), self.calls.exists()),
                                 (2, b"", True, original, False), r.stderr)

    # RFC §3.4-23 — Frontmatter 的 explicit 与可调用 Shell 原本有效；来自 CLI 或环境的 none 使最终配置非法。
    def test_explicit_and_none_conflict_is_checked_after_config_merge(self):
        self.script({"output": "explicit", "shell": "/bin/sh"})
        self.success("-c", self.wal)
        original = self.wal.read_bytes()
        r = self.invoke("-c", self.wal, "--shell", "none")
        # RFC-ASSERT §3.4-23
        self.assertEqual((r.returncode, bool(r.stderr), self.wal.read_bytes(), self.calls.exists()),
                         (2, True, original, False), r.stderr)
        self.env["ANIX_SHELL"] = "none"
        unopened = self.root / "unopened.wal"
        r = self.invoke("-c", unopened)
        # RFC-ASSERT §3.4-23
        self.assertEqual((r.returncode, bool(r.stderr), unopened.exists(), self.calls.exists()),
                         (2, True, False, False), r.stderr)

    # RFC §3.4-08 — 两项静态警告均写 stderr 并允许推理；把声明改为匹配配置后警告消失。
    def test_static_warnings_do_not_abort_dispatch(self):
        for output, shell, prompt, expected in [("none", "none", "simple", True),
                                                ("reply", "/bin/sh", "write to ANIX_OUT", True),
                                                ("explicit", "/bin/sh", "write to ANIX_OUT", False)]:
            with self.subTest(output=output, shell=shell):
                self.script({"shell": shell, "output": output}, prompt)
                r = self.invoke()
                # RFC-ASSERT §3.4-08
                self.assertEqual((r.returncode, b"warning" in r.stderr.lower(), self.calls.exists()),
                                 (0, expected, True), r.stderr)
