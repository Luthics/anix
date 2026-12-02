"""Observe installed Layer 2 pre-context transforms in a real Core request."""
import os
from pathlib import Path
import re
import subprocess
from xml.etree import ElementTree

from offline_app import OfflineApp


HOOKS = ("10-agents-md", "15-memory", "20-skills", "30-tips")
BUILTIN_GUIDES = (
    "how-to-background.md", "how-to-goal.md", "how-to-loop.md", "how-to-mcp.md",
    "how-to-runtime.md", "how-to-sub-agent.md",
)


def put(path, content):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content.encode() if isinstance(content, str) else content)
    return path


def block(text, tag):
    start = text.index(f"<{tag}")
    end = f"</{tag}>"
    return text[start:text.index(end, start) + len(end)]


def memory(text):
    section = block(text, "auto_memory")
    opening, _, body = section.partition("\n")
    directory = Path(ElementTree.fromstring(opening + "</auto_memory>").attrib["dir"])
    entry = ElementTree.fromstring(block(body, "memory_index")) if "<memory_index" in body else None
    return directory, entry, body


class RuntimeContext(OfflineApp):
    def install(self, *names):
        directory = self.root / "hooks/pre-context.d"
        directory.mkdir(mode=0o755, parents=True, exist_ok=True)
        for name in names:
            (directory / name).symlink_to(Path(os.environ["ANIX_RFC_BUILD_DIR"]) / "anix-hook")
        self.mask_contract_hook()
        return directory

    def request(self, cwd=None, *, shell="/bin/sh"):
        cwd = self.root if cwd is None else cwd
        self.script({"shell": shell})
        self.success("-q", cwd=cwd)
        request, = self.records(cwd / self.calls.name)
        return request["ir"]

    @staticmethod
    def prompt(ir):
        system, = [row for row in ir if row.get("role") == "system"]
        return system["text"]

    # RFC §7.2-01 — 倒序安装真实钩子，冻结系统消息的四个新增块仍按文件名 ASCII 顺序出现。
    # RFC §8.3-03 — 首条 system 累积各阶段的结果，紧随其后的用户消息保持原始内容。
    # RFC §R7-02 — shell=none 不注入；两个环境开关和两种屏蔽文件能独立关闭各自的钩子。
    def test_runtime_hooks_run_in_order_and_gate_on_enabled_shell(self):
        directory = self.install(*reversed(HOOKS))
        put(self.root / "AGENTS.md", "project file")
        put(self.root / ".skills/example/SKILL.md", "---\nname: local\ndescription: local skill\n---\n")
        tags = ("project_instructions", "auto_memory", "available_skills", "runtime_tips")

        def observed(ir):
            return re.findall(r"<(project_instructions|auto_memory|available_skills|runtime_tips)(?:>|\s)",
                              self.prompt(ir))

        active = self.request()
        # RFC-ASSERT §7.2-01
        self.assertEqual(observed(active), list(tags))
        # RFC-ASSERT §8.3-03
        self.assertEqual([(row["role"], row["text"]) for row in active[1:]],
                         [("system", self.prompt(active)), ("user", "input")])

        no_tools = self.request(shell="none")
        self.env.update(ANIX_AGENTS_MD="0", ANIX_MEMORY="0")
        filtered = self.request()
        for name in HOOKS[2:]:
            (directory / name).unlink()
        (directory / HOOKS[2]).touch()
        (directory / HOOKS[3]).symlink_to("/dev/null")
        masked = self.request()
        # RFC-ASSERT §R7-02
        self.assertEqual((no_tools[0]["tools"], observed(no_tools), observed(filtered), self.prompt(masked)),
                         ([], [], list(tags[2:]), "prompt"))

    # RFC §R7-03 — 从用户配置到 Git 根、中间目录与 cwd，四个受支持文件都映射到相应块。
    # RFC §8.3-03 — 同内容、同规范路径、失效文件和非 UTF-8 数据不会污染 Provider 收到的 IR。
    def test_project_instructions_follow_git_ancestors_and_deduplicate(self):
        self.install("10-agents-md")
        repo = self.root / "project"
        cwd = repo / "path" / "nested"
        (repo / ".git").mkdir(parents=True)
        global_file = put(self.root / ".config/anix/AGENTS.md", "global instruction")
        broad = put(repo / "AGENTS.local.md", "root instruction")
        middle = put(cwd.parent / "CLAUDE.md", "mid instruction")
        local = put(cwd / "CLAUDE.local.md", "cwd instruction")
        put(self.root / "AGENTS.md", "outside the project")
        put(repo / "CLAUDE.local.md", "global instruction")
        (cwd / "AGENTS.md").symlink_to(broad)
        (cwd / "CLAUDE.md").symlink_to(cwd / "absent.md")
        put(cwd / "AGENTS.local.md", b"invalid \xff utf8")
        ir = self.request(cwd)
        contents = ElementTree.fromstring(block(self.prompt(ir), "project_instructions"))
        # RFC-ASSERT §R7-03, §8.3-03
        self.assertEqual([(node.tag, Path(node.attrib["path"]), node.text.strip()) for node in contents],
                         [("agents_md", global_file, "global instruction"), ("agents_md", broad, "root instruction"),
                          ("claude_md", middle, "mid instruction"), ("claude_md", local, "cwd instruction")])

    # RFC §R7-04 — 第一份文件在 UTF-8 字符内部超限，后三份逐项核对 16 KiB 和 48 KiB 边界。
    # RFC §8.3-03 — 截断后仍可解析真实 Provider 收到的系统消息，并保留普通用户正文。
    def test_project_instruction_limits_respect_utf8_and_total_budget(self):
        self.install("10-agents-md")
        limit = 16 * 1024
        for name, raw in (("AGENTS.md", "A" * (limit - 2) + "🧪secret"),
                          ("AGENTS.local.md", "B" * limit + "secret"),
                          ("CLAUDE.md", "C" * limit + "secret"),
                          ("CLAUDE.local.md", "D" * 3 + "secret")):
            put(self.root / name, raw)
        ir = self.request()
        contents = ElementTree.fromstring(block(self.prompt(ir), "project_instructions"))
        payloads = [node.text.splitlines()[1].encode() for node in contents]
        # RFC-ASSERT §R7-04, §8.3-03
        self.assertEqual((payloads, sum(map(len, payloads)), [node.get("truncated") for node in contents], ir[-1]["text"]),
                         ([b"A" * (limit - 2), b"B" * limit, b"C" * limit, b"DD"], 48 * 1024, ["true"] * 4, "input"))

    # RFC §R7-05 — 实际 Git worktree 与主仓库共用索引目录，独立项目得到独立路径，XDG 可覆盖默认数据根。
    # RFC §8.3-03 — 同一 MEMORY.md 内容及写入约定实际进入两棵工作树的 Provider 文本。
    def test_memory_from_real_worktrees_uses_the_same_project_index(self):
        self.install("15-memory")
        repo = self.root / "project"
        linked = self.root / "other worktree"
        application = os.environ["ANIX_RFC_APPLICATION"]
        for command in (["git", "clone", "-q", "--shared", "--no-checkout", application, repo],
                        ["git", "-C", repo, "worktree", "add", "-q", "--detach", "--no-checkout", linked, "HEAD"]):
            result = subprocess.run(command, env=self.env, capture_output=True, timeout=15)
            self.assertEqual(result.returncode, 0, result.stderr)
        default, _, _ = memory(self.prompt(self.request(repo)))
        data = self.root / "different data"
        self.env["XDG_DATA_HOME"] = str(data)
        main, _, _ = memory(self.prompt(self.request(repo)))
        index = put(main / "MEMORY.md", "- [境界](spec.md)")
        other = self.root / "independent"
        other.mkdir()
        unrelated, unrelated_entry, _ = memory(self.prompt(self.request(other)))
        # RFC-ASSERT §R7-05
        self.assertEqual((default.parent, index.parent.parent, default.name == index.parent.name,
                          unrelated != main, unrelated_entry),
                         (self.root / ".local/share/anix/memory", data / "anix/memory", True, True, None))
        for cwd in (repo, linked):
            with self.subTest(cwd=cwd.name):
                shared, entry, instructions = memory(self.prompt(self.request(cwd)))
                # RFC-ASSERT §R7-05, §8.3-03
                self.assertEqual((shared, entry.get("path"), entry.text.strip(),
                                  "YAML frontmatter" in instructions, "1 line per topic" in instructions),
                                 (index.parent, str(index), "- [境界](spec.md)", True, True))

    # RFC §R7-06 — 分别命中第 200 行和 25 KiB 限制，验证第 201 行及同一行末尾的隐藏数据不注入。
    # RFC §8.3-03 — 两种结果都可从真实 Canonical IR 解析并定位到相同的索引路径。
    def test_memory_index_caps_lines_and_utf8_bytes_independently(self):
        self.install("15-memory")
        directory, _, _ = memory(self.prompt(self.request()))
        index = directory / "MEMORY.md"
        lines = [f"line-{n:03d}" for n in range(1, 203)]
        exactly_200 = "\n".join(lines[:200])
        byte_cap = "x" * (25 * 1024)
        before_emoji = byte_cap[:-3]
        cases = [
            (exactly_200, exactly_200, None),
            ("\n".join(lines), exactly_200, "true"),
            (byte_cap, byte_cap, None),
            (before_emoji + "🧪tail", before_emoji, "true"),
        ]
        for content, expected, truncated in cases:
            with self.subTest(bytes=len(content.encode())):
                put(index, content)
                _, entry, _ = memory(self.prompt(self.request()))
                delivered = entry.text.strip().split("\n... (truncated")[0]
                # RFC-ASSERT §R7-06, §8.3-03
                self.assertEqual((delivered, entry.get("truncated"), entry.get("path")), (expected, truncated, str(index)))

    # RFC §R7-07 — 八个明确的搜索来源每一对相邻层都相撞；索引中保留优先文件而不带正文。
    # RFC §8.3-03 — 从 Provider 的首条系统消息解析完整索引并重新打开元数据所指向的文件。
    def test_skill_index_honors_all_eight_search_locations_and_adjacent_precedence(self):
        self.install("20-skills")
        project = self.root / "project"
        relative = (".anix/skills", ".agents/skills", ".skills", ".claude/skills")
        folders = ([project / path for path in relative]
                   + [self.root / ".config/anix/skills"] + [self.root / path for path in relative[1:]])
        expected = {}
        for rank, folder in enumerate(folders):
            for name in [f"unique-{rank}", *[f"conflict-{n}" for n in (rank - 1, rank) if 0 <= n < 7]]:
                description = f"loc {rank}, read A&B <metadata>"
                file = put(folder / f"{name} with space" / "SKILL.md",
                           f"---\nname: {name}\ndescription: {description}\n---\nprivate skill body\n")
                expected.setdefault(name, (file, description))
        put(folders[0] / "missing field/SKILL.md", "---\nname: invalid\n---\nprivate skill body")
        prompt = self.prompt(self.request(project))
        entries = ElementTree.fromstring(block(prompt, "available_skills"))
        actual = [(entry.get("name"), Path(entry.get("path")), entry.text) for entry in entries]
        # RFC-ASSERT §R7-07, §8.3-03
        self.assertEqual((sorted(actual), "private skill body" in prompt,
                          all(path.read_bytes().endswith(b"private skill body\n") for _, path, _ in actual)),
                         (sorted((name, path, desc) for name, (path, desc) in expected.items()), False, True))

    # RFC §R7-09 — 索引里的每条技能路径必须指回源文件，包含合法的 POSIX 文件名空白。
    # RFC §8.3-03 — 从 Core 实际交付的系统消息解析索引，核对原始路径并读取原技能文件。
    def test_skill_index_paths_should_reopen_files_with_posix_whitespace(self):
        self.install("20-skills")
        expected = {}
        for name, separator in (("space", " "), ("tab", "\t"), ("lf", "\n"), ("cr", "\r")):
            expected[name] = put(self.root / ".skills" / f"{name}{separator}guide" / "SKILL.md",
                                 f"---\nname: {name}\ndescription: guide\n---\n{name}\n")
        prompt = self.prompt(self.request())
        entries = ElementTree.fromstring(block(prompt, "available_skills"))
        self.assertCountEqual([entry.get("name") for entry in entries], expected)
        for entry in entries:
            name = entry.get("name")
            with self.subTest(name=name):
                path = Path(entry.get("path"))
                # RFC-ASSERT §R7-09, §8.3-03
                self.assertEqual((path, path.read_bytes() if path.is_file() else None),
                                 (expected[name], expected[name].read_bytes()))

    # RFC §R7-08 — 六份内置指南与全局、项目自定义指南合并，条目指向实际可读文件。
    # RFC §8.3-03 — 发行钩子追加索引，Provider 只收到标题与路径。
    def test_runtime_tips_index_merges_builtin_and_both_configuration_layers(self):
        self.install("30-tips")
        state = self.root / "isolated state"
        self.env["XDG_STATE_HOME"] = str(state)
        custom = {put(self.root / ".config/anix/tips/global guide.md", "# Global detail\nunindexed body"): "Global detail",
                  put(self.root / ".anix/tips/local guide.md", "# Local detail\nunindexed body"): "Local detail"}
        put(self.root / ".anix/tips/filtered.txt", "not a guide")
        prompt = self.prompt(self.request())
        guide_lines = block(prompt, "runtime_tips").splitlines()[2:-1]
        observed = {Path(path): description for path, description in
                    (line.removeprefix("- ").rsplit(" — ", 1) for line in guide_lines)}
        builtins = {state / "anix/builtin-tips" / name for name in BUILTIN_GUIDES}
        # RFC-ASSERT §R7-08, §8.3-03
        self.assertEqual((len(guide_lines), set(observed), {path: observed.get(path) for path in custom},
                          all(path.is_file() and path.stat().st_size for path in builtins), "unindexed body" in prompt),
                         (8, builtins | custom.keys(), custom, True, False))
