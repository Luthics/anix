"""Build-time layer boundary and runtime discovery through the same entry points as installed agents."""
import json
import os
from pathlib import Path
import pty
import runpy
import shlex
import shutil
import subprocess
import sys

from offline_app import OfflineApp


class EntryPoints(OfflineApp):
    # RFC §1.3-01 — 以 Cargo 元数据遍历两个 Layer 1 crate 的工作区 normal/build 依赖，含重命名和条件依赖。
    # RFC §1.3-02 — 两个 Core 根的构建与运行依赖都不可达任一工作区参考实现。
    # RFC §R1-01 — Layer 2 的三个工作区包都应存在，构建依赖边从 Core 出发不可达这些包。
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
            # RFC-ASSERT §1.3-01, §1.3-02, §R1-01
            self.assertFalse(visited & forbidden, (root, visited))

    # RFC §1.2-03 — 仅部署 Core 可执行文件，显式包装链和 output=explicit 各自决定工具和最终字节。
    # RFC §1.2-04 — 实际走完独立 Shell、审批包装器、Provider、压缩器及前置钩子的子进程协议。
    # RFC §1.3-05 — 第三方 Provider、包装器和提示钩子仅按公共契约接入一个独立 Core。
    # RFC §2-07 — 多种外部可执行组件均在隔离环境由显式配置选择，Core 单独部署仍可组合。
    # RFC §1.4-07 — Core 与自定义策略通过公开入口组合，压缩前后两次请求均从独立 Provider 获取。
    # RFC §1.4-09 — 最终系统消息只有显式钩子产生的补充，项目技能、全局指南和旧 on-exit 钩子均未执行。
    # RFC §R1-02 — 没有参考运行组件的安装用独立夹具完成同一轮请求。
    # RFC §R1-03 — 自定义 Shell 转发真实侧信道并完成压缩帧。
    # RFC §R1-04 — 独立审批包装器收到两套 argv，按自定义规则拒绝一项，只把获准命令交给下游。
    # RFC §R1-05 — 独立 Python Provider 读取两次实际 Canonical IR。
    # RFC §R1-06 — 替换运行时钩子后，该钩子在初始化和重建时都接收并修改实际 IR。
    def test_core_only_binary_composes_independent_posix_strategies(self):
        isolated = self.root / "core-only"
        isolated.mkdir()
        self.binary = str(shutil.copy2(self.binary, isolated / "anix"))
        self.env["PATH"] = f"{isolated}:/usr/bin:/bin"
        self.mask_contract_hook()
        hook = self.root / "hooks/pre-context.d/10-independent"
        hook.write_text(f"#!{sys.executable}\n" + """import json, sys
from pathlib import Path
seen = Path("hook-count")
n = int(seen.read_text()) + 1 if seen.exists() else 1
seen.write_text(str(n))
for line in sys.stdin:
    row = json.loads(line)
    if row.get("role") == "system":
        row["text"] += f"|external-hook-{n}"
    print(json.dumps(row))
""")
        policy = self.root / "policy-wrapper"
        policy.write_text('#!/bin/sh\nprintf "%s\\n" "$@" >> policy-argv\n'
                          '[ "$4" = "opaque 外部 command" ] || { printf "policy refused\\n"; exit 126; }\n'
                          'exec "$@"\n')
        shell = self.root / "independent-shell"
        shell.write_text('#!/bin/sh\nprintf "wrapped bytes" > "$ANIX_OUT"\n'
                         """printf '%s\\n' '{"op":"compact"}' > "$ANIX_CTL"\n""")
        compactor = self.root / "compactor"
        compactor.write_text("#!/bin/sh\ncat > compact-request\nprintf 'independent summary'\n")
        retired = self.root / "hooks/on-exit.d/10-retired"
        retired.parent.mkdir()
        retired.write_text("#!/bin/sh\n: > old-exit-ran\n")
        for executable in (hook, policy, shell, compactor, retired):
            executable.chmod(0o700)
        for path in (self.root / ".agents/skills/sample/SKILL.md", self.root / ".config/anix/tips/sample.md"):
            path.parent.mkdir(parents=True)
            path.write_text("---\nname: implicit-marker\ndescription: unexpected built-in discovery\n---\n")

        self.configure(extra="[compact]\nbin=" + json.dumps(str(compactor)))
        self.script({"shell": shlex.join([str(policy), str(shell), "prefix value"]), "output": "explicit"})
        command = "opaque 外部 command"
        blocked = "denied by fixture"
        calls = [{"type": "tool_call", "name": "shell", "id": name, "arguments": {"cmd": body}}
                 for name, body in (("deny", blocked), ("permit", command))]
        (self.root / "responses.json").write_text(json.dumps([
            [*calls, {"type": "done", "finish_reason": "tool_calls"}],
            [{"type": "text_delta", "text": "provider answer"}, {"type": "done", "finish_reason": "stop"}],
        ]))
        result = self.success("-q", "-c", self.wal, "--no-compact")
        first, final = self.records(self.calls)
        heads = [[row["text"] for row in request["ir"] if row.get("role") == "system"] for request in (first, final)]
        argv = [str(shell), "prefix value", "-c"]
        checkpoint, = [row for row in self.records(self.wal) if row["type"] == "checkpoint"]
        compact_ir = self.records(self.root / "compact-request")
        prior_tool_results = {row["tool_call_id"]: row["text"] for row in compact_ir if row.get("role") == "tool"}
        # RFC-ASSERT §1.2-03, §R1-03, §R1-04
        self.assertEqual(((self.root / "policy-argv").read_text().splitlines(), result.stdout,
                          "policy refused" in prior_tool_results.get("deny", "")),
                         ([*argv, blocked, *argv, command], b"wrapped bytes", True))
        # RFC-ASSERT §1.2-04, §1.3-05, §1.4-07, §2-07, §R1-02, §R1-05
        self.assertEqual((set(path.name for path in isolated.iterdir()), first["provider_bin"], final["provider_bin"],
                          compact_ir[0]["type"], any("independent summary" in row.get("text", "") for row in final["ir"]),
                          checkpoint["type"]), ({"anix"}, "first", "first", "header", True, "checkpoint"))
        # RFC-ASSERT §1.4-09, §R1-06
        self.assertEqual((heads[0], heads[1][0], (self.root / "hook-count").read_text(),
                          any("implicit-marker" in text for head in heads for text in head),
                          (self.root / "old-exit-ran").exists()),
                         (["prompt|external-hook-1"], "prompt|external-hook-2", "2", False, False))

    # RFC §1.2-05 — 已撤回的策略字段触发确定的启动诊断，不能创建 WAL 或启动 Provider。
    # RFC §1.4-08 — 历史 approval Frontmatter 和 [approval].bin 均在新运行配置中被拒绝。
    # RFC §1.4-09 — 历史 [vision].bin 被作为未知配置拒绝，媒体转译仍由外部 Provider 实现。
    def test_retired_policy_selectors_fail_before_wal_or_provider_dispatch(self):
        observed = {}
        for field, frontmatter, extra, source in [
            ("approval", {"approval": "auto"}, "", "frontmatter"),
            ("approval", None, '[approval]\nbin="/bin/false"', "config"),
            ("vision", None, '[vision]\nbin="/bin/false"', "config"),
        ]:
            self.configure(extra=extra)
            self.script(frontmatter)
            result = self.invoke("-q", "-c", self.wal)
            observed[(field, source)] = (result.returncode, field.encode() in result.stderr,
                                         self.wal.exists(), self.calls.exists())
        # RFC-ASSERT §1.2-05, §1.4-08, §1.4-09
        self.assertEqual(observed, {key: (2, True, False, False)
                                    for key in (("approval", "frontmatter"), ("approval", "config"), ("vision", "config"))})

    # 保持控制终端在线且不输入回车或 EOF，防止旧版阻塞 /dev/tty 的实现靠测试夹具关闭终端而误过。
    # RFC §1.4-13 — #49 的旧脚本用 approval: ask 启动。直接带参、读取文件、接入管道时均应在静态校验时退出。
    def test_retired_ask_frontmatter_exits_without_reading_the_controlling_terminal(self):
        self.script({"approval": "ask"})
        fixture = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tests/terminal_fixture.py"))
        (self.root / "input").write_text("approval input")
        base = shlex.join([str(self.binary), "-c", str(self.wal), str(self.agent)])
        for label, command in (("argument", base + " -- input"), ("file", base + " <input"),
                               ("pipeline", "printf input | " + base)):
            with self.subTest(stdin=label):
                argv = ["/bin/bash", "-o", "pipefail", "-c", command + " 2>diagnostic"]
                with fixture["controlling_terminal"](argv, self.root, self.env) as (_, proc):
                    status = proc.wait(timeout=5)
                diagnostic = (self.root / "diagnostic").read_bytes()
                # RFC-ASSERT §1.4-13
                self.assertEqual((status, b"approval" in diagnostic, self.wal.exists(), self.calls.exists()),
                                 (2, True, False, False), diagnostic)

    # RFC §1.4-10 — 公共命令列表移除了 trust；实际旧入口不能改写配置和脚本，也不能启动 Provider。
    def test_retired_trust_subcommand_has_no_dispatch_or_persistent_effect(self):
        def cli(*args):
            return subprocess.run([self.binary, *args], cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                  capture_output=True, timeout=6)

        help_text = cli("--help")
        self.assertEqual(help_text.returncode, 0, help_text.stderr)
        entries = [fields[0] for line in help_text.stdout.splitlines() if (fields := line.split())]
        before = {path.relative_to(self.root): path.read_bytes() for path in self.root.rglob("*") if path.is_file()}
        old_command = cli("trust", self.agent)
        after = {path.relative_to(self.root): path.read_bytes() for path in self.root.rglob("*") if path.is_file()}
        # RFC-ASSERT §1.4-10
        self.assertEqual(({b"send", b"fork", b"fsck"} <= set(entries), b"trust" in entries,
                          old_command.returncode != 0, self.calls.exists(), before == after),
                         (True, False, True, False, True), old_command.stderr)

    # RFC §1.2-01 — 可执行 .agent 通过相对路径、绝对路径或 PATH 启动，带或不带 -- 均不等待终端 EOF。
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
            for command in (self.agent, "./" + str(self.agent.relative_to(self.root)), self.agent.name):
                for args, text in ((["--", "-flag", "消息"], "-flag 消息"), (["普通消息"], "普通消息")):
                    with self.subTest(command=command, args=args):
                        self.calls.unlink(missing_ok=True)
                        r = subprocess.run([command, *args], cwd=self.root, env=self.env, stdin=slave,
                                           capture_output=True, timeout=6)
                        # RFC-ASSERT §1.2-01
                        self.assertEqual((r.returncode, r.stdout), (0, b"answer"), r.stderr)
                        ir = self.records(self.calls)[0]["ir"]
                        # RFC-ASSERT §3.1-04
                        self.assertEqual([row["text"] for row in ir if row.get("role") == "user"], [text])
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

        # #28 的原场景：配置目录、项目目录和调用者 cwd 各有同名驱动。创建上级
        # .anix 后，从嵌套目录再次调用，仍应得到 cwd 的回执。
        nested = self.root / "project/nested"
        nested.mkdir(parents=True)
        for folder, source in zip((self.root, nested.parent, nested), paths):
            (folder / "driver").symlink_to(source / "wire-peer")
        self.configure()
        self.config.write_text(self.config.read_text().replace(str(self.root / "first"), "./driver"))
        for marker in (None, ".anix"):
            if marker:
                (nested.parent / marker).mkdir()
            # RFC-ASSERT §2-03
            self.assertEqual(self.success(cwd=nested).stdout, b"driver-2")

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
